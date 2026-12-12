//! `agentbar archive status|push|pull` (SPEC §8, §4.1).

use agentbar_core::archive::{ArchiveMachine, icloud_destination, keys};
use agentbar_core::{ArchiveStatus, Engine, Env, FolderSink, MachineInfo};
use chrono::{Local, TimeZone};
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Subcommand)]
pub enum Action {
    /// Destination, machines found, last push/pull and months not yet pushed
    Status(Dest),
    /// Back up this Mac's history now
    Push(Dest),
    /// Import other Macs' history (also restores into an empty database)
    Pull(Dest),
}

#[derive(Debug, Args)]
pub struct Dest {
    /// Archive folder [default: the app's choice, else iCloud Drive/AgentBar]
    #[arg(long, value_name = "PATH")]
    dest: Option<PathBuf>,
}

/// The folder to use: `--dest`, else the destination chosen in the app,
/// else iCloud Drive.
fn destination(engine: &Engine, env: &Env, dest: Dest) -> Result<FolderSink, String> {
    let chosen = engine
        .store()
        .setting(keys::DESTINATION)
        .map_err(|e| e.to_string())?
        .filter(|d| !d.is_empty())
        .map(PathBuf::from);
    Ok(FolderSink::new(
        dest.dest
            .or(chosen)
            .unwrap_or_else(|| icloud_destination(env)),
    ))
}

pub fn run(engine: &Engine, env: &Env, action: Action) -> Result<(), String> {
    match action {
        Action::Status(dest) => {
            let sink = destination(engine, env, dest)?;
            let status = engine.archive_status(&sink).map_err(|e| e.to_string())?;
            print!("{}", format_status(&status));
            Ok(())
        }
        Action::Push(dest) => {
            let sink = destination(engine, env, dest)?;
            let info = MachineInfo::detect(env!("CARGO_PKG_VERSION"));
            let r = engine
                .archive_push(&sink, &info)
                .map_err(|e| e.to_string())?;
            let elapsed = r.finished_ms - r.started_ms;
            if !r.months_removed.is_empty() {
                println!(
                    "Removed {} month(s) this Mac no longer owns rows in: {}",
                    r.months_removed.len(),
                    r.months_removed.join(", ")
                );
            }
            if r.months_written.is_empty() {
                println!(
                    "Nothing to push to {} ({elapsed} ms)",
                    sink.root().display()
                );
            } else {
                println!(
                    "Pushed {} month(s), {} row(s) to {} in {elapsed} ms: {}",
                    r.months_written.len(),
                    r.rows_exported,
                    sink.root().display(),
                    r.months_written.join(", ")
                );
            }
            Ok(())
        }
        Action::Pull(dest) => {
            let sink = destination(engine, env, dest)?;
            let r = engine.archive_pull(&sink).map_err(|e| e.to_string())?;
            println!(
                "Imported {} of {} snapshot(s) from {} ({} unchanged), {} event(s) added or \
                 updated in {} ms",
                r.files_imported,
                r.files_seen,
                sink.root().display(),
                r.files_unchanged,
                r.events_upserted,
                r.finished_ms - r.started_ms
            );
            if r.events_reclaimed > 0 {
                println!(
                    "Took back {} event(s) another Mac no longer backs up; they are pushed from here",
                    r.events_reclaimed
                );
            }
            if r.rows_skipped > 0 {
                println!("Skipped {} row(s) this version cannot read", r.rows_skipped);
            }
            for key in &r.not_local {
                println!("Not downloaded yet (retried next pull): {key}");
            }
            for e in &r.errors {
                println!("Could not import {}: {}", e.key, e.message);
            }
            Ok(())
        }
    }
}

fn when(ms: Option<i64>) -> String {
    match ms.and_then(|ms| Local.timestamp_millis_opt(ms).single()) {
        Some(t) => t.format("%Y-%m-%d %H:%M").to_string(),
        None => "never".into(),
    }
}

fn months(m: &[String]) -> String {
    match m {
        [] => "none".into(),
        [one] => one.clone(),
        [first, .., last] => format!("{first} .. {last} ({})", m.len()),
    }
}

fn machine_line(m: &ArchiveMachine) -> String {
    let mut line = format!("  {}", m.machine_id);
    if let Some(manifest) = &m.manifest {
        line += &format!("  {} ({})", manifest.name, manifest.hardware_model);
        line += &format!("  last push {}", when(manifest.last_push_ms));
    }
    line += &format!("  months: {}", months(&m.months));
    if m.not_local > 0 {
        line += &format!("  [{} not downloaded]", m.not_local);
    }
    if m.is_self {
        line += "  [this Mac]";
    }
    line
}

pub fn format_status(s: &ArchiveStatus) -> String {
    let mut out = String::new();
    let mut row = |k: &str, v: String| out.push_str(&format!("{k:<14}{v}\n"));
    row("Machine:", s.machine_id.clone());
    let availability = if s.available {
        "available"
    } else {
        "unavailable"
    };
    row(
        "Destination:",
        format!("{} ({availability})", s.destination),
    );
    row("Last push:", when(s.last_push_ms));
    row("Last pull:", when(s.last_pull_ms));
    row("Last ingest:", when(s.last_ingest_ms));
    if let Some(e) = &s.last_error {
        row("Last error:", format!("{e} ({})", when(s.last_error_ms)));
    }
    if let Some(e) = &s.list_error {
        row("List error:", e.clone());
    }
    row("Not pushed:", months(&s.dirty_months));
    row("Local events:", s.local_events.to_string());
    for (key, error) in &s.import_errors {
        row("Bad snapshot:", format!("{key}: {error}"));
    }
    out.push_str(&format!("Machines ({}):\n", s.machines.len()));
    for m in &s.machines {
        out.push_str(&machine_line(m));
        out.push('\n');
    }
    out
}
