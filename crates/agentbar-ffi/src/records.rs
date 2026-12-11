//! Plain FFI records mirroring the app's Swift models (`UsageModels.swift`,
//! `ArchiveModels.swift`), and their conversions from the core types.
//!
//! Every name has a `Core` prefix so the generated Swift types never collide
//! with the app's own (`UsageSummary`, `ArchiveStatus`, ...). Times are unix
//! milliseconds; logical days are [`CoreDate`]s.

use agentbar_core::archive::{self, ArchiveMachine};
use agentbar_core::{
    Amount, DayPoint, Filter, Gauge, GaugeMode, HeatCell, IngestReport, Metric, ProjectRow,
    PullReport, PushReport, SourceKind, Summary, TokenBreakdown, WeekPoint, WeekdayPoint,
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

/// A source as stored plus what is on disk (SPEC §9.5).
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

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CoreArchiveMachine {
    pub machine_id: String,
    pub is_self: bool,
    /// From `machine.json`; empty if unknown.
    pub name: String,
    pub hardware_model: String,
    pub first_push_ms: Option<i64>,
    pub last_push_ms: Option<i64>,
    /// `'YYYY-MM'` months with a snapshot, oldest first.
    pub months: Vec<String>,
    /// Snapshots not downloaded from iCloud yet.
    pub not_local: u64,
}

impl From<ArchiveMachine> for CoreArchiveMachine {
    fn from(m: ArchiveMachine) -> CoreArchiveMachine {
        let manifest = m.manifest.unwrap_or_default();
        CoreArchiveMachine {
            machine_id: m.machine_id,
            is_self: m.is_self,
            name: manifest.name,
            hardware_model: manifest.hardware_model,
            first_push_ms: manifest.first_push_ms,
            last_push_ms: manifest.last_push_ms,
            months: m.months,
            not_local: m.not_local,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CoreArchiveStatus {
    pub machine_id: String,
    /// The archive folder (`…/AgentBar`); empty for "Only on this Mac".
    pub destination: String,
    pub available: bool,
    pub list_error: Option<String>,
    pub last_push_ms: Option<i64>,
    pub last_pull_ms: Option<i64>,
    pub last_error: Option<String>,
    pub last_error_ms: Option<i64>,
    pub last_ingest_ms: Option<i64>,
    pub scan_gap_start_ms: Option<i64>,
    pub scan_gap_end_ms: Option<i64>,
    pub dirty_months: Vec<String>,
    pub local_events: u64,
    pub import_errors: u64,
    pub machines: Vec<CoreArchiveMachine>,
    /// Files an earlier destination change could not copy yet because they
    /// were iCloud placeholders; copied here once downloaded.
    pub pending_copy: u64,
}

impl From<archive::ArchiveStatus> for CoreArchiveStatus {
    fn from(s: archive::ArchiveStatus) -> CoreArchiveStatus {
        CoreArchiveStatus {
            machine_id: s.machine_id,
            destination: s.destination,
            available: s.available,
            list_error: s.list_error,
            last_push_ms: s.last_push_ms,
            last_pull_ms: s.last_pull_ms,
            last_error: s.last_error,
            last_error_ms: s.last_error_ms,
            last_ingest_ms: s.last_ingest_ms,
            scan_gap_start_ms: s.scan_gap.map(|g| g.0),
            scan_gap_end_ms: s.scan_gap.map(|g| g.1),
            dirty_months: s.dirty_months,
            local_events: s.local_events,
            import_errors: s.import_errors.len() as u64,
            machines: s.machines.into_iter().map(Into::into).collect(),
            pending_copy: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CoreArchiveProbe {
    pub destination: String,
    pub available: bool,
    pub list_error: Option<String>,
    /// Holds history from a machine other than this one.
    pub has_archive: bool,
    pub machines: Vec<CoreArchiveMachine>,
    /// Rows a restore would import (before dedupe).
    pub events: u64,
    pub not_local: u64,
}

impl From<archive::ArchiveProbe> for CoreArchiveProbe {
    fn from(p: archive::ArchiveProbe) -> CoreArchiveProbe {
        CoreArchiveProbe {
            has_archive: p.has_archive(),
            destination: p.destination,
            available: p.available,
            list_error: p.list_error,
            machines: p.machines.into_iter().map(Into::into).collect(),
            events: p.events,
            not_local: p.not_local,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CorePushReport {
    pub months_written: Vec<String>,
    pub rows_exported: u64,
    pub finished_ms: i64,
}

impl From<PushReport> for CorePushReport {
    fn from(r: PushReport) -> CorePushReport {
        CorePushReport {
            months_written: r.months_written,
            rows_exported: r.rows_exported,
            finished_ms: r.finished_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CorePullReport {
    pub files_seen: u64,
    pub files_imported: u64,
    pub events_upserted: u64,
    pub rows_skipped: u64,
    /// Absolute paths of snapshots iCloud has not downloaded yet; the app
    /// asks the system to download them, and the next pull imports them.
    pub not_local_paths: Vec<String>,
    pub errors: Vec<String>,
    pub finished_ms: i64,
    /// Files left behind by an earlier destination change that were copied
    /// here before this pull.
    pub pending_copied: u64,
    /// Absolute paths (in the old destination) of files still waiting to be
    /// copied because iCloud has not downloaded them; the app asks for them.
    pub pending_copy_paths: Vec<String>,
}

impl CorePullReport {
    pub fn new(r: PullReport, root: &std::path::Path) -> CorePullReport {
        CorePullReport {
            files_seen: r.files_seen,
            files_imported: r.files_imported,
            events_upserted: r.events_upserted,
            rows_skipped: r.rows_skipped,
            not_local_paths: r
                .not_local
                .iter()
                .map(|k| root.join(k).to_string_lossy().into_owned())
                .collect(),
            errors: r
                .errors
                .into_iter()
                .map(|e| format!("{}: {}", e.key, e.message))
                .collect(),
            finished_ms: r.finished_ms,
            pending_copied: 0,
            pending_copy_paths: Vec::new(),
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

/// Outcome of `AgentBarCore::set_archive_destination`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CoreSwitchReport {
    /// Other Macs' files copied from the previous destination.
    pub copied: u64,
    /// Files the new destination already had (kept).
    pub already_there: u64,
    /// Files of the previous destination(s) that weren't on this Mac (iCloud
    /// placeholders) and so weren't copied yet. They are remembered and
    /// copied by a later `archive_pull` once downloaded.
    pub not_local: u64,
    /// Their absolute paths, for the app to request their download.
    pub not_local_paths: Vec<String>,
    /// This Mac's history written to the new destination, if any.
    pub push: Option<CorePushReport>,
}
