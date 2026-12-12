//! Pull: import other machines' snapshots (SPEC §4.1 "Pull" and "Restore").

use super::{
    ARCHIVE_JSON, ArchiveError, ArchiveManifest, ArchiveSink, Fetched, GetOutcome, MACHINES_PREFIX,
    Result, keys, parse_snapshot_key, read_json, scratch_dir,
};
use crate::ingest::{Engine, now_ms};
use crate::store::{ArchiveFile, read_snapshot};
use std::path::PathBuf;

/// A snapshot that could not be imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullIssue {
    pub key: String,
    pub message: String,
    /// `true` if the file itself is bad (not SQLite, truncated, wrong owner,
    /// newer format): it is not retried until it changes. `false` for a
    /// failed download, which is retried on the next pull.
    pub corrupt: bool,
}

/// Outcome of [`Engine::archive_pull`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullReport {
    /// Snapshots of other machines found in the archive.
    pub files_seen: u64,
    /// Snapshots imported in this pull.
    pub files_imported: u64,
    /// Snapshots skipped because their size and modified time match the
    /// last pull (including known-corrupt files).
    pub files_unchanged: u64,
    /// Rows inserted or changed by the imports.
    pub events_upserted: u64,
    /// Rows in imported snapshots that were not stored (unknown source,
    /// implausible timestamp).
    pub rows_skipped: u64,
    /// Snapshots imported earlier that are gone from the archive.
    pub files_gone: u64,
    /// Rows this machine had handed to another machine that it took back,
    /// because that machine's snapshot no longer holds them or is gone
    /// (SPEC §4.1 "Cross-Mac dedupe"). They are exported on the next push.
    pub events_reclaimed: u64,
    /// Keys whose content is not on this Mac (iCloud placeholders). The app
    /// should ask iCloud to download them; the next pull retries them.
    pub not_local: Vec<String>,
    /// Snapshots that could not be imported; the pull itself still succeeds.
    pub errors: Vec<PullIssue>,
    pub started_ms: i64,
    pub finished_ms: i64,
}

impl Engine {
    /// Import every other machine's snapshots that changed since the last
    /// pull (by size and modified time, tracked in `archive_file`). Rows go
    /// through the normal merge rules with the snapshot's machine as the
    /// claimed owner, so re-importing is harmless and a call present on
    /// several Macs is stored once.
    ///
    /// On an empty database this is the **restore**: every machine folder in
    /// the archive, including this Mac's own folder from before its database
    /// was lost (it has a different `machine_id` now), is imported. Run it
    /// before the first ingest so local logs merge into the restored rows.
    ///
    /// This machine's own current folder is skipped: its rows originate here.
    /// A row this machine handed to another machine is taken back when that
    /// machine's snapshot of the month no longer holds it, or the snapshot is
    /// gone (see [`crate::Store::import_snapshot`]), so a row dropped by its
    /// owner ("Delete stored data") stays in the archive through the other
    /// Macs that still have it.
    /// Downloads and validation run without the ingest lock; it is taken per
    /// snapshot only while its rows are written, so an ingest is never
    /// blocked for long. A bad or missing snapshot is reported in
    /// [`PullReport`] and does not fail the pull; an unavailable destination
    /// or an unreadable listing does. The outcome is recorded in `setting`
    /// ([`keys::LAST_PULL_MS`] or [`keys::LAST_ERROR`]).
    pub fn archive_pull(&self, sink: &dyn ArchiveSink) -> Result<PullReport> {
        let result = self.pull(sink);
        self.record_archive_result(keys::LAST_PULL_MS, &result)?;
        result
    }

    fn pull(&self, sink: &dyn ArchiveSink) -> Result<PullReport> {
        let store = self.store();
        let started_ms = now_ms();
        let mut report = PullReport {
            started_ms,
            ..Default::default()
        };
        if !sink.available() {
            return Err(ArchiveError::Unavailable(PathBuf::from(sink.describe())));
        }
        let scratch = scratch_dir()?;
        if let Fetched::Found(m) = read_json::<ArchiveManifest>(sink, scratch.path(), ARCHIVE_JSON)?
            && m.format > super::ARCHIVE_FORMAT
        {
            return Err(ArchiveError::FormatTooNew {
                found: m.format,
                supported: super::ARCHIVE_FORMAT,
            });
        }
        let self_id = store.machine_id().to_string();
        let listed = sink.list(MACHINES_PREFIX)?;
        let listed_keys: std::collections::HashSet<String> =
            listed.iter().map(|o| o.key.clone()).collect();
        for (n, object) in listed.into_iter().enumerate() {
            let Some((machine, month)) = parse_snapshot_key(&object.key) else {
                continue;
            };
            if machine == self_id {
                continue;
            }
            report.files_seen += 1;
            let mut file = ArchiveFile {
                key: object.key.clone(),
                machine_id: machine.to_string(),
                month: month.to_string(),
                size: object.size,
                modified_ms: object.modified_ms,
                error: None,
            };
            let unchanged = store
                .archive_file(&file.key)?
                .is_some_and(|f| f.size == file.size && f.modified_ms == file.modified_ms);
            if unchanged {
                report.files_unchanged += 1;
                continue;
            }
            if !object.local {
                report.not_local.push(file.key);
                continue;
            }
            let tmp = scratch.path().join(format!("{n}.sqlite"));
            match sink.get(&file.key, &tmp) {
                Ok(GetOutcome::Downloaded) => {}
                Ok(GetOutcome::NotLocal) => {
                    report.not_local.push(file.key);
                    continue;
                }
                Err(e) => {
                    report.errors.push(PullIssue {
                        key: file.key,
                        message: e.to_string(),
                        corrupt: false,
                    });
                    continue;
                }
            }
            let snapshot = read_snapshot(&tmp, machine, month, now_ms());
            let _ = std::fs::remove_file(&tmp);
            let _lock = self.lock(true)?;
            match snapshot {
                Ok(snap) => {
                    let pricing = self.sync_pricing()?;
                    let import = store.import_snapshot(&snap, &file, &pricing, now_ms())?;
                    report.events_upserted += import.upserted;
                    report.events_reclaimed += import.reclaimed;
                    report.rows_skipped += snap.skipped;
                    report.files_imported += 1;
                }
                Err(e) => {
                    let message = e.to_string();
                    file.error = Some(message.clone());
                    store.record_archive_file(&file, now_ms())?;
                    report.errors.push(PullIssue {
                        key: file.key,
                        message,
                        corrupt: true,
                    });
                }
            }
        }
        // Snapshots that disappeared: their machine owns nothing in that
        // month any more, so rows still handed to it here are taken back.
        for file in store.others_archive_files()? {
            if listed_keys.contains(&file.key) {
                continue;
            }
            let _lock = self.lock(true)?;
            report.events_reclaimed += store.forget_archive_file(&file)?;
            report.files_gone += 1;
        }
        report.finished_ms = now_ms();
        Ok(report)
    }
}

#[cfg(test)]
mod tests;
