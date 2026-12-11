//! Terminal output: color on/off, number formatting and tokei-style tables.

use comfy_table::{Attribute, Cell, CellAlignment, Color, Table, presets};
use owo_colors::OwoColorize;

/// Whether to emit ANSI styling: only on a color-capable terminal, and never
/// when `NO_COLOR` is set (both decided by `supports-color`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub color: bool,
}

impl Style {
    pub fn detect() -> Style {
        Style {
            color: supports_color::on(supports_color::Stream::Stdout).is_some(),
        }
    }

    pub fn bold(&self, s: &str) -> String {
        if self.color {
            s.bold().to_string()
        } else {
            s.to_string()
        }
    }

    pub fn dim(&self, s: &str) -> String {
        if self.color {
            s.dimmed().to_string()
        } else {
            s.to_string()
        }
    }

    pub fn warn(&self, s: &str) -> String {
        if self.color {
            s.yellow().to_string()
        } else {
            s.to_string()
        }
    }
}

/// `1234567` → `1,234,567`.
pub fn int(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Dollars with cents (`$1,234.56`); sub-cent amounts keep four decimals so
/// small fixture-sized costs are not shown as `$0.00`.
pub fn usd(x: f64) -> String {
    if x != 0.0 && x.abs() < 0.01 {
        return format!("${x:.4}");
    }
    let cents = (x * 100.0).round() as u64;
    format!("${}.{:02}", int(cents / 100), cents % 100)
}

/// A table row: a label then numeric columns.
pub enum Line {
    /// A group heading with its totals (bold).
    Group(Vec<String>),
    /// An indented detail row.
    Item(Vec<String>),
    /// A separator line across the table.
    Rule,
    /// The grand total (bold, after a rule).
    Total(Vec<String>),
}

/// Render a tokei-style table: heavy rules at the top, under the header and
/// at the bottom, light rules where [`Line::Rule`] asks, the first `left`
/// columns left-aligned and the rest right-aligned.
pub fn table(style: Style, header: &[&str], left: usize, lines: &[Line]) -> String {
    let mut t = Table::new();
    t.load_style(presets::NOTHING).force_no_tty();
    if style.color {
        t.enforce_styling();
    }
    let bold = |cells: &[String]| -> Vec<Cell> {
        cells
            .iter()
            .map(|c| Cell::new(c).add_attribute(Attribute::Bold))
            .collect()
    };
    t.set_header(
        header
            .iter()
            .map(|h| Cell::new(h).add_attribute(Attribute::Bold).fg(Color::Cyan)),
    );
    // Rows after which a rule goes, by index into the rendered rows.
    let mut rules = Vec::new();
    let mut rows = 0usize;
    for line in lines {
        match line {
            Line::Group(cells) => {
                t.add_row(bold(cells));
                rows += 1;
            }
            Line::Item(cells) => {
                let mut cells = cells.clone();
                cells[0] = format!(" {}", cells[0]);
                t.add_row(cells);
                rows += 1;
            }
            Line::Rule => rules.push(rows),
            Line::Total(cells) => {
                rules.push(rows);
                t.add_row(bold(cells));
                rows += 1;
            }
        }
    }
    for i in left..header.len() {
        if let Some(c) = t.column_mut(i) {
            c.set_cell_alignment(CellAlignment::Right);
        }
    }
    let rendered: Vec<String> = t.lines().map(|l| l.trim_end().to_string()).collect();
    let width = rendered.iter().map(|l| visible_width(l)).max().unwrap_or(0);
    let heavy = "━".repeat(width);
    let light = "─".repeat(width);
    let mut out = String::new();
    let mut push = |s: &str| {
        out.push_str(s);
        out.push('\n');
    };
    push(&heavy);
    for (i, l) in rendered.iter().enumerate() {
        // Row `i` of the table body is rendered line `i + 1`.
        if i > 0 && rules.contains(&(i - 1)) {
            push(&light);
        }
        push(l);
        if i == 0 {
            push(&heavy);
        }
    }
    push(&heavy);
    out
}

/// Display width of `s` ignoring ANSI escape sequences.
pub fn visible_width(s: &str) -> usize {
    let mut width = 0;
    let mut in_escape = false;
    for c in s.chars() {
        match (in_escape, c) {
            (false, '\x1b') => in_escape = true,
            (true, c) if c.is_ascii_alphabetic() => in_escape = false,
            (true, _) => {}
            (false, _) => width += 1,
        }
    }
    width
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_numbers() {
        assert_eq!(int(0), "0");
        assert_eq!(int(999), "999");
        assert_eq!(int(1_000), "1,000");
        assert_eq!(int(1_234_567), "1,234,567");
        assert_eq!(usd(0.0), "$0.00");
        assert_eq!(usd(0.0123), "$0.01");
        assert_eq!(usd(0.00123), "$0.0012");
        assert_eq!(usd(1234.567), "$1,234.57");
    }

    #[test]
    fn rules_go_where_asked() {
        let plain = Style { color: false };
        let s = table(
            plain,
            &["Name", "N"],
            1,
            &[
                Line::Group(vec!["a".into(), "1".into()]),
                Line::Item(vec!["b".into(), "22".into()]),
                Line::Rule,
                Line::Group(vec!["c".into(), "3".into()]),
                Line::Total(vec!["Total".into(), "26".into()]),
            ],
        );
        let lines: Vec<_> = s.lines().collect();
        assert_eq!(lines.len(), 10, "{s}");
        assert!(lines[0].starts_with('━'));
        assert!(lines[1].contains("Name"));
        assert!(lines[2].starts_with('━'));
        assert!(lines[4].contains(" b") && lines[4].ends_with("22"));
        assert!(lines[5].starts_with('─'));
        assert!(lines[7].starts_with('─'));
        assert!(lines[8].contains("Total"));
        assert!(lines[9].starts_with('━'));
        assert!(!s.contains('\x1b'));
        assert_eq!(visible_width("\x1b[1mab\x1b[0m"), 2);
    }
}
