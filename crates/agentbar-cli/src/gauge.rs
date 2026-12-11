//! `agentbar gauge [--at TIMESTAMP] [--metric cost|tokens] [--source ID]`.

use crate::style::{int, usd};
use crate::{Ctx, parse_metric, parse_source, parse_timestamp};
use agentbar_core::{Filter, Gauge, GaugeMode, Metric, SourceKind};
use clap::Args;

#[derive(Debug, Args)]
pub struct GaugeArgs {
    /// Evaluate at this time instead of now (RFC 3339 or unix ms)
    #[arg(long, value_name = "TIMESTAMP", value_parser = parse_timestamp)]
    at: Option<i64>,
    /// cost or tokens (tokens exclude cache reads)
    #[arg(long, value_name = "METRIC", default_value = "cost", value_parser = parse_metric)]
    metric: Metric,
    /// Only this source (claude, codex, antigravity)
    #[arg(long, value_name = "ID", value_parser = parse_source)]
    source: Option<SourceKind>,
    /// Machine-readable output
    #[arg(long)]
    json: bool,
}

pub fn run(ctx: &Ctx, args: &GaugeArgs) -> Result<(), String> {
    let filter = Filter {
        source: args.source,
        ..Filter::default()
    };
    let at = args.at.unwrap_or(ctx.now_ms);
    let g = ctx
        .reader()?
        .gauge(&filter, &ctx.boundary, at, args.metric)
        .map_err(|e| e.to_string())?;
    if args.json {
        return ctx.emit_json(&g);
    }
    crate::emit(&format(ctx, &g));
    Ok(())
}

fn value(metric: Metric, v: f64) -> String {
    match metric {
        Metric::Cost => usd(v),
        Metric::Tokens => format!("{} tokens", int(v.round() as u64)),
    }
}

pub fn format(ctx: &Ctx, g: &Gauge) -> String {
    let weekday = g.day.format("%A");
    let mode = match g.mode {
        GaugeMode::Weekday4w => {
            format!("weekday (mean of active {weekday}s in the trailing 28 days)")
        }
        GaugeMode::Trailing7d => "trailing 7 days (mean of active days)".into(),
        GaugeMode::TimeOfDay => "time of day (no usable history)".into(),
    };
    let mut out = String::new();
    let mut row = |k: &str, v: String| {
        out.push_str(&ctx.style.bold(&format!("{k:<10}")));
        out.push_str(&v);
        out.push('\n');
    };
    row("Day:", g.day.format("%Y-%m-%d %a").to_string());
    row("Mode:", mode);
    row("Today:", value(g.metric, g.today));
    match g.baseline {
        Some(b) => {
            let days: Vec<String> = g.baseline_days.iter().map(|d| d.to_string()).collect();
            row(
                "Baseline:",
                format!(
                    "{} over {} day(s): {}",
                    value(g.metric, b),
                    days.len(),
                    days.join(", ")
                ),
            );
        }
        None => row("Baseline:", "none".into()),
    }
    let fill = match g.mode {
        GaugeMode::TimeOfDay => format!("{:.1}% (of the day elapsed)", g.fill * 100.0),
        _ => format!("{:.1}%", g.fill * 100.0),
    };
    row("Fill:", fill);
    out
}
