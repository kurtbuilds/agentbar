//! `agentbar summary [--since --until --source]`: tokei-style source → model
//! table.

use crate::style::{Line, int, table, usd};
use crate::{Ctx, RangeArgs};
use agentbar_core::aggregate::{ModelRow, add_amount};
use agentbar_core::{Amount, SourceKind};

pub fn run(ctx: &Ctx, args: &RangeArgs) -> Result<(), String> {
    let reader = ctx.engine.reader().map_err(|e| e.to_string())?;
    let rows = reader
        .by_model(&args.filter(), &ctx.boundary)
        .map_err(|e| e.to_string())?;
    let names: Vec<(SourceKind, String)> = reader
        .sources()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|s| (s.kind, s.display_name))
        .collect();
    let name = |k: SourceKind| {
        names
            .iter()
            .find(|(n, _)| *n == k)
            .map_or_else(|| k.display_name().to_string(), |(_, d)| d.clone())
    };
    crate::emit(&format(ctx, args, &rows, name));
    Ok(())
}

fn range_label(args: &RangeArgs) -> String {
    let range = match (args.since, args.until) {
        (None, None) => "All time".to_string(),
        (Some(s), None) => format!("Since {s}"),
        (None, Some(u)) => format!("Until {u}"),
        (Some(s), Some(u)) => format!("{s} .. {u}"),
    };
    match args.source {
        Some(k) => format!("{range}, {k} only"),
        None => range,
    }
}

/// Cost cell: `-` for no priced events, a `*` when some tokens are unpriced.
fn cost(a: &Amount) -> String {
    match (a.unpriced_tokens, a.tokens.total()) {
        (u, t) if u > 0 && u == t => "unpriced".into(),
        (u, _) if u > 0 => format!("{}*", usd(a.cost_usd)),
        _ => usd(a.cost_usd),
    }
}

fn cells(label: String, a: &Amount) -> Vec<String> {
    let t = &a.tokens;
    vec![
        label,
        int(t.input),
        int(t.output),
        int(t.reasoning),
        int(t.cache_read),
        int(t.cache_write_5m.saturating_add(t.cache_write_1h)),
        int(t.total()),
        cost(a),
    ]
}

pub fn format(
    ctx: &Ctx,
    args: &RangeArgs,
    rows: &[ModelRow],
    name: impl Fn(SourceKind) -> String,
) -> String {
    let label = ctx.style.dim(&range_label(args));
    if rows.is_empty() {
        return format!("{label}: no usage recorded\n");
    }
    let mut lines = Vec::new();
    let mut total = Amount::default();
    let mut i = 0;
    while i < rows.len() {
        let source = rows[i].source;
        let group: Vec<&ModelRow> = rows[i..]
            .iter()
            .take_while(|r| r.source == source)
            .collect();
        i += group.len();
        let mut sum = Amount::default();
        for r in &group {
            add_amount(&mut sum, &r.amount);
        }
        add_amount(&mut total, &sum);
        if !lines.is_empty() {
            lines.push(Line::Rule);
        }
        lines.push(Line::Group(cells(name(source), &sum)));
        for r in group {
            lines.push(Line::Item(cells(r.model.clone(), &r.amount)));
        }
    }
    lines.push(Line::Total(cells("Total".into(), &total)));
    let mut out = format!("{label}\n");
    out += &table(
        ctx.style,
        &[
            "Source / Model",
            "Input",
            "Output",
            "Reasoning",
            "Cache Read",
            "Cache Write",
            "Total",
            "Cost",
        ],
        1,
        &lines,
    );
    if total.unpriced_tokens > 0 {
        out += &ctx.style.dim(&format!(
            "* excludes {} tokens of models with no known price",
            int(total.unpriced_tokens)
        ));
        out.push('\n');
    }
    out
}
