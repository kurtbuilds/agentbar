//! `agentbar daily` and `agentbar weekly`.

use crate::style::{AMOUNT_HEADER, Line, amount_cells, cost, int, table, unpriced_note};
use crate::{Ctx, ReportArgs};
use agentbar_core::aggregate::add_amount;
use agentbar_core::{Amount, DayPoint, SourceKind, WeekPoint};

pub fn daily(ctx: &Ctx, args: &ReportArgs) -> Result<(), String> {
    let days = ctx
        .reader()?
        .daily(&args.range.filter(), &ctx.boundary, ctx.now_ms)
        .map_err(|e| e.to_string())?;
    if args.json {
        return ctx.emit_json(&days);
    }
    crate::emit(&format_daily(ctx, args, &days));
    Ok(())
}

pub fn weekly(ctx: &Ctx, args: &ReportArgs) -> Result<(), String> {
    let weeks = ctx
        .reader()?
        .weekly(&args.range.filter(), &ctx.boundary, ctx.now_ms)
        .map_err(|e| e.to_string())?;
    if args.json {
        return ctx.emit_json(&weeks);
    }
    crate::emit(&format_weekly(ctx, args, &weeks)?);
    Ok(())
}

fn no_usage(ctx: &Ctx, args: &ReportArgs) -> String {
    format!(
        "{}: no usage recorded\n",
        ctx.style.dim(&args.range.label())
    )
}

pub fn format_daily(ctx: &Ctx, args: &ReportArgs, days: &[DayPoint]) -> String {
    if days.iter().all(|d| d.amount.events == 0) {
        return no_usage(ctx, args);
    }
    let mut total = Amount::default();
    let mut lines: Vec<Line> = days
        .iter()
        .map(|d| {
            add_amount(&mut total, &d.amount);
            let label = d.day.format("%Y-%m-%d %a").to_string();
            Line::Row(amount_cells(label, &d.amount))
        })
        .collect();
    lines.push(Line::Total(amount_cells("Total".into(), &total)));
    let mut header = vec!["Day"];
    header.extend(AMOUNT_HEADER);
    let mut out = format!("{}\n", ctx.style.dim(&args.range.label()));
    out += &table(ctx.style, &header, 1, &lines);
    out += &unpriced_note(ctx.style, &total);
    out
}

pub fn format_weekly(ctx: &Ctx, args: &ReportArgs, weeks: &[WeekPoint]) -> Result<String, String> {
    if weeks.iter().all(|w| w.amount.events == 0) {
        return Ok(no_usage(ctx, args));
    }
    // One cost column per source with usage, in source order.
    let mut sources: Vec<SourceKind> = weeks
        .iter()
        .flat_map(|w| w.by_source.iter().map(|s| s.source))
        .collect();
    sources.sort();
    sources.dedup();
    let names = sources
        .iter()
        .map(|&k| ctx.source_name(k))
        .collect::<Result<Vec<_>, _>>()?;

    let row = |label: String, amount: &Amount, by_source: &[Amount]| {
        let mut cells = vec![label];
        cells.extend(by_source.iter().map(|a| {
            if a.events == 0 {
                "-".to_string()
            } else {
                cost(a)
            }
        }));
        cells.push(int(amount.tokens.total()));
        cells.push(cost(amount));
        cells
    };
    let mut total = Amount::default();
    let mut source_totals = vec![Amount::default(); sources.len()];
    let mut lines = Vec::new();
    for w in weeks {
        add_amount(&mut total, &w.amount);
        let split: Vec<Amount> = sources
            .iter()
            .map(|k| {
                w.by_source
                    .iter()
                    .find(|s| s.source == *k)
                    .map(|s| s.amount)
                    .unwrap_or_default()
            })
            .collect();
        for (t, a) in source_totals.iter_mut().zip(&split) {
            add_amount(t, a);
        }
        let label = w.week_start.format("%Y-%m-%d").to_string();
        lines.push(Line::Row(row(label, &w.amount, &split)));
    }
    lines.push(Line::Total(row("Total".into(), &total, &source_totals)));
    let mut header = vec!["Week of"];
    header.extend(names.iter().map(String::as_str));
    header.extend(["Tokens", "Cost"]);
    let mut out = format!("{}\n", ctx.style.dim(&args.range.label()));
    out += &table(ctx.style, &header, 1, &lines);
    out += &unpriced_note(ctx.style, &total);
    Ok(out)
}
