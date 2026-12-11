//! `agentbar ingest [--full]`.

use crate::Ctx;
use crate::sources::tilde;
use crate::style::{Line, int, table};
use agentbar_core::{IngestReport, SourceKind};
use clap::Args;

#[derive(Debug, Args)]
pub struct IngestArgs {
    /// Forget what was already read and re-parse every log. Stored events
    /// are kept, including those whose logs are gone.
    #[arg(long)]
    full: bool,
}

/// Errors listed per source before the rest are summarized.
const MAX_LISTED_ERRORS: usize = 10;

pub fn run(ctx: &Ctx, args: IngestArgs) -> Result<(), String> {
    let report = if args.full {
        ctx.engine.ingest_full()
    } else {
        ctx.engine.ingest()
    }
    .map_err(|e| e.to_string())?;
    crate::emit(&format(ctx, &report));
    Ok(())
}

pub fn format(ctx: &Ctx, r: &IngestReport) -> String {
    let lines: Vec<Line> = r
        .sources
        .iter()
        .map(|s| {
            Line::Group(vec![
                s.source
                    .map(SourceKind::display_name)
                    .unwrap_or("?")
                    .to_string(),
                int(s.files_seen),
                int(s.files_parsed),
                int(s.files_unchanged),
                int(s.events_upserted),
                int(s.records_skipped),
                int(s.errors.len() as u64),
            ])
        })
        .collect();
    let mut out = table(
        ctx.style,
        &[
            "Source",
            "Files",
            "Parsed",
            "Unchanged",
            "Events",
            "Skipped",
            "Errors",
        ],
        1,
        &lines,
    );
    out += &format!(
        "{} event(s) added or updated in {} ms\n",
        int(r.events_upserted()),
        r.finished_ms - r.started_ms
    );
    for s in &r.sources {
        for e in s.errors.iter().take(MAX_LISTED_ERRORS) {
            out += &ctx.style.warn(&format!(
                "{:?} error: {}: {}",
                e.kind,
                tilde(ctx, &e.path),
                e.message
            ));
            out.push('\n');
        }
        if s.errors.len() > MAX_LISTED_ERRORS {
            out += &format!("... and {} more\n", s.errors.len() - MAX_LISTED_ERRORS);
        }
    }
    out
}
