//! The durable history archive (SPEC §4.1).
//!
//! The local database is a working copy; the archive, in a user-chosen
//! [`ArchiveSink`], is what survives losing the Mac. Each machine writes only
//! its own folder of monthly snapshot files:
//!
//! ```text
//! archive.json                         {"format": 1}
//! machines/<machine_id>/machine.json   name, model, first/last push, app version
//! machines/<machine_id>/events-YYYY-MM.sqlite
//! ```
//!
//! [`crate::Engine::archive_push`] rewrites the snapshots of the months marked
//! dirty since the last push (see `store::archive`), with only the rows this
//! machine owns (`origin_machine`). [`crate::Engine::archive_pull`] imports
//! the other machines' snapshots that changed since the last pull, and is
//! also how history is restored into an empty database.

mod copy;
mod pull;
mod sink;

pub use copy::{
    CopyReport, PendingCopy, PendingCopyReport, copy_archive, copy_keys, not_local_keys,
};
pub use pull::{PullIssue, PullReport};
pub use sink::{ArchiveSink, FolderSink, GetOutcome, ObjectMeta};

use crate::ingest::{Engine, IngestError, now_ms};
use crate::parser::Env;
use crate::store::{Store, StoreError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Version of the archive layout (`archive.json`).
pub const ARCHIVE_FORMAT: u32 = 1;

/// `setting` keys (SPEC §4.1 "Health").
pub mod keys {
    /// Unix ms of the last successful push.
    pub const LAST_PUSH_MS: &str = "archive.last_push_ms";
    /// Unix ms of the last successful pull.
    pub const LAST_PULL_MS: &str = "archive.last_pull_ms";
    /// Message of the last failed push or pull; cleared by a success.
    pub const LAST_ERROR: &str = "archive.last_error";
    /// Unix ms of [`LAST_ERROR`].
    pub const LAST_ERROR_MS: &str = "archive.last_error_ms";
    /// Unix ms of this machine's first successful push.
    pub const FIRST_PUSH_MS: &str = "archive.first_push_ms";
    /// The chosen destination folder (for the app and CLI; not read by the
    /// core).
    pub const DESTINATION: &str = "archive.destination";
    /// Files a destination change could not copy yet because they were iCloud
    /// placeholders (JSON list of [`super::PendingCopy`]).
    pub const PENDING_COPY: &str = "archive.pending_copy";
}

#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Taking the ingest lock failed (or [`IngestError::Busy`]).
    #[error(transparent)]
    Ingest(#[from] IngestError),
    #[error("archive destination {} is unavailable", .0.display())]
    Unavailable(PathBuf),
    /// [`ArchiveSink::get`] of a key that does not exist.
    #[error("archive object {0} not found")]
    NotFound(String),
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// A file in the archive is malformed.
    #[error("invalid archive: {0}")]
    Format(String),
    #[error("archive format {found} is newer than supported format {supported}")]
    FormatTooNew { found: u32, supported: u32 },
}

pub type Result<T, E = ArchiveError> = std::result::Result<T, E>;

/// The default destination: `AgentBar` in iCloud Drive.
pub fn icloud_destination(env: &Env) -> PathBuf {
    env.home
        .join("Library/Mobile Documents/com~apple~CloudDocs/AgentBar")
}

/// Key of the archive's format marker.
pub const ARCHIVE_JSON: &str = "archive.json";

/// Key prefix of every machine folder.
pub const MACHINES_PREFIX: &str = "machines/";

/// Key of a machine's `machine.json`.
pub fn machine_json_key(machine_id: &str) -> String {
    format!("{MACHINES_PREFIX}{machine_id}/machine.json")
}

/// Key of a machine's snapshot of `month` (`'YYYY-MM'`).
pub fn snapshot_key(machine_id: &str, month: &str) -> String {
    format!("{MACHINES_PREFIX}{machine_id}/events-{month}.sqlite")
}

/// Split a snapshot key into `(machine_id, month)`.
pub fn parse_snapshot_key(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix(MACHINES_PREFIX)?;
    let (machine, file) = rest.split_once('/')?;
    let month = file.strip_prefix("events-")?.strip_suffix(".sqlite")?;
    let b = month.as_bytes();
    let valid = b.len() == 7
        && b[4] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || c.is_ascii_digit());
    (valid && !machine.is_empty()).then_some((machine, month))
}

/// `archive.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArchiveManifest {
    format: u32,
}

