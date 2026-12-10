//! Aggregation queries (SPEC.md §6) returning the [`crate::query`] structs.
//!
//! Days are *logical* days ([`DayBoundary::logical_day`]), bucketed in Rust
//! with the caller's timezone and rollover hour. SQL only pre-filters on
//! `ts_utc` using [`DayBoundary::day_range_ms`]; at the expected scale
//! (~10⁵ events/year) loading a range and folding it is cheap.
//!
//! Every function is deterministic: "now" is passed in as `now_ms`.
//! `Filter::source == None` means Overall = all *enabled* sources.

use crate::model::{SourceKind, TokenBreakdown};
use crate::query::{
    Amount, DateRange, DayPoint, Filter, HeatCell, Metric, ProjectRow, SourceAmount, Summary,
    WeekPoint, WeekdayPoint,
};
use crate::store::{EVENT_COLUMNS, Result, Store, StoredEvent, stored_event_from_row};
use crate::time::{DayBoundary, week_start, weekday_index};
use chrono::{Datelike, Duration, NaiveDate};
use rusqlite::types::Value;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

/// Label used for events without a working directory.
pub const UNKNOWN_PROJECT: &str = "(unknown)";

/// Days in the default heatmap window (trailing 365 days including today).
pub const HEATMAP_DAYS: i64 = 365;

/// Per-model totals, for the CLI's tokei-style summary table.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRow {
    pub source: SourceKind,
    pub model: String,
    pub amount: Amount,
}

/// Add one stored event to an [`Amount`].
pub fn accumulate(a: &mut Amount, tokens: &TokenBreakdown, cost_usd: Option<f64>) {
    a.tokens += *tokens;
    a.events += 1;
    match cost_usd {
        Some(c) => a.cost_usd += c,
        None => a.unpriced_tokens += tokens.total(),
    }
}

fn add_event(a: &mut Amount, e: &StoredEvent) {
    accumulate(a, &e.tokens, e.cost_usd);
}

/// A day counts as active if it has any recorded tokens.
pub fn is_active(a: &Amount) -> bool {
    a.events > 0 && a.tokens.total() > 0
}

/// Sources covered by `filter`: the one requested, or every enabled source.
pub fn filter_sources(store: &Store, filter: &Filter) -> Result<Vec<SourceKind>> {
    match filter.source {
        Some(k) => Ok(vec![k]),
        None => store.enabled_sources(),
    }
}

/// Load the events of `sources` whose logical day falls in `[since, until]`
/// (inclusive, either end open).
pub fn load_events(
    store: &Store,
    sources: &[SourceKind],
    b: &DayBoundary,
    since: Option<NaiveDate>,
    until: Option<NaiveDate>,
) -> Result<Vec<StoredEvent>> {
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let start = since.map_or(i64::MIN, |d| b.day_start_ms(d));
    let end = until.map_or(i64::MAX, |d| b.day_range_ms(d).1);
    let ids: Vec<Value> = sources
        .iter()
        .map(|k| Value::Text(k.id().to_string()))
        .collect();
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT {EVENT_COLUMNS} FROM usage_event
         WHERE ts_utc >= ? AND ts_utc < ? AND source_id IN ({placeholders})
         ORDER BY ts_utc"
    );
    let mut params: Vec<Value> = vec![Value::Integer(start), Value::Integer(end)];
    params.extend(ids);
    let mut stmt = store.conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params), stored_event_from_row)?;
    let mut out = Vec::new();
    for r in rows {
        let e = r?;
        let day = b.logical_day(e.ts_ms);
        if since.is_none_or(|s| day >= s) && until.is_none_or(|u| day <= u) {
            out.push(e);
        }
    }
    Ok(out)
}

/// Per-logical-day totals (only days with events).
pub fn day_amounts(
    store: &Store,
    sources: &[SourceKind],
    b: &DayBoundary,
    since: Option<NaiveDate>,
    until: Option<NaiveDate>,
) -> Result<BTreeMap<NaiveDate, Amount>> {
    let mut days: BTreeMap<NaiveDate, Amount> = BTreeMap::new();
    for e in load_events(store, sources, b, since, until)? {
        add_event(days.entry(b.logical_day(e.ts_ms)).or_default(), &e);
    }
    Ok(days)
}

/// Resolve an open-ended range to concrete days: `since` defaults to the
/// first day with data, `until` to today. `None` if there is nothing to show.
fn concrete_range(
    range: &DateRange,
    first_day: Option<NaiveDate>,
    today: NaiveDate,
) -> Option<(NaiveDate, NaiveDate)> {
    let start = range.since.or(first_day)?;
    let end = range.until.unwrap_or(today);
    (start <= end).then_some((start, end))
}

