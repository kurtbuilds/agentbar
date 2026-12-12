//! UniFFI facade over `agentbar-core` for the macOS app.
//!
//! One object, [`AgentBarCore`], holds three handles on the same database so
//! that nothing the UI asks for waits behind an ingest:
//! - `reader`: the core's [`Reader`] pool. Every query and settings read goes
//!   here; under WAL it never waits for a writer.
//! - `writer`: the [`Engine`] for long writes (ingest, delete, applying
//!   downloaded rollups), behind a mutex. Calls queue behind each other.
//! - `light`: a second [`Engine`] on its own connection for short operations
//!   (settings and source flags, detection, sync bookkeeping). It
//!   never takes the ingest lock, so these return while an ingest runs.
//!
//! Every method blocks the calling thread; the app calls them off the main
//! thread.

#![allow(unsafe_code)] // The UniFFI scaffolding is `extern "C"` glue.

mod records;

pub use records::*;

use agentbar_core::settings::Settings;
use agentbar_core::sync::machine_record_name;
use agentbar_core::tokscale;
use agentbar_core::{
    DayBoundary, Engine, Env, IngestError, MachineInfo, Queries, Reader, SourceKind, Store,
    StoreError, SyncDirection,
};
use chrono_tz::Tz;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

uniffi::setup_scaffolding!("agentbar");

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum CoreError {
    /// Another ingest (possibly the CLI) holds the lock; try later.
    #[error("another AgentBar process is updating the database")]
    Busy,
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

/// `setting` key: unix ms when the user last turned `kind` on or off. A
/// source detected after onboarding is "new" until the user
/// switches it after it was detected.
fn acknowledged_key(kind: SourceKind) -> String {
    format!("source.{}.acknowledged", kind.id())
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
    /// [`AgentBarCore::open`] with an explicit environment (tests).
    pub fn open_with(
        db_path: &Path,
        time_zone: &str,
        app_version: &str,
        env: Env,
    ) -> Result<AgentBarCore> {
        let tz = parse_tz(time_zone)?;
        let writer = Engine::with_builtin_parsers(Store::open(db_path)?, env.clone())?;
        let light = Engine::with_builtin_parsers(Store::open(db_path)?, env)?;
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
        Ok(self.reader.day_boundary(tz, None)?)
    }

    fn machine_info(&self) -> &MachineInfo {
        self.machine
            .get_or_init(|| MachineInfo::detect(&self.app_version))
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
    /// IANA id (`TimeZone.current.identifier`); `app_version` goes into this
    /// Mac's machine record.
    #[uniffi::constructor]
    pub fn open(db_path: String, time_zone: String, app_version: String) -> Result<Arc<Self>> {
        let core = AgentBarCore::open_with(
            Path::new(&db_path),
            &time_zone,
            &app_version,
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
    /// false`) until onboarding has finished. Waits for an ingest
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

    /// Apply a downloaded models.dev `api.json`: merged over the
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

    /// Delete a source's stored events. Returns the rows deleted.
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
            tokscale_submit_enabled: s.tokscale_submit_enabled,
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
            tokscale_submit_enabled: settings.tokscale_submit_enabled,
        };
        Ok(next.save(light.store())?)
    }

    // ---- tokscale --------------------------------------------
    //
    // The app sends; these build the request from `tokscale login`'s token
    // and this Mac's usage, and keep the outcome (see
    // `agentbar_core::tokscale`).

    /// The submission to send now, or `None` when `tokscale login` has not
    /// saved a token on this Mac. Days run midnight to midnight in the
    /// core's time zone; only enabled sources and this Mac's events count.
    pub fn tokscale_submission(&self) -> Result<Option<CoreTokscaleSubmission>> {
        let (home, machine_id) = {
            let light = self.light();
            (
                light.env().home.clone(),
                light.store().machine_id().to_string(),
            )
        };
        let Some(creds) = tokscale::read_credentials(&home) else {
            return Ok(None);
        };
        let device = tokscale::device(&home, &machine_id);
        let tz = *self.tz.read().unwrap_or_else(|e| e.into_inner());
        let sources = self.reader.enabled_sources()?;
        let payload = tokscale::payload(
            &self.reader,
            &sources,
            tz,
            now_ms(),
            &tokscale::version_label(&self.app_version),
            Some(device.clone()),
        )?;
        let body = serde_json::to_string(&payload).map_err(|e| CoreError::Failed {
            message: e.to_string(),
        })?;
        Ok(Some(CoreTokscaleSubmission {
            url: tokscale::submit_url(tokscale::DEFAULT_API_URL),
            token: creds.token,
            username: creds.username,
            device_id: device.id,
            body,
            days: payload.summary.total_days,
            total_tokens: payload.summary.total_tokens,
            total_cost: payload.summary.total_cost,
        }))
    }

    pub fn tokscale_status(&self) -> Result<CoreTokscaleStatus> {
        let light = self.light();
        let creds = tokscale::read_credentials(&light.env().home);
        let s = tokscale::status(light.store())?;
        Ok(CoreTokscaleStatus {
            signed_in: creds.is_some(),
            username: creds.and_then(|c| c.username),
            last_attempt_ms: s.last_attempt_ms,
            last_success_ms: s.last_success_ms,
            last_error: s.last_error,
        })
    }

    /// Record a submission attempt that just finished; `error` `None` is a
    /// success.
    pub fn tokscale_record_result(&self, error: Option<String>) -> Result<()> {
        Ok(tokscale::record_result(
            self.light().store(),
            now_ms(),
            error.as_deref(),
        )?)
    }

    // ---- iCloud sync ----------------------------------------
    //
    // The app runs CloudKit; these keep the bookkeeping (see
    // `agentbar_core::sync`).

    /// Sync health and the other Macs whose rollups are stored here.
    pub fn sync_status(&self) -> Result<CoreSyncStatus> {
        Ok(self.light().sync_status()?.into())
    }

    /// Records of this Mac to save or delete. Safe to call repeatedly: a
    /// change stays pending until [`AgentBarCore::sync_rollup_sent`] or
    /// [`AgentBarCore::sync_rollup_deleted`].
    pub fn sync_pending(&self) -> Result<Vec<CorePendingRollup>> {
        let light = self.light();
        Ok(light
            .store()
            .rollup_pending()?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// Current values of this Mac's records `names` (empty groups left out).
    pub fn sync_local_rollups(&self, names: Vec<String>) -> Result<Vec<CoreLocalRollup>> {
        let light = self.light();
        Ok(light
            .store()
            .local_rollups(&names)?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// The server saved record `name` (built at `seq`).
    pub fn sync_rollup_sent(&self, name: String, seq: i64) -> Result<()> {
        Ok(self.light().store().rollup_sent(&name, seq)?)
    }

    /// The server deleted record `name` (or never had it); `seq` from
    /// [`AgentBarCore::sync_pending`].
    pub fn sync_rollup_deleted(&self, name: String, seq: i64) -> Result<()> {
        Ok(self.light().store().rollup_deleted(&name, seq)?)
    }

    /// The CloudKit change token the last download ended at (`None`: download
    /// everything).
    pub fn sync_change_token(&self) -> Result<Option<Vec<u8>>> {
        Ok(self.light().store().sync_change_token()?)
    }

    /// This Mac's machine record: its id, name, model and app version.
    pub fn sync_this_machine(&self) -> CoreMachineInfo {
        let info = self.machine_info();
        CoreMachineInfo {
            machine_id: self.light().store().machine_id().to_string(),
            name: info.name.clone(),
            hardware_model: info.hardware_model.clone(),
            app_version: info.app_version.clone(),
            updated_ms: now_ms(),
        }
    }

    /// The record name of a machine's machine record.
    pub fn sync_machine_record_name(&self, machine_id: String) -> String {
        machine_record_name(&machine_id)
    }

    /// Store one page of a download: other Macs' rollups and descriptions,
    /// deleted records (`machine-<id>` deletes a description) and the change
    /// token the page ends at, all in one transaction. This Mac's own records
    /// are ignored. Returns the rollups stored or removed.
    pub fn sync_apply_remote(
        &self,
        rollups: Vec<CoreRollup>,
        machines: Vec<CoreMachineInfo>,
        deleted: Vec<String>,
        token: Option<Vec<u8>>,
    ) -> Result<u64> {
        let rollups: Vec<_> = rollups.into_iter().map(Into::into).collect();
        let machines: Vec<_> = machines.into_iter().map(Into::into).collect();
        Ok(self
            .writer()
            .store()
            .apply_remote(&rollups, &machines, &deleted, token.as_deref())?)
    }

    /// Forget everything downloaded (signed out, account switched, zone
    /// deleted), including the change token. Returns the rollups removed.
    pub fn sync_clear_remote(&self) -> Result<u64> {
        Ok(self.writer().store().clear_remote()?)
    }

    /// Mark all of this Mac's history for upload again (a new account or a
    /// recreated zone).
    pub fn sync_reset(&self) -> Result<u64> {
        Ok(self.light().store().reset_sync()?)
    }

    /// Record the outcome of an upload (`send == true`) or download; `error`
    /// `None` is a success.
    pub fn sync_record_result(&self, send: bool, error: Option<String>) -> Result<()> {
        let direction = if send {
            SyncDirection::Send
        } else {
            SyncDirection::Fetch
        };
        Ok(self
            .light()
            .record_sync_result(direction, error.as_deref())?)
    }
}

#[cfg(test)]
mod tests;