/// Describes this Mac in `machine.json`. Supplied by the caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MachineInfo {
    /// User-visible computer name.
    pub name: String,
    /// e.g. `Mac16,1`.
    pub hardware_model: String,
    pub app_version: String,
}

impl MachineInfo {
    /// The computer name (`scutil --get ComputerName`) and hardware model
    /// (`sysctl -n hw.model`) of this Mac; empty strings where unavailable.
    pub fn detect(app_version: &str) -> MachineInfo {
        let run = |cmd: &str, args: &[&str]| {
            std::process::Command::new(cmd)
                .args(args)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        };
        MachineInfo {
            name: run("/usr/sbin/scutil", &["--get", "ComputerName"]),
            hardware_model: run("/usr/sbin/sysctl", &["-n", "hw.model"]),
            app_version: app_version.to_string(),
        }
    }
}

/// `machines/<id>/machine.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineManifest {
    pub format: u32,
    pub machine_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub hardware_model: String,
    #[serde(default)]
    pub app_version: String,
    pub first_push_ms: Option<i64>,
    pub last_push_ms: Option<i64>,
}

/// Outcome of [`Engine::archive_push`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushReport {
    /// Months whose snapshot was (re)written, oldest first.
    pub months_written: Vec<String>,
    /// Months whose snapshot was removed because this machine no longer owns
    /// any of its rows, oldest first.
    pub months_removed: Vec<String>,
    /// Rows in the written snapshots.
    pub rows_exported: u64,
    pub started_ms: i64,
    pub finished_ms: i64,
}

/// A machine folder found in the archive that holds history (at least one
/// snapshot).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveMachine {
    pub machine_id: String,
    /// This Mac's own folder.
    pub is_self: bool,
    /// From `machine.json`; `None` if it is missing, unreadable or not local.
    pub manifest: Option<MachineManifest>,
    /// Months with a snapshot, oldest first.
    pub months: Vec<String>,
    /// Snapshots whose content is not on this Mac (iCloud placeholders).
    pub not_local: u64,
}

/// Archive health for `agentbar archive status` and Settings → Archive.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveStatus {
    pub machine_id: String,
    /// [`ArchiveSink::describe`].
    pub destination: String,
    /// The destination can be used right now.
    pub available: bool,
    /// Why the archive could not be listed, if `available` but listing failed.
    pub list_error: Option<String>,
    pub last_push_ms: Option<i64>,
    pub last_pull_ms: Option<i64>,
    /// The last push/pull error, with its time.
    pub last_error: Option<String>,
    pub last_error_ms: Option<i64>,
    /// Unix ms of the last local ingest (`meta.last_ingest`).
    pub last_ingest_ms: Option<i64>,
    /// The most recent stretch of 25+ days without an ingest, `(start, end)`
    /// unix ms, reported for 30 days after it ended (see [`Engine::scan_gap`]).
    pub scan_gap: Option<(i64, i64)>,
    /// Months not yet pushed.
    pub dirty_months: Vec<String>,
    /// Events in the local database. With `0` and machines in the archive,
    /// the app offers "Restore history" (a pull).
    pub local_events: u64,
    /// Snapshots the last pulls could not import (`(key, error)`); they are
    /// retried once they change.
    pub import_errors: Vec<(String, String)>,
    /// Machine folders in the archive with at least one snapshot, by id.
    pub machines: Vec<ArchiveMachine>,
}

fn setting_ms(store: &Store, key: &str) -> Result<Option<i64>> {
    Ok(store.setting(key)?.and_then(|v| v.parse().ok()))
}

fn io_err(path: &Path, source: std::io::Error) -> ArchiveError {
    ArchiveError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn write_json<T: Serialize>(
    sink: &dyn ArchiveSink,
    dir: &Path,
    key: &str,
    value: &T,
) -> Result<()> {
    let tmp = dir.join("upload.json");
    let json = serde_json::to_vec_pretty(value).expect("manifest serializes");
    std::fs::write(&tmp, json).map_err(|e| io_err(&tmp, e))?;
    sink.put_atomic(key, &tmp)
}

/// A small object read from the archive.
enum Fetched<T> {
    Found(T),
    NotLocal,
    Missing,
}

/// Read and parse a JSON object.
fn read_json<T: for<'de> Deserialize<'de>>(
    sink: &dyn ArchiveSink,
    dir: &Path,
    key: &str,
) -> Result<Fetched<T>> {
    let tmp = dir.join("download.json");
    match sink.get(key, &tmp) {
        Ok(GetOutcome::Downloaded) => {}
        Ok(GetOutcome::NotLocal) => return Ok(Fetched::NotLocal),
        Err(ArchiveError::NotFound(_)) => return Ok(Fetched::Missing),
        Err(e) => return Err(e),
    }
    let bytes = std::fs::read(&tmp).map_err(|e| io_err(&tmp, e))?;
    serde_json::from_slice(&bytes)
        .map(Fetched::Found)
        .map_err(|e| ArchiveError::Format(format!("{key}: {e}")))
}

fn scratch_dir() -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("agentbar-archive-")
        .tempdir()
        .map_err(|e| io_err(&std::env::temp_dir(), e))
}