fn days_between(start: NaiveDate, end: NaiveDate) -> impl Iterator<Item = NaiveDate> {
    start.iter_days().take_while(move |d| *d <= end)
}

pub fn summary(store: &Store, filter: &Filter, b: &DayBoundary, now_ms: i64) -> Result<Summary> {
    let sources = filter_sources(store, filter)?;
    let today = b.logical_day(now_ms);
    let week = week_start(today);
    let month = today.with_day(1).expect("day 1 exists");
    let mut s = Summary {
        today: Amount::default(),
        this_week: Amount::default(),
        this_month: Amount::default(),
        all_time: Amount::default(),
        first_event_ms: None,
        last_event_ms: None,
    };
    for e in load_events(store, &sources, b, filter.range.since, filter.range.until)? {
        let day = b.logical_day(e.ts_ms);
        add_event(&mut s.all_time, &e);
        if day <= today {
            if day == today {
                add_event(&mut s.today, &e);
            }
            if day >= week {
                add_event(&mut s.this_week, &e);
            }
            if day >= month {
                add_event(&mut s.this_month, &e);
            }
        }
        s.first_event_ms = Some(s.first_event_ms.map_or(e.ts_ms, |t| t.min(e.ts_ms)));
        s.last_event_ms = Some(s.last_event_ms.map_or(e.ts_ms, |t| t.max(e.ts_ms)));
    }
    Ok(s)
}

/// One point per logical day in the range (zero days included), so charts
/// get a dense series. An open `since` starts at the first day with data;
/// an open `until` ends today.
pub fn daily(
    store: &Store,
    filter: &Filter,
    b: &DayBoundary,
    now_ms: i64,
) -> Result<Vec<DayPoint>> {
    let sources = filter_sources(store, filter)?;
    let days = day_amounts(store, &sources, b, filter.range.since, filter.range.until)?;
    let today = b.logical_day(now_ms);
    let Some((start, end)) = concrete_range(&filter.range, days.keys().next().copied(), today)
    else {
        return Ok(Vec::new());
    };
    Ok(days_between(start, end)
        .map(|day| DayPoint {
            day,
            amount: days.get(&day).copied().unwrap_or_default(),
        })
        .collect())
}

/// One point per ISO week (Monday start) overlapping the range, dense, with
/// a per-source split (non-zero sources only, in [`SourceKind`] order).
pub fn weekly(
    store: &Store,
    filter: &Filter,
    b: &DayBoundary,
    now_ms: i64,
) -> Result<Vec<WeekPoint>> {
    let sources = filter_sources(store, filter)?;
    let events = load_events(store, &sources, b, filter.range.since, filter.range.until)?;
    let today = b.logical_day(now_ms);
    let first_day = events.first().map(|e| b.logical_day(e.ts_ms));
    let Some((start, end)) = concrete_range(&filter.range, first_day, today) else {
        return Ok(Vec::new());
    };
    let mut weeks: BTreeMap<NaiveDate, (Amount, BTreeMap<SourceKind, Amount>)> = BTreeMap::new();
    let mut w = week_start(start);
    while w <= end {
        weeks.insert(w, Default::default());
        w += Duration::days(7);
    }
    for e in &events {
        let Some(entry) = weeks.get_mut(&week_start(b.logical_day(e.ts_ms))) else {
            continue;
        };
        add_event(&mut entry.0, e);
        add_event(entry.1.entry(e.source).or_default(), e);
    }
    Ok(weeks
        .into_iter()
        .map(|(week_start, (amount, by_source))| WeekPoint {
            week_start,
            amount,
            by_source: by_source
                .into_iter()
                .filter(|(_, a)| is_active(a))
                .map(|(source, amount)| SourceAmount { source, amount })
                .collect(),
        })
        .collect())
}

/// Average per **active** day for each weekday (Monday first). The current
/// logical day is excluded: it is still in progress and would drag its
/// weekday's average down (the gauge baseline excludes it too).
pub fn weekday_avg(
    store: &Store,
    filter: &Filter,
    b: &DayBoundary,
    now_ms: i64,
) -> Result<Vec<WeekdayPoint>> {
    let sources = filter_sources(store, filter)?;
    let today = b.logical_day(now_ms);
    let days = day_amounts(store, &sources, b, filter.range.since, filter.range.until)?;
    let mut sums = [(0.0f64, 0.0f64, 0u32); 7];
    for (day, a) in days.iter().filter(|(d, a)| **d != today && is_active(a)) {
        let s = &mut sums[usize::from(weekday_index(*day))];
        s.0 += a.cost_usd;
        s.1 += a.tokens.metric_tokens() as f64;
        s.2 += 1;
    }
    Ok(sums
        .iter()
        .enumerate()
        .map(|(i, &(cost, tokens, n))| {
            let avg = |x: f64| if n == 0 { 0.0 } else { x / f64::from(n) };
            WeekdayPoint {
                weekday: i as u8,
                avg_cost_usd: avg(cost),
                avg_metric_tokens: avg(tokens),
                active_days: n,
            }
        })
        .collect())
}

