//! `agentbar heatmap [--year YYYY] [--metric cost|tokens] [--source ID]`:
//! a GitHub-style contribution grid (weeks as columns, Monday..Sunday as rows).

use crate::style::{Style, int, usd};
use crate::{Ctx, parse_metric, parse_source};
use agentbar_core::time::week_start;
use agentbar_core::{DateRange, Filter, HeatCell, Metric, SourceKind};
use chrono::{Datelike, Duration, NaiveDate};
use clap::Args;

#[derive(Debug, Args)]
pub struct HeatmapArgs {
    /// Calendar year to show [default: the trailing 365 days]
    #[arg(long, value_name = "YYYY")]
    year: Option<i32>,
    /// cost or tokens (tokens include cache reads)
    #[arg(long, value_name = "METRIC", default_value = "cost", value_parser = parse_metric)]
    metric: Metric,
    /// Only this source (claude, codex, antigravity)
    #[arg(long, value_name = "ID", value_parser = parse_source)]
    source: Option<SourceKind>,
    /// Machine-readable output (one cell per day)
    #[arg(long)]
    json: bool,
}

pub fn run(ctx: &Ctx, args: &HeatmapArgs) -> Result<(), String> {
    let range = match args.year {
        Some(y) => DateRange {
            since: NaiveDate::from_ymd_opt(y, 1, 1),
            until: NaiveDate::from_ymd_opt(y, 12, 31),
        },
        None => DateRange::default(),
    };
    if args.year.is_some() && range.since.is_none() {
        return Err("--year is out of range".into());
    }
    let filter = Filter {
        range,
        source: args.source,
    };
    let cells = ctx
        .reader()?
        .heatmap(&filter, &ctx.boundary, ctx.now_ms, args.metric)
        .map_err(|e| e.to_string())?;
    if args.json {
        return ctx.emit_json(&cells);
    }
    let today = ctx.boundary.logical_day(ctx.now_ms);
    let title = match (args.year, args.source) {
        (Some(y), Some(k)) => format!("{y}, {k} only"),
        (Some(y), None) => y.to_string(),
        (None, Some(k)) => format!("Last 365 days, {k} only"),
        (None, None) => "Last 365 days".into(),
    };
    crate::emit(&format(ctx.style, &title, &cells, today, args.metric));
    Ok(())
}

/// xterm-256 greens for levels 1..=4 (GitHub's contribution palette).
const GREENS: [u8; 4] = [22, 28, 34, 40];
/// Shades for levels 0..=4 without color.
const SHADES: [char; 5] = ['·', '░', '▒', '▓', '█'];

fn cell(style: Style, level: u8) -> String {
    let level = level.min(4);
    if !style.color {
        return SHADES[usize::from(level)].to_string();
    }
    match level {
        0 => "\x1b[90m■\x1b[0m".into(),
        l => format!("\x1b[38;5;{}m■\x1b[0m", GREENS[usize::from(l - 1)]),
    }
}

fn value(metric: Metric, v: f64) -> String {
    match metric {
        Metric::Cost => usd(v),
        Metric::Tokens => format!("{} tokens", int(v.round() as u64)),
    }
}