/// Check `archive.json`: refuse a newer format; `false` if it is missing
/// (written by [`write_archive_json`] before the first file of a push).
fn check_archive_json(sink: &dyn ArchiveSink, dir: &Path) -> Result<bool> {
    match read_json::<ArchiveManifest>(sink, dir, ARCHIVE_JSON)? {
        Fetched::Found(m) if m.format > ARCHIVE_FORMAT => Err(ArchiveError::FormatTooNew {
            found: m.format,
            supported: ARCHIVE_FORMAT,
        }),
        Fetched::Found(_) | Fetched::NotLocal => Ok(true),
        Fetched::Missing => Ok(false),
    }
}

fn write_archive_json(sink: &dyn ArchiveSink, dir: &Path) -> Result<()> {
    write_json(
        sink,
        dir,
        ARCHIVE_JSON,
        &ArchiveManifest {
            format: ARCHIVE_FORMAT,
        },
    )
}

impl Engine {
    /// Record the outcome of a push or pull in `setting`.
    pub(crate) fn record_archive_result<T>(
        &self,
        success_key: &str,
        result: &Result<T>,
    ) -> Result<()> {
        let store = self.store();
        let now = now_ms().to_string();
        match result {
            Ok(_) => {
                store.set_setting(success_key, &now)?;
                store.delete_setting(keys::LAST_ERROR)?;
                store.delete_setting(keys::LAST_ERROR_MS)?;
            }
            Err(e) => {
                store.set_setting(keys::LAST_ERROR, &e.to_string())?;
                store.set_setting(keys::LAST_ERROR_MS, &now)?;
            }
        }
        Ok(())
    }

    /// Back up this machine's rows (SPEC §4.1 "Push"): rewrite the snapshot of
    /// every dirty month, then `machine.json`. Only rows this machine owns
    /// are exported; rows imported from other machines never are.
    ///
    /// The folder holds a snapshot exactly for the months this machine owns
    /// rows in: a month left without owned rows has its snapshot deleted,
    /// and a machine with no snapshot at all writes nothing (not even
    /// `archive.json` or `machine.json`), so a restore-only Mac never shows
    /// up as a machine in the archive. Only keys in this machine's own
    /// folder are ever deleted.
    ///
    /// Holds the ingest lock for the whole push (waiting for a running
    /// ingest), so no row can change between a month's export and clearing
    /// its dirty mark. A month stays dirty if its upload fails, so the next
    /// push retries it. The outcome is recorded in `setting`
    /// ([`keys::LAST_PUSH_MS`] or [`keys::LAST_ERROR`]).
    pub fn archive_push(&self, sink: &dyn ArchiveSink, info: &MachineInfo) -> Result<PushReport> {
        let _lock = self.lock(true)?;
        self.push_recorded(sink, info)
    }

    /// Like [`Engine::archive_push`], but returns [`IngestError::Busy`] (as
    /// [`ArchiveError::Ingest`]) at once if an ingest holds the lock, so a
    /// background push never stalls behind another process. Nothing is
    /// recorded in that case; push again later.
    pub fn try_archive_push(
        &self,
        sink: &dyn ArchiveSink,
        info: &MachineInfo,
    ) -> Result<PushReport> {
        let _lock = self.lock(false)?;
        self.push_recorded(sink, info)
    }

    fn push_recorded(&self, sink: &dyn ArchiveSink, info: &MachineInfo) -> Result<PushReport> {
        let result = self.push_locked(sink, info);
        self.record_archive_result(keys::LAST_PUSH_MS, &result)?;
        result
    }

