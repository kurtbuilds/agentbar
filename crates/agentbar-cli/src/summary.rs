//! `agentbar summary [--since --until --source] [--json]`: tokei-style
//! source → model table.

use crate::style::{AMOUNT_HEADER, Line, amount_cells, table, unpriced_note};
use crate::{Ctx, ReportArgs};
use agentbar_core::aggregate::{ModelRow, add_amount};
use agentbar_core::{Amount, DateRange, SourceKind};
use serde::Serialize;

/// The `--json` shape: sources in table order, each with its models.
#[derive(Debug, Serialize)]
pub struct SummaryJson {
    pub range: DateRange,
    /// `null` = every enabled source.
    pub source: Option<SourceKind>,
    pub sources: Vec<SourceJson>,
    pub total: Amount,
}

#[derive(Debug, Serialize)]
pub struct SourceJson {
    pub source: SourceKind,
    pub name: String,
    pub amount: Amount,
    pub models: Vec<ModelJson>,
}

#[derive(Debug, Serialize)]
pub struct ModelJson {
    pub model: String,
    pub amount: Amount,
}

pub fn run(ctx: &Ctx, args: &ReportArgs) -> Result<(), String> {
    let filter = args.range.filter();
    let rows = ctx
        .reader()?
        .by_model(&filter, &ctx.boundary)
        .map_err(|e| e.to_string())?;
    let summary = group(ctx, &filter.range, filter.source, &rows)?;
    if args.json {
        return ctx.emit_json(&summary);
    }
    crate::emit(&format(ctx, args, &summary));
    Ok(())
}

/// Group `rows` (already in source order) by source.
fn group(
    ctx: &Ctx,
    range: &DateRange,
    source: Option<SourceKind>,
    rows: &[ModelRow],
) -> Result<SummaryJson, String> {
    let mut out = SummaryJson {
        range: *range,
        source,
        sources: Vec::new(),
        total: Amount::default(),
    };
    for r in rows {
        if out.sources.last().map(|s| s.source) != Some(r.source) {
            out.sources.push(SourceJson {
                source: r.source,
                name: ctx.source_name(r.source)?,
                amount: Amount::default(),
                models: Vec::new(),
            });
        }
        let s = out.sources.last_mut().expect("pushed above");
        add_amount(&mut s.amount, &r.amount);
        add_amount(&mut out.total, &r.amount);
        s.models.push(ModelJson {
            model: r.model.clone(),
            amount: r.amount,
        });
    }
    Ok(out)
}

pub fn format(ctx: &Ctx, args: &ReportArgs, s: &SummaryJson) -> String {
    let label = ctx.style.dim(&args.range.label());
    if s.sources.is_empty() {
        return format!("{label}: no usage recorded\n");
    }
    let mut lines = Vec::new();
    for src in &s.sources {
        if !lines.is_empty() {
            lines.push(Line::Rule);
        }
        lines.push(Line::Group(amount_cells(src.name.clone(), &src.amount)));
        for m in &src.models {
            lines.push(Line::Item(amount_cells(m.model.clone(), &m.amount)));
        }
    }
    lines.push(Line::Total(amount_cells("Total".into(), &s.total)));
    let mut header = vec!["Source / Model"];
    header.extend(AMOUNT_HEADER);
    let mut out = format!("{label}\n");
    out += &table(ctx.style, &header, 1, &lines);
    out += &unpriced_note(ctx.style, &s.total);
    out
}
