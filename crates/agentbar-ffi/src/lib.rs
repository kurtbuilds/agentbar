//! UniFFI facade over `agentbar-core` for the macOS app (SPEC §7).
//!
//! One object, [`AgentBarCore`], holds three handles on the same database so
//! that nothing the UI asks for waits behind an ingest:
//! - `reader`: the core's [`Reader`] pool. Every query and settings read goes
//!   here; under WAL it never waits for a writer.
//! - `writer`: the [`Engine`] for long writes (ingest, delete, archive push and
//!   pull), behind a mutex. Calls queue behind each other.
//! - `light`: a second [`Engine`] on its own connection for short operations
//!   (settings and source flags, detection, archive status and probe). It
//!   never takes the ingest lock, so these return while an ingest runs.
//!
//! Every method blocks the calling thread; the app calls them off the main
//! thread.

#![allow(unsafe_code)] // The UniFFI scaffolding is `extern "C"` glue.

mod records;

pub use records::*;

use agentbar_core::archive::{self, ArchiveError};
use agentbar_core::settings::Settings;
use agentbar_core::{
    ArchiveSink, DayBoundary, Engine, Env, FolderSink, GetOutcome, IngestError, MachineInfo,
    ObjectMeta, Reader, SourceKind, SourceParser, Store, StoreError,
};
use chrono_tz::Tz;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

uniffi::setup_scaffolding!("agentbar");

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum CoreError {
    /// Another ingest or push (possibly the CLI) holds the lock; try later.
    #[error("another AgentBar process is updating the database")]
    Busy,
    /// The archive folder's parent does not exist (iCloud Drive off, disk
    /// not mounted).
    #[error("archive destination {path} is unavailable")]
    DestinationUnavailable { path: String },
    #[error("{message}")]
    Failed { message: String },
}

impl From<StoreError> for CoreError {
    fn from(e: StoreError) -> CoreError {
        CoreError::Failed {
            message: e.to_string(),
        }
    }
}

impl From<IngestError> for CoreError {
    fn from(e: IngestError) -> CoreError {
        match e {
            IngestError::Busy => CoreError::Busy,
            e => CoreError::Failed {
                message: e.to_string(),
            },
        }
    }
}

impl From<ArchiveError> for CoreError {
    fn from(e: ArchiveError) -> CoreError {
        match e {
            ArchiveError::Ingest(e) => e.into(),
            ArchiveError::Unavailable(path) => CoreError::DestinationUnavailable {
                path: path.display().to_string(),
            },
            e => CoreError::Failed {
                message: e.to_string(),
            },
        }
    }
}

type Result<T, E = CoreError> = std::result::Result<T, E>;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn parse_tz(id: &str) -> Result<Tz> {
    id.parse().map_err(|_| CoreError::Failed {
        message: format!("unknown time zone {id:?}"),
    })
}