    fn push_locked(&self, sink: &dyn ArchiveSink, info: &MachineInfo) -> Result<PushReport> {
        let store = self.store();
        let started_ms = now_ms();
        let mut report = PushReport {
            started_ms,
            ..Default::default()
        };
        if !sink.available() {
            return Err(ArchiveError::Unavailable(PathBuf::from(sink.describe())));
        }
        let scratch = scratch_dir()?;
        let mut archive_json = check_archive_json(sink, scratch.path())?;
        let id = store.machine_id().to_string();
        let manifest_key = machine_json_key(&id);
        let existing: std::collections::HashSet<String> = sink
            .list(&format!("{MACHINES_PREFIX}{id}/"))?
            .into_iter()
            .map(|o| o.key)
            .collect();
        // The snapshots this machine's folder holds, kept up to date below.
        let mut snapshots: std::collections::BTreeSet<String> = existing
            .iter()
            .filter(|k| parse_snapshot_key(k).is_some_and(|(m, _)| m == id))
            .cloned()
            .collect();
        for month in store.dirty_months()? {
            let key = snapshot_key(&id, &month);
            let file = scratch.path().join(format!("events-{month}.sqlite"));
            let rows = store.export_month(&month, &file, started_ms)?;
            if rows > 0 {
                if !archive_json {
                    write_archive_json(sink, scratch.path())?;
                    archive_json = true;
                }
                sink.put_atomic(&key, &file)?;
                snapshots.insert(key);
                report.months_written.push(month.clone());
                report.rows_exported += rows;
            } else if snapshots.remove(&key) {
                // Every row of the month was handed to another machine (or
                // deleted): its snapshot goes, rather than staying as an
                // empty file that makes this Mac look like it has history.
                sink.delete(&key)?;
                report.months_removed.push(month.clone());
            }
            std::fs::remove_file(&file).map_err(|e| io_err(&file, e))?;
            store.clear_dirty_month(&month)?;
        }
        // Snapshots of months this machine no longer owns any row of, left
        // empty by an earlier version (which rewrote them instead).
        let owned: std::collections::HashSet<String> = store.owned_months()?.into_iter().collect();
        let stale: Vec<String> = snapshots
            .iter()
            .filter(|k| parse_snapshot_key(k).is_some_and(|(_, m)| !owned.contains(m)))
            .cloned()
            .collect();
        for key in stale {
            sink.delete(&key)?;
            snapshots.remove(&key);
            if let Some((_, month)) = parse_snapshot_key(&key) {
                report.months_removed.push(month.to_string());
            }
        }
        report.months_removed.sort();
        // A machine without a single snapshot has no history to show: it
        // gets no machine.json (and so no folder), and drops the one it had.
        if snapshots.is_empty() {
            if existing.contains(&manifest_key) {
                sink.delete(&manifest_key)?;
            }
            report.finished_ms = now_ms();
            return Ok(report);
        }
        let first_push_ms = match setting_ms(store, keys::FIRST_PUSH_MS)? {
            Some(ms) => ms,
            None => {
                store.set_setting(keys::FIRST_PUSH_MS, &started_ms.to_string())?;
                started_ms
            }
        };
        let manifest = MachineManifest {
            format: ARCHIVE_FORMAT,
            machine_id: id.clone(),
            name: info.name.clone(),
            hardware_model: info.hardware_model.clone(),
            app_version: info.app_version.clone(),
            first_push_ms: Some(first_push_ms),
            last_push_ms: Some(started_ms),
        };
        if !archive_json {
            write_archive_json(sink, scratch.path())?;
        }
        write_json(sink, scratch.path(), &manifest_key, &manifest)?;
        report.finished_ms = now_ms();
        Ok(report)
    }

    /// Local archive bookkeeping plus the machines found in `sink`. Does not
    /// take the ingest lock. An unavailable or unreadable destination is
    /// reported in the status, not as an error.
    pub fn archive_status(&self, sink: &dyn ArchiveSink) -> Result<ArchiveStatus> {
        let store = self.store();
        let mut status = ArchiveStatus {
            machine_id: store.machine_id().to_string(),
            destination: sink.describe(),
            available: sink.available(),
            last_push_ms: setting_ms(store, keys::LAST_PUSH_MS)?,
            last_pull_ms: setting_ms(store, keys::LAST_PULL_MS)?,
            last_error: store.setting(keys::LAST_ERROR)?,
            last_error_ms: setting_ms(store, keys::LAST_ERROR_MS)?,
            last_ingest_ms: self.last_ingest_ms()?,
            scan_gap: self.scan_gap(now_ms())?,
            dirty_months: store.dirty_months()?,
            local_events: store.event_count(None)?,
            import_errors: store
                .archive_file_errors()?
                .into_iter()
                .map(|f| (f.key, f.error.unwrap_or_default()))
                .collect(),
            ..Default::default()
        };
        if status.available {
            match list_machines(sink, store.machine_id()) {
                Ok(m) => status.machines = m,
                Err(e) => status.list_error = Some(e.to_string()),
            }
        }
        Ok(status)
    }
}