/// Heat level 0..=4 of `value` relative to `max` (see [`HeatCell::level`]).
pub fn heat_level(value: f64, max: f64) -> u8 {
    if value <= 0.0 || max <= 0.0 {
        0
    } else if value >= 0.75 * max {
        4
    } else if value >= 0.5 * max {
        3
    } else if value >= 0.25 * max {
        2
    } else {
        1
    }
}

/// Dense day cells for a contribution-style heatmap. Default window: the
/// trailing [`HEATMAP_DAYS`] days ending at `until` (or today). For a year
/// view pass `since = Jan 1`, `until = Dec 31`.
pub fn heatmap(
    store: &Store,
    filter: &Filter,
    b: &DayBoundary,
    now_ms: i64,
    metric: Metric,
) -> Result<Vec<HeatCell>> {
    let sources = filter_sources(store, filter)?;
    let end = filter.range.until.unwrap_or_else(|| b.logical_day(now_ms));
    let start = filter
        .range
        .since
        .unwrap_or(end - Duration::days(HEATMAP_DAYS - 1));
    if start > end {
        return Ok(Vec::new());
    }
    let days = day_amounts(store, &sources, b, Some(start), Some(end))?;
    let max = days
        .values()
        .map(|a| a.value(metric))
        .fold(0.0f64, f64::max);
    Ok(days_between(start, end)
        .map(|day| {
            let amount = days.get(&day).copied().unwrap_or_default();
            HeatCell {
                day,
                level: heat_level(amount.value(metric), max),
                amount,
            }
        })
        .collect())
}

/// Usage per project (git root, or cwd outside a repo), busiest first by
/// `metric`.
pub fn projects(
    store: &Store,
    filter: &Filter,
    b: &DayBoundary,
    metric: Metric,
) -> Result<Vec<ProjectRow>> {
    let sources = filter_sources(store, filter)?;
    struct Acc {
        amount: Amount,
        sessions: HashSet<(SourceKind, Rc<str>)>,
        last: i64,
    }
    let mut by: BTreeMap<String, Acc> = BTreeMap::new();
    for e in load_events(store, &sources, b, filter.range.since, filter.range.until)? {
        let key = e.project.clone().unwrap_or_else(|| UNKNOWN_PROJECT.into());
        let acc = by.entry(key).or_insert_with(|| Acc {
            amount: Amount::default(),
            sessions: HashSet::new(),
            last: i64::MIN,
        });
        add_event(&mut acc.amount, &e);
        if let Some(s) = &e.session_id {
            acc.sessions.insert((e.source, Rc::from(s.as_str())));
        }
        acc.last = acc.last.max(e.ts_ms);
    }
    let mut rows: Vec<ProjectRow> = by
        .into_iter()
        .map(|(project, acc)| ProjectRow {
            name: project_name(&project),
            project,
            amount: acc.amount,
            sessions: acc.sessions.len() as u64,
            last_active_ms: acc.last,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.amount
            .value(metric)
            .total_cmp(&a.amount.value(metric))
            .then_with(|| a.project.cmp(&b.project))
    });
    Ok(rows)
}

/// Last path component of a project path, for display.
pub fn project_name(project: &str) -> String {
    project
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(project)
        .to_string()
}

/// Totals per (source, model) in the range, by source then cost descending.
pub fn by_model(store: &Store, filter: &Filter, b: &DayBoundary) -> Result<Vec<ModelRow>> {
    let sources = filter_sources(store, filter)?;
    let mut by: BTreeMap<(SourceKind, String), Amount> = BTreeMap::new();
    for e in load_events(store, &sources, b, filter.range.since, filter.range.until)? {
        add_event(by.entry((e.source, e.model.clone())).or_default(), &e);
    }
    let mut rows: Vec<ModelRow> = by
        .into_iter()
        .map(|((source, model), amount)| ModelRow {
            source,
            model,
            amount,
        })
        .collect();
    rows.sort_by(|a, b| {
        a.source
            .cmp(&b.source)
            .then_with(|| b.amount.cost_usd.total_cmp(&a.amount.cost_usd))
            .then_with(|| b.amount.tokens.total().cmp(&a.amount.tokens.total()))
            .then_with(|| a.model.cmp(&b.model))
    });
    Ok(rows)
}

#[cfg(test)]
mod tests;
