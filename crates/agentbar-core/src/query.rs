//! Result types returned by the query layer (Stack A) and consumed by the CLI,
//! the FFI layer and — mirrored as Swift structs — the app (Stack C).
//!
//! Every result carries both cost and tokens, so the `$ | Tokens` toggle is a
//! pure presentation concern.

use crate::model::{SourceKind, TokenBreakdown};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// Which number the UI is showing. Charts in `Tokens` mode and the gauge use
/// [`TokenBreakdown::metric_tokens`] (excludes cache reads).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Metric {
    #[default]
    Cost,
    Tokens,
}

/// Inclusive range of logical days. `None` = unbounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DateRange {
    pub since: Option<NaiveDate>,
    pub until: Option<NaiveDate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Filter {
    pub range: DateRange,
    /// `None` = Overall (all *enabled* sources).
    pub source: Option<SourceKind>,
}

/// A summed quantity of usage.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Amount {
    /// Sum of priced events only.
    pub cost_usd: f64,
    pub tokens: TokenBreakdown,
    /// Tokens (by `total()`) belonging to events with no known price.
    /// Non-zero means `cost_usd` is a lower bound.
    pub unpriced_tokens: u64,
    pub events: u64,
}

impl Amount {
    pub fn value(&self, metric: Metric) -> f64 {
        match metric {
            Metric::Cost => self.cost_usd,
            Metric::Tokens => self.tokens.metric_tokens() as f64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SourceAmount {
    pub source: SourceKind,
    pub amount: Amount,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DayPoint {
    pub day: NaiveDate,
    pub amount: Amount,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeekPoint {
    /// Monday of the ISO week (logical days).
    pub week_start: NaiveDate,
    pub amount: Amount,
    /// Per-source split (enabled sources with non-zero usage), for stacking.
    pub by_source: Vec<SourceAmount>,
}

/// Average per **active** day (days with zero usage are excluded).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeekdayPoint {
    /// 0 = Monday … 6 = Sunday.
    pub weekday: u8,
    pub avg_cost_usd: f64,
    pub avg_metric_tokens: f64,
    pub active_days: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeatCell {
    pub day: NaiveDate,
    pub amount: Amount,
    /// 0 (none) ..= 4 (busiest), relative to the max day in the result set,
    /// for the requested metric. Thresholds: >0, ≥25%, ≥50%, ≥75% of max.
    pub level: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectRow {
    /// Git root (or cwd when not in a repo); `"(unknown)"` when no cwd.
    pub project: String,
    /// Last path component, for display.
    pub name: String,
    pub amount: Amount,
    pub sessions: u64,
    pub last_active_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub today: Amount,
    /// Current ISO week (Mon..today), logical days.
    pub this_week: Amount,
    /// Current calendar month of logical days.
    pub this_month: Amount,
    pub all_time: Amount,
    pub first_event_ms: Option<i64>,
    pub last_event_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GaugeMode {
    /// Mean of active same-weekday days in the trailing 28 days.
    Weekday4w,
    /// Mean of active days in the trailing 7 days.
    Trailing7d,
    /// No usable history: fill = elapsed fraction of the logical day.
    TimeOfDay,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gauge {
    /// 0.0 = empty, 1.0 = one full ring, >1.0 = laps.
    pub fill: f64,
    pub mode: GaugeMode,
    pub metric: Metric,
    /// Today's value in `metric` units.
    pub today: f64,
    /// Baseline in `metric` units; `None` in `TimeOfDay` mode.
    pub baseline: Option<f64>,
    /// Logical days averaged into `baseline`.
    pub baseline_days: Vec<NaiveDate>,
    pub day: NaiveDate,
}