/// What a destination holds, from [`Engine::archive_probe`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveProbe {
    /// [`ArchiveSink::describe`].
    pub destination: String,
    pub available: bool,
    /// Why the archive could not be listed, if `available` but listing failed.
    pub list_error: Option<String>,
    /// Machine folders with history (this Mac's own folder has `is_self`).
    /// Unlike [`ArchiveStatus::machines`], another machine whose snapshots
    /// are all on this Mac and all empty is left out too.
    pub machines: Vec<ArchiveMachine>,
    /// Rows in the other machines' snapshots that are on this Mac: what a
    /// restore would import (before cross-machine dedupe).
    pub events: u64,
    /// Other machines' snapshots whose content is not on this Mac yet.
    pub not_local: u64,
}

impl ArchiveProbe {
    /// The destination holds history from a machine other than this one.
    pub fn has_archive(&self) -> bool {
        self.machines.iter().any(|m| !m.is_self)
    }
}

impl Engine {
    /// Look at `sink` without choosing it or writing to it: is it reachable,
    /// and does it hold an archive (for the restore offer)? Snapshots are
    /// copied to a local scratch directory to count their rows. Does not
    /// take the ingest lock.
    pub fn archive_probe(&self, sink: &dyn ArchiveSink) -> Result<ArchiveProbe> {
        let mut probe = ArchiveProbe {
            destination: sink.describe(),
            available: sink.available(),
            ..Default::default()
        };
        if !probe.available {
            return Ok(probe);
        }
        match list_machines(sink, self.store().machine_id()) {
            Ok(m) => probe.machines = m,
            Err(e) => {
                probe.list_error = Some(e.to_string());
                return Ok(probe);
            }
        }
        let scratch = scratch_dir()?;
        let tmp = scratch.path().join("probe.sqlite");
        let mut empty = std::collections::HashSet::new();
        for m in probe.machines.iter().filter(|m| !m.is_self) {
            probe.not_local += m.not_local;
            let (mut rows, mut counted) = (0, 0);
            for month in &m.months {
                let key = snapshot_key(&m.machine_id, month);
                if let Ok(GetOutcome::Downloaded) = sink.get(&key, &tmp) {
                    if let Ok(n) = crate::store::snapshot_rows(&tmp) {
                        rows += n;
                        counted += 1;
                    }
                    let _ = std::fs::remove_file(&tmp);
                }
            }
            // Every snapshot read and all empty (left by an earlier version
            // after its rows moved to another Mac): no history to offer.
            if rows == 0 && counted == m.months.len() {
                empty.insert(m.machine_id.clone());
            }
            probe.events += rows;
        }
        probe.machines.retain(|m| !empty.contains(&m.machine_id));
        Ok(probe)
    }
}

/// Every machine folder in the archive that holds at least one snapshot, with
/// its snapshots and manifest.
pub fn list_machines(sink: &dyn ArchiveSink, self_id: &str) -> Result<Vec<ArchiveMachine>> {
    let scratch = scratch_dir()?;
    let mut machines: std::collections::BTreeMap<String, ArchiveMachine> = Default::default();
    let objects = sink.list(MACHINES_PREFIX)?;
    for o in &objects {
        let Some((id, _)) = o.key[MACHINES_PREFIX.len()..].split_once('/') else {
            continue;
        };
        let m = machines
            .entry(id.to_string())
            .or_insert_with(|| ArchiveMachine {
                machine_id: id.to_string(),
                is_self: id == self_id,
                ..Default::default()
            });
        if let Some((_, month)) = parse_snapshot_key(&o.key) {
            m.months.push(month.to_string());
            if !o.local {
                m.not_local += 1;
            }
        }
    }
    // A folder without a snapshot (only a machine.json, written by earlier
    // versions on every push) holds no history: it is not a machine to show,
    // count or restore from.
    machines.retain(|_, m| !m.months.is_empty());
    for m in machines.values_mut() {
        // An unreadable manifest only loses the display name.
        m.manifest = match read_json(sink, scratch.path(), &machine_json_key(&m.machine_id)) {
            Ok(Fetched::Found(manifest)) => Some(manifest),
            _ => None,
        };
    }
    Ok(machines.into_values().collect())
}

#[cfg(test)]
mod tests;