/// Create `root` if needed and prove a file can be written there. The probe
/// file has the sink's temp-file prefix, so listings ignore it.
fn check_writable(root: &Path) -> Result<()> {
    let unavailable = || CoreError::DestinationUnavailable {
        path: root.display().to_string(),
    };
    std::fs::create_dir_all(root).map_err(|_| unavailable())?;
    let probe = root.join(format!(".tmp-write-check-{}", std::process::id()));
    std::fs::write(&probe, b"").map_err(|_| unavailable())?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// `setting` key: unix ms when the user last turned `kind` on or off. A
/// source detected after onboarding is "new" (SPEC §9.5) until the user
/// switches it after it was detected.
fn acknowledged_key(kind: SourceKind) -> String {
    format!("source.{}.acknowledged", kind.id())
}

/// "Only on this Mac": a destination that is never available.
struct NoSink;

impl ArchiveSink for NoSink {
    fn describe(&self) -> String {
        String::new()
    }
    fn available(&self) -> bool {
        false
    }
    fn list(&self, _prefix: &str) -> agentbar_core::archive::Result<Vec<ObjectMeta>> {
        Err(ArchiveError::Unavailable(PathBuf::new()))
    }
    fn get(&self, _key: &str, _dest: &Path) -> agentbar_core::archive::Result<GetOutcome> {
        Err(ArchiveError::Unavailable(PathBuf::new()))
    }
    fn put_atomic(&self, _key: &str, _src: &Path) -> agentbar_core::archive::Result<()> {
        Err(ArchiveError::Unavailable(PathBuf::new()))
    }
    fn delete(&self, _key: &str) -> agentbar_core::archive::Result<()> {
        Err(ArchiveError::Unavailable(PathBuf::new()))
    }
}

#[derive(uniffi::Object)]
pub struct AgentBarCore {
    writer: Mutex<Engine>,
    light: Mutex<Engine>,
    reader: Reader,
    tz: RwLock<Tz>,
    app_version: String,
    machine: OnceLock<MachineInfo>,
}

impl AgentBarCore {
    /// [`AgentBarCore::open`] with explicit parsers and environment (tests).
    pub fn open_with(
        db_path: &Path,
        time_zone: &str,
        app_version: &str,
        parsers: impl Fn() -> Vec<Box<dyn SourceParser>>,
        env: Env,
    ) -> Result<AgentBarCore> {
        let tz = parse_tz(time_zone)?;
        let writer = Engine::new(Store::open(db_path)?, parsers(), env.clone())?;
        let light = Engine::new(Store::open(db_path)?, parsers(), env)?;
        let reader = writer.reader()?;
        Ok(AgentBarCore {
            writer: Mutex::new(writer),
            light: Mutex::new(light),
            reader,
            tz: RwLock::new(tz),
            app_version: app_version.to_string(),
            machine: OnceLock::new(),
        })
    }

    fn writer(&self) -> MutexGuard<'_, Engine> {
        self.writer.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn light(&self) -> MutexGuard<'_, Engine> {
        self.light.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn boundary(&self) -> Result<DayBoundary> {
        let tz = *self.tz.read().unwrap_or_else(|e| e.into_inner());
        Ok(self.reader.settings()?.day_boundary(tz))
    }

    fn machine_info(&self) -> &MachineInfo {
        self.machine
            .get_or_init(|| MachineInfo::detect(&self.app_version))
    }

    fn sink(root: &str) -> FolderSink {
        FolderSink::new(PathBuf::from(root))
    }

    fn open_sink(root: &str) -> Box<dyn ArchiveSink> {
        Box::new(Self::sink(root))
    }

    /// Absolute paths of the files still waiting to be copied.
    fn pending_paths(report: &archive::PendingCopyReport) -> Vec<String> {
        report
            .outstanding
            .iter()
            .flat_map(|p| {
                p.keys
                    .iter()
                    .map(|k| Path::new(&p.from).join(k).to_string_lossy().into_owned())
            })
            .collect()
    }

    fn source_statuses(&self, count_files: bool) -> Result<Vec<CoreSourceStatus>> {
        let light = self.light();
        let settings = light.store().settings()?;
        let mut out = Vec::new();
        for d in light.detected_sources_with(count_files)? {
            let switched_ms: Option<i64> = light
                .store()
                .setting(&acknowledged_key(d.kind))?
                .and_then(|v| v.parse().ok());
            let acknowledged = matches!(
                (switched_ms, d.detected_at), (Some(s), Some(at)) if s >= at
            );
            let detected_after_onboarding = matches!(
                (d.detected_at, settings.onboarding_completed_ms),
                (Some(at), Some(done)) if at > done
            );
            out.push(CoreSourceStatus {
                source: d.kind.into(),
                is_new: !d.enabled && !acknowledged && detected_after_onboarding,
                detected: d.is_detected(),
                file_count: d.file_count(),
                roots: d
                    .roots
                    .iter()
                    .filter(|r| r.exists)
                    .map(|r| r.path.to_string_lossy().into_owned())
                    .collect(),
                display_name: d.display_name,
                enabled: d.enabled,
                stored_events: d.event_count,
                first_event_ms: d.first_event_ms,
                last_event_ms: d.last_event_ms,
            });
        }
        Ok(out)
    }
}

#[uniffi::export]
impl AgentBarCore {
    /// Open (creating if needed) the database at `db_path`. `time_zone` is an
    /// IANA id (`TimeZone.current.identifier`); `app_version` goes into the
    /// archive's `machine.json`.
    #[uniffi::constructor]
    pub fn open(db_path: String, time_zone: String, app_version: String) -> Result<Arc<Self>> {
        let core = AgentBarCore::open_with(
            Path::new(&db_path),
            &time_zone,
            &app_version,
            agentbar_core::sources::all_parsers,
            Env::from_process(),
        )?;
        Ok(Arc::new(core))
    }

    /// The machine's time zone changed.
    pub fn set_time_zone(&self, time_zone: String) -> Result<()> {
        *self.tz.write().unwrap_or_else(|e| e.into_inner()) = parse_tz(&time_zone)?;
        Ok(())
    }

    // ---- queries (reader) ----------------------------------------------

    pub fn gauge(&self, filter: CoreFilter, metric: CoreMetric) -> Result<CoreGauge> {
        let b = self.boundary()?;
        Ok(self
            .reader
            .gauge(&filter.to_core()?, &b, now_ms(), metric.into())?
            .into())
    }

    pub fn summary(&self, filter: CoreFilter) -> Result<CoreSummary> {
        let b = self.boundary()?;
        Ok(self
            .reader
            .summary(&filter.to_core()?, &b, now_ms())?
            .into())
    }

    pub fn daily(&self, filter: CoreFilter) -> Result<Vec<CoreDayPoint>> {
        let b = self.boundary()?;
        let points = self.reader.daily(&filter.to_core()?, &b, now_ms())?;
        Ok(points.into_iter().map(Into::into).collect())
    }

    pub fn weekly(&self, filter: CoreFilter) -> Result<Vec<CoreWeekPoint>> {
        let b = self.boundary()?;
        let points = self.reader.weekly(&filter.to_core()?, &b, now_ms())?;
        Ok(points.into_iter().map(Into::into).collect())
    }

    pub fn weekday_avg(
        &self,
        filter: CoreFilter,
        metric: CoreMetric,
    ) -> Result<Vec<CoreWeekdayPoint>> {
        let b = self.boundary()?;
        let points = self
            .reader
            .weekday_avg(&filter.to_core()?, &b, now_ms(), metric.into())?;
        Ok(points.into_iter().map(Into::into).collect())
    }

    pub fn heatmap(&self, filter: CoreFilter, metric: CoreMetric) -> Result<Vec<CoreHeatCell>> {
        let b = self.boundary()?;
        let cells = self
            .reader
            .heatmap(&filter.to_core()?, &b, now_ms(), metric.into())?;
        Ok(cells.into_iter().map(Into::into).collect())
    }

    pub fn projects(&self, filter: CoreFilter, metric: CoreMetric) -> Result<Vec<CoreProjectRow>> {
        let b = self.boundary()?;
        let rows = self
            .reader
            .projects(&filter.to_core()?, &b, metric.into())?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    // ---- sources (light) -------------------------------------------------

    /// Stored sources with a cheap on-disk check (roots exist; files are not
    /// counted, `file_count` is 0).
    pub fn sources(&self) -> Result<Vec<CoreSourceStatus>> {
        self.source_statuses(false)
    }

    /// Like [`AgentBarCore::sources`], also counting log files (onboarding).
    pub fn detected_sources(&self) -> Result<Vec<CoreSourceStatus>> {
        self.source_statuses(true)
    }

    pub fn set_source_enabled(&self, source: CoreSource, enabled: bool) -> Result<()> {
        let light = self.light();
        let kind = source.into();
        light.store().set_source_enabled(kind, enabled)?;
        light
            .store()
            .set_setting(&acknowledged_key(kind), &now_ms().to_string())?;
        Ok(())
    }

    /// An empty name restores the default.
    pub fn rename_source(&self, source: CoreSource, name: String) -> Result<()> {
        Ok(self.light().store().rename_source(source.into(), &name)?)
    }

    /// Existing log roots of enabled sources, for the file watcher.
    pub fn watch_roots(&self) -> Result<Vec<String>> {
        Ok(self
            .source_statuses(false)?
            .into_iter()
            .filter(|s| s.enabled)
            .flat_map(|s| s.roots)
            .collect())
    }

    // ---- writes (writer) -------------------------------------------------

    /// Incremental ingest of every enabled source. Does nothing (`ran ==
    /// false`) until onboarding has finished (SPEC §9.5). Waits for an ingest
    /// running in another process.
    pub fn ingest(&self) -> Result<CoreIngestReport> {
        let writer = self.writer();
        if !writer.store().settings()?.onboarding_completed() {
            return Ok(CoreIngestReport {
                ran: false,
                events_upserted: 0,
                files_seen: 0,
                files_parsed: 0,
                file_errors: 0,
                started_ms: now_ms(),
                finished_ms: now_ms(),
            });
        }
        Ok(writer.ingest()?.into())
    }

    /// Apply a downloaded models.dev `api.json` (SPEC §5): merged over the
    /// active and bundled tables, stored costs recomputed if prices changed.
    /// Invalid data changes nothing and is an error.
    pub fn refresh_prices(&self, models_dev_json: String) -> Result<CorePriceRefresh> {
        use agentbar_core::pricing::PriceRefreshError;
        match self.writer().apply_models_dev(&models_dev_json) {
            Ok(r) => Ok(r.into()),
            Err(PriceRefreshError::Ingest(e)) => Err(e.into()),
            Err(e) => Err(CoreError::Failed {
                message: e.to_string(),
            }),
        }
    }

    /// Delete a source's stored events (SPEC §9.5). Returns the rows deleted.
    pub fn delete_source_data(&self, source: CoreSource) -> Result<u64> {
        Ok(self.writer().delete_source_data(source.into())?)
    }

    // ---- settings ------------------------------------------------------

    pub fn settings(&self) -> Result<CoreSettings> {
        let s = self.reader.settings()?;
        Ok(CoreSettings {
            rollover_hour: s.rollover_hour,
            onboarding_completed: s.onboarding_completed(),
            price_refresh_enabled: s.price_refresh_enabled,
            last_price_refresh_ms: s.last_price_refresh_ms,
            show_unpriced_warnings: s.show_unpriced_warnings,
        })
    }

    pub fn set_settings(&self, settings: CoreSettings) -> Result<()> {
        if settings.rollover_hour > 23 {
            return Err(CoreError::Failed {
                message: format!("rollover hour {} is not 0–23", settings.rollover_hour),
            });
        }
        let light = self.light();
        let current = light.store().settings()?;
        let next = Settings {
            rollover_hour: settings.rollover_hour,
            onboarding_completed_ms: if settings.onboarding_completed {
                current.onboarding_completed_ms.or(Some(now_ms()))
            } else {
                None
            },
            price_refresh_enabled: settings.price_refresh_enabled,
            last_price_refresh_ms: current.last_price_refresh_ms,
            show_unpriced_warnings: settings.show_unpriced_warnings,
        };
        Ok(next.save(light.store())?)
    }

    // ---- archive ---------------------------------------------------------
    //
    // `root` is the archive folder itself (`…/AgentBar`).

    /// Archive health and the machines in the archive at `root` (`None`:
    /// "Only on this Mac", local bookkeeping only).
    pub fn archive_status(&self, root: Option<String>) -> Result<CoreArchiveStatus> {
        let light = self.light();
        let mut status: CoreArchiveStatus = match &root {
            Some(root) => light.archive_status(&Self::sink(root))?.into(),
            None => light.archive_status(&NoSink)?.into(),
        };
        let here = root.map(|r| Self::sink(&r).describe());
        status.pending_copy = light
            .pending_copies()?
            .iter()
            .filter(|p| Some(&p.from) != here.as_ref())
            .map(|p| p.keys.len() as u64)
            .sum();
        Ok(status)
    }

    /// Absolute paths of the files in `root` that moving away from it would
    /// leave behind because they are iCloud placeholders (other Macs' files
    /// only). The app asks iCloud to download them before switching. Empty
    /// if `root` can't be listed.
    pub fn archive_not_local_paths(&self, root: String) -> Result<Vec<String>> {
        let sink = Self::sink(&root);
        if !sink.root().exists() {
            return Ok(Vec::new());
        }
        let keys =
            archive::not_local_keys(&sink, self.light().store().machine_id()).unwrap_or_default();
        Ok(keys
            .iter()
            .map(|k| sink.root().join(k).to_string_lossy().into_owned())
            .collect())
    }

    /// What `root` holds, without writing anything.
    pub fn archive_probe(&self, root: String) -> Result<CoreArchiveProbe> {
        Ok(self.light().archive_probe(&Self::sink(&root))?.into())
    }

    /// Back up this Mac's changed months to `root`. With `wait == false`,
    /// returns [`CoreError::Busy`] instead of waiting for another process's
    /// ingest.
    pub fn archive_push(&self, root: String, wait: bool) -> Result<CorePushReport> {
        let writer = self.writer();
        let sink = Self::sink(&root);
        let info = self.machine_info();
        let report = if wait {
            writer.archive_push(&sink, info)?
        } else {
            writer.try_archive_push(&sink, info)?
        };
        Ok(report.into())
    }

    /// The stored archive destination (the app's own encoding), `None` if
    /// never chosen.
    pub fn archive_destination(&self) -> Result<Option<String>> {
        Ok(self.reader.setting(archive::keys::DESTINATION)?)
    }

    /// Switch the archive to `destination` (stored as given) whose folder is
    /// `to_root` (`None`: no archive). SPEC §9.6: the existing files of
    /// `from_root` are copied first (other Macs' snapshots; this Mac's are
    /// rewritten from the database), then the setting switches and this
    /// Mac's history is pushed. Files of `from_root` that are still iCloud
    /// placeholders are remembered and copied by a later
    /// [`AgentBarCore::archive_pull`] once downloaded; nothing is ever
    /// removed from `from_root`. A `to_root` that can't be written fails
    /// with [`CoreError::DestinationUnavailable`] and changes nothing.
    pub fn set_archive_destination(
        &self,
        destination: String,
        from_root: Option<String>,
        to_root: Option<String>,
    ) -> Result<CoreSwitchReport> {
        let writer = self.writer();
        let mut report = CoreSwitchReport {
            copied: 0,
            already_there: 0,
            not_local: 0,
            not_local_paths: Vec::new(),
            push: None,
        };
        let Some(to_root) = to_root else {
            writer
                .store()
                .set_setting(archive::keys::DESTINATION, &destination)?;
            return Ok(report);
        };
        check_writable(Path::new(&to_root))?;
        let to = Self::sink(&to_root);
        if let Some(from_root) = from_root.filter(|f| *f != to_root) {
            let from = Self::sink(&from_root);
            // An unreachable old destination has nothing to copy.
            if from.root().exists() {
                let copy = archive::copy_archive(&from, &to, writer.store().machine_id())?;
                report.copied = copy.copied;
                report.already_there = copy.already_there;
                writer.add_pending_copy(&from.describe(), &copy.not_local)?;
            }
        }
        // Also what earlier switches left behind (and is downloaded by now).
        let pending = writer.copy_pending(&to, &Self::open_sink)?;
        report.copied += pending.copied;
        report.not_local = pending.outstanding_files();
        report.not_local_paths = Self::pending_paths(&pending);
        writer.store().mark_owned_months_dirty()?;
        writer
            .store()
            .set_setting(archive::keys::DESTINATION, &destination)?;
        if !writer.store().dirty_months()?.is_empty() {
            report.push = Some(writer.archive_push(&to, self.machine_info())?.into());
        }
        Ok(report)
    }

    /// Import other Macs' snapshots from `root` (the restore, on an empty
    /// database).
    ///
    /// First copies files that earlier destination changes left behind as
    /// iCloud placeholders, if they have been downloaded since, so the pull
    /// imports them too.
    pub fn archive_pull(&self, root: String) -> Result<CorePullReport> {
        let sink = Self::sink(&root);
        let writer = self.writer();
        let pending = if sink.available() {
            writer.copy_pending(&sink, &Self::open_sink)?
        } else {
            Default::default()
        };
        let report = writer.archive_pull(&sink)?;
        let mut out = CorePullReport::new(report, sink.root());
        out.pending_copied = pending.copied;
        out.pending_copy_paths = Self::pending_paths(&pending);
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
