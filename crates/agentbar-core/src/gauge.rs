//! The menu bar ring (SPEC.md §6): today's usage relative to a baseline of
//! recent *active* days. The current logical day and zero-usage days are
//! never part of the baseline.
//!
//! Baseline modes, first that qualifies wins:
//! 1. [`GaugeMode::Weekday4w`]: history spans ≥ 28 days and the trailing 28
//!    days contain ≥ 2 active days with today's weekday → their mean.
//! 2. [`GaugeMode::Trailing7d`]: ≥ 1 active day in the trailing 7 → their mean.
//! 3. [`GaugeMode::TimeOfDay`]: fill = elapsed fraction of the logical day.
//!
//! "Active" is judged in the requested metric: in cost mode a day whose usage
//! is entirely unpriced counts as a zero day.

use crate::aggregate::{day_amounts, filter_sources};
use crate::model::SourceKind;
use crate::query::{Filter, Gauge, GaugeMode, Metric};
use crate::store::{Result, Store};
use chrono::{Duration, NaiveDate};
use std::collections::BTreeMap;

/// History needed before the weekday baseline is trusted, and its window.
pub const WEEKDAY_WINDOW_DAYS: i64 = 28;
/// Minimum active same-weekday days in the window for `Weekday4w`.
pub const WEEKDAY_MIN_ACTIVE: usize = 2;
/// Window of the trailing-days fallback.
pub const TRAILING_WINDOW_DAYS: i64 = 7;

/// The selected baseline: mode, mean value and the days averaged.
#[derive(Debug, Clone, PartialEq)]
pub struct Baseline {
    pub mode: GaugeMode,
    pub value: Option<f64>,
    pub days: Vec<NaiveDate>,
}

/// Pure baseline selection. `values` holds per-logical-day values in the
/// gauge's metric (missing days are zero); `first_day` is the earliest
/// logical day with any recorded usage.
pub fn select_baseline(
    today: NaiveDate,
    first_day: Option<NaiveDate>,
    values: &BTreeMap<NaiveDate, f64>,
) -> Baseline {
    let active = |d: &NaiveDate| values.get(d).is_some_and(|v| *v > 0.0);
    let mean = |days: &[NaiveDate]| days.iter().map(|d| values[d]).sum::<f64>() / days.len() as f64;

    let spans_window = first_day.is_some_and(|f| f <= today - Duration::days(WEEKDAY_WINDOW_DAYS));
    if spans_window {
        let mut days: Vec<NaiveDate> = (1..=WEEKDAY_WINDOW_DAYS / 7)
            .map(|w| today - Duration::days(7 * w))
            .filter(active)
            .collect();
        if days.len() >= WEEKDAY_MIN_ACTIVE {
            days.sort();
            return Baseline {
                mode: GaugeMode::Weekday4w,
                value: Some(mean(&days)),
                days,
            };
        }
    }

    let mut days: Vec<NaiveDate> = (1..=TRAILING_WINDOW_DAYS)
        .map(|n| today - Duration::days(n))
        .filter(active)
        .collect();
    if !days.is_empty() {
        days.sort();
        return Baseline {
            mode: GaugeMode::Trailing7d,
            value: Some(mean(&days)),
            days,
        };
    }

    Baseline {
        mode: GaugeMode::TimeOfDay,
        value: None,
        days: Vec::new(),
    }
}

fn first_event_ms(store: &Store, sources: &[SourceKind]) -> Result<Option<i64>> {
    let mut first: Option<i64> = None;
    for k in sources {
        if let Some((lo, _)) = store.event_ts_bounds(*k)? {
            first = Some(first.map_or(lo, |f| f.min(lo)));
        }
    }
    Ok(first)
}

/// The gauge at `now_ms`. `filter.source` selects one source (`None` =
/// enabled sources); `filter.range` is ignored.
pub fn gauge(
    store: &Store,
    filter: &Filter,
    b: &crate::time::DayBoundary,
    now_ms: i64,
    metric: Metric,
) -> Result<Gauge> {
    let sources = filter_sources(store, filter)?;
    let today = b.logical_day(now_ms);
    let since = today - Duration::days(WEEKDAY_WINDOW_DAYS.max(TRAILING_WINDOW_DAYS));
    let values: BTreeMap<NaiveDate, f64> =
        day_amounts(store, &sources, b, Some(since), Some(today))?
            .into_iter()
            .map(|(d, a)| (d, a.value(metric)))
            .collect();
    let first_day = first_event_ms(store, &sources)?.map(|ts| b.logical_day(ts));
    let today_value = values.get(&today).copied().unwrap_or(0.0);
    let baseline = select_baseline(today, first_day, &values);
    let fill = match baseline.value {
        Some(v) => today_value / v,
        None => b.elapsed_fraction(now_ms),
    };
    Ok(Gauge {
        fill,
        mode: baseline.mode,
        metric,
        today: today_value,
        baseline: baseline.value,
        baseline_days: baseline.days,
        day: today,
    })
}

#[cfg(test)]
mod tests;
