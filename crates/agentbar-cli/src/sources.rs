//! `agentbar sources [--enable ID] [--disable ID]`.

use crate::style::{Line, int, table};
use crate::{Ctx, parse_source};
use agentbar_core::{DetectedSource, SourceKind};
use chrono::TimeZone;
use clap::Args;
use std::path::Path;

#[derive(Debug, Args)]
pub struct SourcesArgs {
    /// Track this source again (claude, codex, antigravity)
    #[arg(long, value_name = "ID", value_parser = parse_source)]
    enable: Vec<SourceKind>,
    /// Stop scanning this source and leave it out of every report; its
    /// stored events are kept
    #[arg(long, value_name = "ID", value_parser = parse_source)]
    disable: Vec<SourceKind>,
}

/// Apply `--enable` / `--disable` (before the ingest, so a newly enabled
/// source is scanned at once).
pub fn apply(ctx: &Ctx, args: &SourcesArgs) -> Result<(), String> {
    if let Some(k) = args.enable.iter().find(|k| args.disable.contains(k)) {
        return Err(format!("`{k}` is both enabled and disabled"));
    }
    let store = ctx.engine.store();
    for (kinds, enabled) in [(&args.enable, true), (&args.disable, false)] {
        for &k in kinds {
            store
                .set_source_enabled(k, enabled)
                .map_err(|e| e.to_string())?;
            let verb = if enabled { "Enabled" } else { "Disabled" };
            crate::emit(&format!("{verb} {} ({k})\n", k.display_name()));
        }
    }
    Ok(())
}

pub fn run(ctx: &Ctx) -> Result<(), String> {
    let detected = ctx.engine.detected_sources().map_err(|e| e.to_string())?;
    crate::emit(&format(ctx, &detected));
    Ok(())
}

fn day(ctx: &Ctx, ms: Option<i64>) -> String {
    ms.and_then(|ms| ctx.boundary.tz.timestamp_millis_opt(ms).single())
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".into())
}

/// `path` with the home directory shown as `~`.
pub fn tilde(ctx: &Ctx, path: &Path) -> String {
    match path.strip_prefix(&ctx.engine.env().home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// A table of sources, then each source's existing roots (paths can be
/// long, so they are listed below the table rather than in it).
pub fn format(ctx: &Ctx, detected: &[DetectedSource]) -> String {
    let lines: Vec<Line> = detected
        .iter()
        .map(|s| {
            let status = match (s.enabled, s.is_detected()) {
                (false, _) => "disabled",
                (true, true) => "enabled",
                (true, false) => "not found",
            };
            Line::Group(vec![
                s.kind.id().to_string(),
                s.display_name.clone(),
                status.into(),
                int(s.roots.iter().filter(|r| r.exists).count() as u64),
                int(s.file_count()),
                int(s.event_count),
                day(ctx, s.first_event_ms),
                day(ctx, s.last_event_ms),
            ])
        })
        .collect();
    let mut out = table(
        ctx.style,
        &[
            "ID", "Name", "Status", "Roots", "Files", "Events", "Oldest", "Newest",
        ],
        3,
        &lines,
    );
    for s in detected {
        for r in s.roots.iter().filter(|r| r.exists) {
            out += &format!(
                "{:<12} {:>6}  {}\n",
                s.kind.id(),
                int(r.file_count),
                ctx.style.dim(&tilde(ctx, &r.path))
            );
        }
    }
    out
}
