//! Moving to another destination (SPEC §9.6: "Changing the destination copies
//! the existing files to the new one before switching").
//!
//! Files of the old destination that are only iCloud placeholders can't be
//! copied yet. Their keys are remembered as a [`PendingCopy`] in `setting`
//! ([`keys::PENDING_COPY`]) and [`Engine::copy_pending`] copies them to the
//! current destination once iCloud has downloaded them, so no other Mac's
//! history is left behind. The old destination is only ever read.

use super::{ArchiveError, ArchiveSink, GetOutcome, MACHINES_PREFIX, Result, keys, scratch_dir};
use crate::ingest::Engine;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Outcome of [`copy_archive`] and [`copy_keys`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyReport {
    /// Objects copied to the new destination.
    pub copied: u64,
    /// Objects the new destination already had (kept; merged by the next
    /// pull).
    pub already_there: u64,
    /// Keys whose content is not on this Mac (iCloud placeholders); they
    /// were not copied.
    pub not_local: Vec<String>,
}

/// Keys of `from` that [`copy_archive`] would skip because their content is
/// not on this Mac (iCloud placeholders), excluding `self_id`'s own folder.
/// The app asks iCloud to download these before switching away.
pub fn not_local_keys(from: &dyn ArchiveSink, self_id: &str) -> Result<Vec<String>> {
    let own = format!("{MACHINES_PREFIX}{self_id}/");
    Ok(from
        .list("")?
        .into_iter()
        .filter(|o| !o.local && !o.key.starts_with(&own))
        .map(|o| o.key)
        .collect())
}

/// Copy every object of `from` that `to` lacks, except `self_id`'s own
/// machine folder: the caller marks this machine's months dirty and pushes
/// them to `to` instead, so they are written from the database rather than
/// from possibly stale copies. Objects `to` already has are left alone.
pub fn copy_archive(
    from: &dyn ArchiveSink,
    to: &dyn ArchiveSink,
    self_id: &str,
) -> Result<CopyReport> {
    let own = format!("{MACHINES_PREFIX}{self_id}/");
    let keys: Vec<String> = from
        .list("")?
        .into_iter()
        .filter(|o| !o.key.starts_with(&own))
        .map(|o| o.key)
        .collect();
    copy_keys(from, to, &keys)
}

/// Copy `keys` from `from` to `to`, skipping those `to` already has. A key
/// `from` no longer has is dropped; one that is still a placeholder is
/// reported in [`CopyReport::not_local`].
pub fn copy_keys(
    from: &dyn ArchiveSink,
    to: &dyn ArchiveSink,
    keys: &[String],
) -> Result<CopyReport> {
    let mut report = CopyReport::default();
    let existing: HashSet<String> = to.list("")?.into_iter().map(|o| o.key).collect();
    let scratch = scratch_dir()?;
    let tmp = scratch.path().join("copy");
    for key in keys {
        if existing.contains(key) {
            report.already_there += 1;
            continue;
        }
        match from.get(key, &tmp) {
            Ok(GetOutcome::Downloaded) => {
                to.put_atomic(key, &tmp)?;
                report.copied += 1;
            }
            Ok(GetOutcome::NotLocal) => report.not_local.push(key.clone()),
            Err(ArchiveError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(report)
}

/// Files a destination change could not copy yet, remembered in `setting`
/// ([`keys::PENDING_COPY`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingCopy {
    /// The old destination ([`ArchiveSink::describe`], a folder path).
    pub from: String,
    /// Keys there that were iCloud placeholders.
    pub keys: Vec<String>,
}

impl Engine {
    /// Outstanding copies from earlier destination changes.
    pub fn pending_copies(&self) -> Result<Vec<PendingCopy>> {
        let raw = self.store().setting(keys::PENDING_COPY)?;
        // A malformed value only loses the reminder; the files stay in place.
        Ok(raw
            .and_then(|r| serde_json::from_str(&r).ok())
            .unwrap_or_default())
    }

    fn save_pending_copies(&self, pending: &[PendingCopy]) -> Result<()> {
        let store = self.store();
        if pending.is_empty() {
            store.delete_setting(keys::PENDING_COPY)?;
        } else {
            let json = serde_json::to_string(pending).expect("pending copies serialize");
            store.set_setting(keys::PENDING_COPY, &json)?;
        }
        Ok(())
    }

    /// Remember `keys` of the old destination `from` for [`Engine::copy_pending`].
    pub fn add_pending_copy(&self, from: &str, keys: &[String]) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let mut pending = self.pending_copies()?;
        let entry = match pending.iter_mut().find(|p| p.from == from) {
            Some(entry) => entry,
            None => {
                pending.push(PendingCopy {
                    from: from.to_string(),
                    keys: Vec::new(),
                });
                pending.last_mut().expect("just pushed")
            }
        };
        for key in keys {
            if !entry.keys.contains(key) {
                entry.keys.push(key.clone());
            }
        }
        self.save_pending_copies(&pending)
    }

    /// Copy the remembered keys that are now on this Mac to `to`, the current
    /// destination; `open` gives the sink of an old destination. Keys still
    /// not downloaded, and every key of an old destination that is
    /// unavailable or fails, are kept for the next call. Entries whose old
    /// destination is `to` itself are done.
    pub fn copy_pending(
        &self,
        to: &dyn ArchiveSink,
        open: &dyn Fn(&str) -> Box<dyn ArchiveSink>,
    ) -> Result<PendingCopyReport> {
        let pending = self.pending_copies()?;
        let mut report = PendingCopyReport::default();
        if pending.is_empty() {
            return Ok(report);
        }
        let here = to.describe();
        for entry in pending {
            if entry.from == here {
                continue;
            }
            let from = open(&entry.from);
            if !from.available() || !to.available() {
                report.outstanding.push(entry);
                continue;
            }
            match copy_keys(from.as_ref(), to, &entry.keys) {
                Ok(r) => {
                    report.copied += r.copied;
                    if !r.not_local.is_empty() {
                        report.outstanding.push(PendingCopy {
                            from: entry.from,
                            keys: r.not_local,
                        });
                    }
                }
                Err(_) => report.outstanding.push(entry),
            }
        }
        self.save_pending_copies(&report.outstanding)?;
        Ok(report)
    }
}

/// Outcome of [`Engine::copy_pending`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingCopyReport {
    /// Files copied to the current destination.
    pub copied: u64,
    /// What is still waiting (saved for the next call).
    pub outstanding: Vec<PendingCopy>,
}

impl PendingCopyReport {
    /// Number of files still waiting.
    pub fn outstanding_files(&self) -> u64 {
        self.outstanding.iter().map(|p| p.keys.len() as u64).sum()
    }
}