/// Render `cells` (dense, ascending) as a grid. Days after `today` are left
/// blank.
pub fn format(
    style: Style,
    title: &str,
    cells: &[HeatCell],
    today: NaiveDate,
    metric: Metric,
) -> String {
    let (Some(first), Some(last)) = (cells.first(), cells.last()) else {
        return format!("{title}: no days in range\n");
    };
    let (start, end) = (first.day, last.day);
    let level = |d: NaiveDate| -> Option<u8> {
        if d < start || d > end || d > today {
            return None;
        }
        cells.get((d - start).num_days() as usize).map(|c| c.level)
    };
    let weeks = ((week_start(end) - week_start(start)).num_days() / 7 + 1) as usize;
    let col = |w: usize| week_start(start) + Duration::days(7 * w as i64);

    // Month labels above the first column whose Monday falls in a new
    // month, when there is room for them.
    const GUTTER: usize = 4;
    let mut months = " ".repeat(GUTTER);
    let mut prev_month = None;
    for w in 0..weeks {
        let day = col(w).max(start);
        if prev_month != Some(day.month()) {
            prev_month = Some(day.month());
            let at = GUTTER + 2 * w;
            if months.chars().count() <= at {
                months += &" ".repeat(at - months.chars().count());
                months += &day.format("%b").to_string();
            }
        }
    }

    let mut out = format!("{}\n{}\n", style.bold(title), months.trim_end());
    for row in 0..7 {
        let label = match row {
            0 => "Mon",
            2 => "Wed",
            4 => "Fri",
            _ => "",
        };
        let mut line = format!("{label:<GUTTER$}");
        for w in 0..weeks {
            let d = col(w) + Duration::days(row);
            match level(d) {
                Some(l) => line += &cell(style, l),
                None => line.push(' '),
            }
            line.push(' ');
        }
        out += line.trim_end();
        out.push('\n');
    }

    let legend: Vec<String> = (0..=4).map(|l| cell(style, l)).collect();
    out += &format!("{}Less {} More\n", " ".repeat(GUTTER), legend.join(" "));

    let shown: Vec<&HeatCell> = cells.iter().filter(|c| c.day <= today).collect();
    let total: f64 = shown.iter().map(|c| c.amount.value(metric)).sum();
    let active = shown.iter().filter(|c| c.level > 0).count();
    let busiest = shown
        .iter()
        .max_by(|a, b| a.amount.value(metric).total_cmp(&b.amount.value(metric)))
        .filter(|c| c.level > 0);
    out += &format!("Total {}, {active} active day(s)", value(metric, total));
    if let Some(b) = busiest {
        out += &format!(
            ", busiest {} ({})",
            b.day,
            value(metric, b.amount.value(metric))
        );
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentbar_core::Amount;

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn cells(start: NaiveDate, levels: &[u8]) -> Vec<HeatCell> {
        levels
            .iter()
            .enumerate()
            .map(|(i, &level)| HeatCell {
                day: start + Duration::days(i as i64),
                amount: Amount {
                    cost_usd: f64::from(level),
                    events: u64::from(level),
                    ..Amount::default()
                },
                level,
            })
            .collect()
    }

    #[test]
    fn grid_rows_are_weekdays_and_weeks_are_columns() {
        // Wed 2026-11-25 .. Tue 2026-12-08: three week columns.
        let levels = [1, 2, 3, 4, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1];
        let cs = cells(day(2026, 11, 25), &levels);
        let plain = Style { color: false };
        let s = format(plain, "T", &cs, day(2026, 12, 6), Metric::Cost);
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines[0], "T");
        assert_eq!(lines[1], "    Nov Dec");
        // Mon: (before start), 11-30, 12-07 (after today: blank).
        assert_eq!(lines[2], "Mon   ·");
        assert_eq!(lines[4], "Wed ░ ░");
        assert_eq!(lines[5], "    ▒ ░");
        assert_eq!(lines[8], "    · ░");
        assert_eq!(lines[9], "    Less · ░ ▒ ▓ █ More");
        assert_eq!(
            lines[10],
            "Total $15.00, 9 active day(s), busiest 2026-11-28 ($4.00)"
        );
        assert!(!s.contains('\x1b'));
    }

    #[test]
    fn color_uses_ansi_greens() {
        let cs = cells(day(2026, 11, 30), &[0, 4]);
        let s = format(
            Style { color: true },
            "T",
            &cs,
            day(2026, 12, 1),
            Metric::Tokens,
        );
        assert!(s.contains("\x1b[90m■\x1b[0m"));
        assert!(s.contains("\x1b[38;5;40m■\x1b[0m"));
    }
}
