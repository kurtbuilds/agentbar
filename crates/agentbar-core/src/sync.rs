//! iCloud sync: every Mac uploads hourly rollups of its own
//! usage to the user's private CloudKit database and downloads the other
//! Macs' rollups.
//!
//! The core knows nothing about CloudKit; the app drives it. The core keeps
//! the bookkeeping:
//!
//! - **Upload.** Triggers on `usage_event` mark every changed
//!   (UTC hour, source, model, project) group of rows this machine owns in
//!   `rollup_dirty`. [`crate::Store::rollup_pending`] turns the marks into
//!   record names to save or delete; [`crate::Store::local_rollups`] builds
//!   the records' values when CloudKit asks for them; and
//!   [`crate::Store::rollup_sent`] / [`crate::Store::rollup_deleted`] clear a
//!   mark once the server has the change, unless the group changed again
//!   while it was in flight.
//! - **Download.** [`crate::Store::apply_remote`] stores other machines'
//!   rollups in `remote_rollup`, which every query adds to the local events.
//!   This machine's own records are never applied: its events are the
//!   source of truth for them.
//!
//! Rollups carry tokens, cost (priced when sent), the number of events and
//! the count of tokens without a price. They have no session ids, so the
//! Projects table counts sessions from local events only.

use crate::ingest::{Engine, fnv1a, now_ms};
use crate::model::{SourceKind, TokenBreakdown};
use crate::store::{Store, StoreError};

/// Width of a rollup: one UTC hour.
pub const HOUR_MS: i64 = 3_600_000;

/// `setting` keys of sync health, written by the app through
/// [`Engine::record_sync_result`].
pub mod keys {
    /// Unix ms of the last successful upload.
    pub const LAST_SEND_MS: &str = "sync.last_send_ms";
    /// Unix ms of the last successful download.
    pub const LAST_FETCH_MS: &str = "sync.last_fetch_ms";
    /// Message of the last failed upload or download; cleared by a success.
    pub const LAST_ERROR: &str = "sync.last_error";
    /// Unix ms of [`LAST_ERROR`].
    pub const LAST_ERROR_MS: &str = "sync.last_error_ms";
    /// Hex of the CloudKit change token the last download ended at.
    pub const CHANGE_TOKEN: &str = "sync.change_token";
}

/// The usage of one (UTC hour, source, model, project) group on one machine.
#[derive(Debug, Clone, PartialEq)]
pub struct Rollup {
    /// CloudKit record name: see [`rollup_name`].
    pub name: String,
    pub machine_id: String,
    /// UTC ms of the hour start (a multiple of [`HOUR_MS`]).
    pub hour_ms: i64,
    pub source: SourceKind,
    pub model: String,
    /// `None` = events without a working directory.
    pub project: Option<String>,
    pub tokens: TokenBreakdown,
    /// Sum of priced events.
    pub cost_usd: f64,
    /// Tokens of events without a known price.
    pub unpriced_tokens: u64,
    pub events: u64,
}

/// A rollup record of this machine waiting to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRollup {
    pub name: String,
    /// `true`: the group has no rows left and its record must be deleted.
    pub delete: bool,
    /// The group's change counter now, to hand back to
    /// [`Store::rollup_deleted`] (a save uses its [`LocalRollup::seq`]).
    pub seq: i64,
}

/// A local rollup with the change counter it was built at, to hand back to
/// [`Store::rollup_sent`].
#[derive(Debug, Clone, PartialEq)]
pub struct LocalRollup {
    pub rollup: Rollup,
    pub seq: i64,
}

/// Another machine's description, from its machine record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteMachine {
    pub machine_id: String,
    pub name: String,
    pub hardware_model: String,
    pub app_version: String,
    /// When that machine last wrote its record (unix ms).
    pub updated_ms: i64,
}

/// Describes this Mac in its machine record.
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

/// A machine whose rollups this database holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncMachine {
    pub machine_id: String,
    /// From its machine record; `None` if that hasn't arrived.
    pub info: Option<RemoteMachine>,
    pub rollups: u64,
    pub events: u64,
    /// First and last hour with usage (unix ms).
    pub first_hour_ms: i64,
    pub last_hour_ms: i64,
}

/// Sync health for Settings and the window notices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncStatus {
    pub machine_id: String,
    pub last_send_ms: Option<i64>,
    pub last_fetch_ms: Option<i64>,
    pub last_error: Option<String>,
    pub last_error_ms: Option<i64>,
    /// Unix ms of the last local ingest.
    pub last_ingest_ms: Option<i64>,
    /// The most recent stretch of 25+ days without an ingest, `(start, end)`
    /// unix ms (see [`Engine::scan_gap`]).
    pub scan_gap: Option<(i64, i64)>,
    /// Groups changed since they were last sent.
    pub pending_rollups: u64,
    /// Events in the local database.
    pub local_events: u64,
    /// Other machines with rollups here, by id.
    pub machines: Vec<SyncMachine>,
}

/// Which half of a sync [`Engine::record_sync_result`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDirection {
    Send,
    Fetch,
}

/// The record name of a machine's rollup of one group:
/// `<machine>-<hour ms>-<16 hex digits of FNV-1a over source, model and
/// project>`. Stable across processes, under CloudKit's 255-byte limit, and
/// free of the user's paths.
pub fn rollup_name(
    machine_id: &str,
    hour_ms: i64,
    source: &str,
    model: &str,
    project: &str,
) -> String {
    let bytes = source
        .bytes()
        .chain([0])
        .chain(model.bytes())
        .chain([0])
        .chain(project.bytes());
    format!("{machine_id}-{hour_ms}-{:016x}", fnv1a(bytes))
}

/// The record name of a machine's description record.
pub fn machine_record_name(machine_id: &str) -> String {
    format!("machine-{machine_id}")
}

fn setting_ms(store: &Store, key: &str) -> Result<Option<i64>, StoreError> {
    Ok(store.setting(key)?.and_then(|v| v.parse().ok()))
}

impl Engine {
    /// Sync bookkeeping plus the machines whose rollups are stored here.
    pub fn sync_status(&self) -> Result<SyncStatus, StoreError> {
        let store = self.store();
        Ok(SyncStatus {
            machine_id: store.machine_id().to_string(),
            last_send_ms: setting_ms(store, keys::LAST_SEND_MS)?,
            last_fetch_ms: setting_ms(store, keys::LAST_FETCH_MS)?,
            last_error: store.setting(keys::LAST_ERROR)?,
            last_error_ms: setting_ms(store, keys::LAST_ERROR_MS)?,
            last_ingest_ms: self.last_ingest_ms()?,
            scan_gap: self.scan_gap(now_ms())?,
            pending_rollups: store.pending_rollup_count()?,
            local_events: store.event_count(None)?,
            machines: store.sync_machines()?,
        })
    }

    /// Record the outcome of an upload or download: a success stores its
    /// time and clears the last error; a failure stores the error.
    pub fn record_sync_result(
        &self,
        direction: SyncDirection,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        let store = self.store();
        let now = now_ms().to_string();
        match error {
            None => {
                let key = match direction {
                    SyncDirection::Send => keys::LAST_SEND_MS,
                    SyncDirection::Fetch => keys::LAST_FETCH_MS,
                };
                store.set_setting(key, &now)?;
                store.delete_setting(keys::LAST_ERROR)?;
                store.delete_setting(keys::LAST_ERROR_MS)?;
            }
            Some(e) => {
                store.set_setting(keys::LAST_ERROR, e)?;
                store.set_setting(keys::LAST_ERROR_MS, &now)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
