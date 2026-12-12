//! Plain FFI records mirroring the app's Swift models (`UsageModels.swift`,
//! `SyncModels.swift`), and their conversions from the core types.
//!
//! Every name has a `Core` prefix so the generated Swift types never collide
//! with the app's own (`UsageSummary`, `SyncStatus`, ...). Times are unix
//! milliseconds; logical days are [`CoreDate`]s.

use agentbar_core::{
    Amount, DayPoint, Filter, Gauge, GaugeMode, HeatCell, IngestReport, LocalRollup, Metric,
    PendingRollup, ProjectRow, RemoteMachine, Rollup, SourceKind, Summary, SyncMachine, SyncStatus,
    TokenBreakdown, WeekPoint, WeekdayPoint,
};
use chrono::{Datelike, NaiveDate};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum CoreSource {
    Claude,
    Codex,
    Antigravity,
}

impl From<CoreSource> for SourceKind {
    fn from(s: CoreSource) -> SourceKind {
        match s {
            CoreSource::Claude => SourceKind::Claude,
            CoreSource::Codex => SourceKind::Codex,
            CoreSource::Antigravity => SourceKind::Antigravity,
        }
    }
}

impl From<SourceKind> for CoreSource {
    fn from(k: SourceKind) -> CoreSource {
        match k {
            SourceKind::Claude => CoreSource::Claude,
            SourceKind::Codex => CoreSource::Codex,
            SourceKind::Antigravity => CoreSource::Antigravity,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CoreMetric {
    Cost,
    Tokens,
}

impl From<CoreMetric> for Metric {
    fn from(m: CoreMetric) -> Metric {
        match m {
            CoreMetric::Cost => Metric::Cost,
            CoreMetric::Tokens => Metric::Tokens,
        }
    }
}

/// A calendar date (a logical day).
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct CoreDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl From<NaiveDate> for CoreDate {
    fn from(d: NaiveDate) -> CoreDate {
        CoreDate {
            year: d.year(),
            month: d.month(),
            day: d.day(),
        }
    }
}

impl CoreDate {
    pub fn to_naive(self) -> Option<NaiveDate> {
        NaiveDate::from_ymd_opt(self.year, self.month, self.day)
    }
}

#[derive(Debug, Clone, Default, PartialEq, uniffi::Record)]
pub struct CoreFilter {
    pub since: Option<CoreDate>,
    pub until: Option<CoreDate>,
    /// `None` = Overall (all enabled sources).
    pub source: Option<CoreSource>,
}

impl CoreFilter {
    pub fn to_core(&self) -> Result<Filter, crate::CoreError> {
        let day = |d: Option<CoreDate>| match d {
            None => Ok(None),
            Some(d) => d.to_naive().map(Some).ok_or(crate::CoreError::Failed {
                message: format!("invalid date {}-{}-{}", d.year, d.month, d.day),
            }),
        };
        Ok(Filter {
            range: agentbar_core::DateRange {
                since: day(self.since)?,
                until: day(self.until)?,
            },
            source: self.source.map(Into::into),
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, uniffi::Record)]
pub struct CoreTokens {
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
}

impl From<TokenBreakdown> for CoreTokens {
    fn from(t: TokenBreakdown) -> CoreTokens {
        CoreTokens {
            input: t.input,
            output: t.output,
            reasoning: t.reasoning,
            cache_read: t.cache_read,
            cache_write_5m: t.cache_write_5m,
            cache_write_1h: t.cache_write_1h,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, uniffi::Record)]
pub struct CoreAmount {
    pub cost_usd: f64,
    pub tokens: CoreTokens,
    pub unpriced_tokens: u64,
    pub events: u64,
}

impl From<Amount> for CoreAmount {
    fn from(a: Amount) -> CoreAmount {
        CoreAmount {
            cost_usd: a.cost_usd,
            tokens: a.tokens.into(),
            unpriced_tokens: a.unpriced_tokens,
            events: a.events,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CoreSummary {
    pub today: CoreAmount,
    pub this_week: CoreAmount,
    pub this_month: CoreAmount,
    pub all_time: CoreAmount,
    pub first_event_ms: Option<i64>,
    pub last_event_ms: Option<i64>,
}

impl From<Summary> for CoreSummary {
    fn from(s: Summary) -> CoreSummary {
        CoreSummary {
            today: s.today.into(),
            this_week: s.this_week.into(),
            this_month: s.this_month.into(),
            all_time: s.all_time.into(),
            first_event_ms: s.first_event_ms,
            last_event_ms: s.last_event_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CoreDayPoint {
    pub day: CoreDate,
    pub amount: CoreAmount,
}

impl From<DayPoint> for CoreDayPoint {
    fn from(p: DayPoint) -> CoreDayPoint {
        CoreDayPoint {
            day: p.day.into(),
            amount: p.amount.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CoreSourceAmount {
    pub source: CoreSource,
    pub amount: CoreAmount,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CoreWeekPoint {
    pub week_start: CoreDate,
    pub amount: CoreAmount,
    pub by_source: Vec<CoreSourceAmount>,
}

impl From<WeekPoint> for CoreWeekPoint {
    fn from(p: WeekPoint) -> CoreWeekPoint {
        CoreWeekPoint {
            week_start: p.week_start.into(),
            amount: p.amount.into(),
            by_source: p
                .by_source
                .into_iter()
                .map(|s| CoreSourceAmount {
                    source: s.source.into(),
                    amount: s.amount.into(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CoreWeekdayPoint {
    /// 0 = Monday … 6 = Sunday.
    pub weekday: u8,
    pub avg_cost_usd: f64,
    pub avg_metric_tokens: f64,
    pub active_days: u32,
}

impl From<WeekdayPoint> for CoreWeekdayPoint {
    fn from(p: WeekdayPoint) -> CoreWeekdayPoint {
        CoreWeekdayPoint {
            weekday: p.weekday,
            avg_cost_usd: p.avg_cost_usd,
            avg_metric_tokens: p.avg_metric_tokens,
            active_days: p.active_days,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CoreHeatCell {
    pub day: CoreDate,
    pub amount: CoreAmount,
    pub level: u8,
}

impl From<HeatCell> for CoreHeatCell {
    fn from(c: HeatCell) -> CoreHeatCell {
        CoreHeatCell {
            day: c.day.into(),
            amount: c.amount.into(),
            level: c.level,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CoreProjectRow {
    pub project: String,
    pub name: String,
    pub amount: CoreAmount,
    pub sessions: u64,
    pub last_active_ms: i64,
}

impl From<ProjectRow> for CoreProjectRow {
    fn from(p: ProjectRow) -> CoreProjectRow {
        CoreProjectRow {
            project: p.project,
            name: p.name,
            amount: p.amount.into(),
            sessions: p.sessions,
            last_active_ms: p.last_active_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CoreGaugeMode {
    Weekday4w,
    Trailing7d,
    TimeOfDay,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CoreGauge {
    pub fill: f64,
    pub mode: CoreGaugeMode,
    pub metric: CoreMetric,
    pub today: f64,
    pub baseline: Option<f64>,
    pub baseline_days: Vec<CoreDate>,
    pub day: CoreDate,
}

impl From<Gauge> for CoreGauge {
    fn from(g: Gauge) -> CoreGauge {
        CoreGauge {
            fill: g.fill,
            mode: match g.mode {
                GaugeMode::Weekday4w => CoreGaugeMode::Weekday4w,
                GaugeMode::Trailing7d => CoreGaugeMode::Trailing7d,
                GaugeMode::TimeOfDay => CoreGaugeMode::TimeOfDay,
            },
            metric: match g.metric {
                Metric::Cost => CoreMetric::Cost,
                Metric::Tokens => CoreMetric::Tokens,
            },
            today: g.today,
            baseline: g.baseline,
            baseline_days: g.baseline_days.into_iter().map(Into::into).collect(),
            day: g.day.into(),
        }
    }
}

/// A source as stored plus what is on disk.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CoreSourceStatus {
    pub source: CoreSource,
    pub display_name: String,
    pub enabled: bool,
    /// Any root exists on disk.
    pub detected: bool,
    /// Detected after onboarding, never turned on or off since, and off.
    pub is_new: bool,
    /// Roots that exist on disk.
    pub roots: Vec<String>,
    /// Log files under the roots; 0 when not counted (see `sources`).
    pub file_count: u64,
    pub stored_events: u64,
    pub first_event_ms: Option<i64>,
    pub last_event_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CoreSettings {
    pub rollover_hour: u8,
    pub onboarding_completed: bool,
    pub price_refresh_enabled: bool,
    /// Read-only: ignored by `set_settings`.
    pub last_price_refresh_ms: Option<i64>,
    pub show_unpriced_warnings: bool,
    /// Submit this Mac's usage to tokscale in the background.
    pub tokscale_submit_enabled: bool,
}

/// A ready-to-send tokscale submission: `POST url` with
/// `Authorization: Bearer token` and `body` as JSON.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CoreTokscaleSubmission {
    pub url: String,
    pub token: String,
    pub username: Option<String>,
    pub device_id: String,
    pub body: String,
    pub days: u64,
    pub total_tokens: u64,
    pub total_cost: f64,
}

/// tokscale sign-in and the outcome of past submissions.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CoreTokscaleStatus {
    /// `tokscale login` has saved a token on this Mac.
    pub signed_in: bool,
    pub username: Option<String>,
    pub last_attempt_ms: Option<i64>,
    pub last_success_ms: Option<i64>,
    /// The last attempt's error; `None` after a success.
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CoreIngestReport {
    /// `false` if nothing ran because onboarding has not finished.
    pub ran: bool,
    pub events_upserted: u64,
    pub files_seen: u64,
    pub files_parsed: u64,
    /// Per-file problems (unreadable or malformed logs).
    pub file_errors: u64,
    pub started_ms: i64,
    pub finished_ms: i64,
}

impl From<IngestReport> for CoreIngestReport {
    fn from(r: IngestReport) -> CoreIngestReport {
        CoreIngestReport {
            ran: true,
            events_upserted: r.events_upserted(),
            files_seen: r.sources.iter().map(|s| s.files_seen).sum(),
            files_parsed: r.sources.iter().map(|s| s.files_parsed).sum(),
            file_errors: r.errors().count() as u64,
            started_ms: r.started_ms,
            finished_ms: r.finished_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CoreRollup {
    /// CloudKit record name.
    pub name: String,
    pub machine_id: String,
    /// UTC hour start, unix ms.
    pub hour_ms: i64,
    pub source: CoreSource,
    pub model: String,
    pub project: Option<String>,
    pub tokens: CoreTokens,
    pub cost_usd: f64,
    pub unpriced_tokens: u64,
    pub events: u64,
}

impl From<Rollup> for CoreRollup {
    fn from(r: Rollup) -> CoreRollup {
        CoreRollup {
            name: r.name,
            machine_id: r.machine_id,
            hour_ms: r.hour_ms,
            source: r.source.into(),
            model: r.model,
            project: r.project,
            tokens: r.tokens.into(),
            cost_usd: r.cost_usd,
            unpriced_tokens: r.unpriced_tokens,
            events: r.events,
        }
    }
}

impl From<CoreRollup> for Rollup {
    fn from(r: CoreRollup) -> Rollup {
        let t = r.tokens;
        Rollup {
            name: r.name,
            machine_id: r.machine_id,
            hour_ms: r.hour_ms,
            source: r.source.into(),
            model: r.model,
            project: r.project,
            tokens: TokenBreakdown {
                input: t.input,
                output: t.output,
                reasoning: t.reasoning,
                cache_read: t.cache_read,
                cache_write_5m: t.cache_write_5m,
                cache_write_1h: t.cache_write_1h,
            },
            cost_usd: r.cost_usd,
            unpriced_tokens: r.unpriced_tokens,
            events: r.events,
        }
    }
}

/// A local rollup and the change counter it was built at.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CoreLocalRollup {
    pub rollup: CoreRollup,
    pub seq: i64,
}

impl From<LocalRollup> for CoreLocalRollup {
    fn from(l: LocalRollup) -> CoreLocalRollup {
        CoreLocalRollup {
            rollup: l.rollup.into(),
            seq: l.seq,
        }
    }
}

/// A record of this Mac to save, or to delete.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CorePendingRollup {
    pub name: String,
    pub delete: bool,
    /// Change counter to hand back with a delete.
    pub seq: i64,
}

impl From<PendingRollup> for CorePendingRollup {
    fn from(p: PendingRollup) -> CorePendingRollup {
        CorePendingRollup {
            name: p.name,
            delete: p.delete,
            seq: p.seq,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CoreMachineInfo {
    pub machine_id: String,
    pub name: String,
    pub hardware_model: String,
    pub app_version: String,
    pub updated_ms: i64,
}

impl From<RemoteMachine> for CoreMachineInfo {
    fn from(m: RemoteMachine) -> CoreMachineInfo {
        CoreMachineInfo {
            machine_id: m.machine_id,
            name: m.name,
            hardware_model: m.hardware_model,
            app_version: m.app_version,
            updated_ms: m.updated_ms,
        }
    }
}

impl From<CoreMachineInfo> for RemoteMachine {
    fn from(m: CoreMachineInfo) -> RemoteMachine {
        RemoteMachine {
            machine_id: m.machine_id,
            name: m.name,
            hardware_model: m.hardware_model,
            app_version: m.app_version,
            updated_ms: m.updated_ms,
        }
    }
}

/// Another Mac whose rollups are stored here.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CoreSyncMachine {
    pub machine_id: String,
    /// From its machine record, once downloaded.
    pub info: Option<CoreMachineInfo>,
    pub rollups: u64,
    pub events: u64,
    pub first_hour_ms: i64,
    pub last_hour_ms: i64,
}

impl From<SyncMachine> for CoreSyncMachine {
    fn from(m: SyncMachine) -> CoreSyncMachine {
        CoreSyncMachine {
            machine_id: m.machine_id,
            info: m.info.map(Into::into),
            rollups: m.rollups,
            events: m.events,
            first_hour_ms: m.first_hour_ms,
            last_hour_ms: m.last_hour_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CoreSyncStatus {
    pub machine_id: String,
    pub last_send_ms: Option<i64>,
    pub last_fetch_ms: Option<i64>,
    pub last_error: Option<String>,
    pub last_error_ms: Option<i64>,
    pub last_ingest_ms: Option<i64>,
    pub scan_gap_start_ms: Option<i64>,
    pub scan_gap_end_ms: Option<i64>,
    pub pending_rollups: u64,
    pub local_events: u64,
    pub machines: Vec<CoreSyncMachine>,
}

impl From<SyncStatus> for CoreSyncStatus {
    fn from(s: SyncStatus) -> CoreSyncStatus {
        CoreSyncStatus {
            machine_id: s.machine_id,
            last_send_ms: s.last_send_ms,
            last_fetch_ms: s.last_fetch_ms,
            last_error: s.last_error,
            last_error_ms: s.last_error_ms,
            last_ingest_ms: s.last_ingest_ms,
            scan_gap_start_ms: s.scan_gap.map(|g| g.0),
            scan_gap_end_ms: s.scan_gap.map(|g| g.1),
            pending_rollups: s.pending_rollups,
            local_events: s.local_events,
            machines: s.machines.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct CorePriceRefresh {
    pub changed: bool,
    pub models: u64,
    pub repriced: u64,
}

impl From<agentbar_core::pricing::PriceRefresh> for CorePriceRefresh {
    fn from(r: agentbar_core::pricing::PriceRefresh) -> CorePriceRefresh {
        CorePriceRefresh {
            changed: r.changed,
            models: r.models as u64,
            repriced: r.repriced,
        }
    }
}
