//! Aggregation queries (SPEC.md §6) returning the [`crate::query`] structs.
//!
//! Days are *logical* days ([`DayBoundary::logical_day`]). SQL never returns
//! individual events: it sums usage per source per 15-minute UTC bucket
//! ([`Queries::buckets`]), and buckets are folded into logical days here with
//! the caller's timezone and rollover hour. Because every UTC offset and DST
//! shift is a multiple of 15 minutes and the rollover is on the hour, a bucket
//! never straddles two logical days.
//!
//! Every function takes any [`Queries`] implementation — the writer's
//! [`crate::Store`] or a concurrent [`crate::Reader`] — and is deterministic:
//! "now" is passed in as `now_ms`. `Filter::source == None` means Overall =
//! all *enabled* sources.
//!
//! No stored value can make a query panic: timestamps whose logical day
//! cannot be computed are ignored, and sums saturate.

use crate::model::{SourceKind, TokenBreakdown};
use crate::query::{
    Amount, DateRange, DayPoint, Filter, HeatCell, Metric, ProjectRow, SourceAmount, Summary,
    WeekPoint, WeekdayPoint,
};
use crate::store::{Queries, Result};
use crate::time::{DayBoundary, week_start, weekday_index};
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use std::collections::BTreeMap;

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

fn add_tokens(a: &mut TokenBreakdown, b: &TokenBreakdown) {
    a.input = a.input.saturating_add(b.input);
    a.output = a.output.saturating_add(b.output);
    a.reasoning = a.reasoning.saturating_add(b.reasoning);
    a.cache_read = a.cache_read.saturating_add(b.cache_read);
    a.cache_write_5m = a.cache_write_5m.saturating_add(b.cache_write_5m);
    a.cache_write_1h = a.cache_write_1h.saturating_add(b.cache_write_1h);
}

/// Every token, saturating (see [`TokenBreakdown::total`]).
fn total_tokens(t: &TokenBreakdown) -> u64 {
    [
        t.input,
        t.output,
        t.reasoning,
        t.cache_read,
        t.cache_write_5m,
        t.cache_write_1h,
    ]
    .into_iter()
    .fold(0u64, u64::saturating_add)
}

/// Add `b` to `a` (saturating).
pub fn add_amount(a: &mut Amount, b: &Amount) {
    add_tokens(&mut a.tokens, &b.tokens);
    a.cost_usd += b.cost_usd;
    a.unpriced_tokens = a.unpriced_tokens.saturating_add(b.unpriced_tokens);
    a.events = a.events.saturating_add(b.events);
}

/// Add one event to an [`Amount`].
pub fn accumulate(a: &mut Amount, tokens: &TokenBreakdown, cost_usd: Option<f64>) {
    add_tokens(&mut a.tokens, tokens);
    a.events = a.events.saturating_add(1);
    match cost_usd {
        Some(c) => a.cost_usd += c,
        None => a.unpriced_tokens = a.unpriced_tokens.saturating_add(total_tokens(tokens)),
    }
}

/// [`Amount::value`] computed with saturating arithmetic, so no stored
/// value can overflow. Tokens mode excludes cache reads.
pub fn metric_value(a: &Amount, metric: Metric) -> f64 {
    match metric {
        Metric::Cost => a.cost_usd,
        Metric::Tokens => {
            let t = &a.tokens;
            [
                t.input,
                t.output,
                t.reasoning,
                t.cache_write_5m,
                t.cache_write_1h,
            ]
            .into_iter()
            .fold(0u64, u64::saturating_add) as f64
        }
    }
}

/// The single definition of an **active** day, shared by the weekday chart
/// and the gauge baseline: its value in the requested metric is positive.
/// In cost mode a day whose usage is entirely unpriced is therefore *not*
/// active (it would otherwise pull a dollar average towards $0).
pub fn is_active(a: &Amount, metric: Metric) -> bool {
    metric_value(a, metric) > 0.0
}

/// The logical day of `ts_ms`, or `None` if it is outside chrono's range.
/// Non-panicking counterpart of [`DayBoundary::logical_day`].
pub fn logical_day(b: &DayBoundary, ts_ms: i64) -> Option<NaiveDate> {
    let utc = DateTime::<Utc>::from_timestamp_millis(ts_ms)?;
    let local = utc.with_timezone(&b.tz).naive_local();
    local
        .checked_sub_signed(Duration::hours(i64::from(b.rollover_hour)))
        .map(|t| t.date())
}

/// Sources covered by `filter`: the one requested, or every enabled source.
pub fn filter_sources(q: &impl Queries, filter: &Filter) -> Result<Vec<SourceKind>> {
    match filter.source {
        Some(k) => Ok(vec![k]),
        None => q.enabled_sources(),
    }
}

/// Half-open UTC range `[start, end)` of logical days `[since, until]`.
fn utc_range(b: &DayBoundary, since: Option<NaiveDate>, until: Option<NaiveDate>) -> (i64, i64) {
    let start = since.map_or(i64::MIN, |d| b.day_start_ms(d));
    let end = until.map_or(i64::MAX, |d| {
        d.succ_opt().map_or(i64::MAX, |next| b.day_start_ms(next))
    });
    (start, end)
}

/// Usage per (logical day, source), only days with events.
fn day_source_amounts(
    q: &impl Queries,
    sources: &[SourceKind],
    b: &DayBoundary,
    since: Option<NaiveDate>,
    until: Option<NaiveDate>,
) -> Result<BTreeMap<NaiveDate, BTreeMap<SourceKind, Amount>>> {
    let (start, end) = utc_range(b, since, until);
    let mut days: BTreeMap<NaiveDate, BTreeMap<SourceKind, Amount>> = BTreeMap::new();
    // Buckets arrive mostly in time order: remember the UTC range of the last
    // day seen to skip most timezone conversions.
    let mut last: Option<(i64, i64, NaiveDate)> = None;
    for bucket in q.buckets(sources, start, end)? {
        let t = bucket.start_ms;
        let day = match last {
            Some((lo, hi, day)) if (lo..hi).contains(&t) => day,
            _ => {
                let Some(day) = logical_day(b, t) else {
                    continue;
                };
                // Only cache plausible dates: `day_start_ms` is not meant
                // for the far edges of chrono's range.
                if (2000..=2200).contains(&day.year())
                    && let Some(next) = day.succ_opt()
                {
                    last = Some((b.day_start_ms(day), b.day_start_ms(next), day));
                }
                day
            }
        };
        add_amount(
            days.entry(day)
                .or_default()
                .entry(bucket.source)
                .or_default(),
            &bucket.amount,
        );
    }
    Ok(days)
}

/// Per-logical-day totals (only days with events).
pub fn day_amounts(
    q: &impl Queries,
    sources: &[SourceKind],
    b: &DayBoundary,
    since: Option<NaiveDate>,
    until: Option<NaiveDate>,
) -> Result<BTreeMap<NaiveDate, Amount>> {
    Ok(day_source_amounts(q, sources, b, since, until)?
        .into_iter()
        .map(|(day, by_source)| {
            let mut total = Amount::default();
            for a in by_source.values() {
                add_amount(&mut total, a);
            }
            (day, total)
        })
        .collect())
}

/// The first logical day with data among `sources`.
pub fn first_day(
    q: &impl Queries,
    sources: &[SourceKind],
    b: &DayBoundary,
) -> Result<Option<NaiveDate>> {
    Ok(q.ts_bounds(sources)?.and_then(|(lo, _)| logical_day(b, lo)))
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

/// Headline totals. `filter.source` applies; **`filter.range` is ignored**:
/// `today`, `this_week` (Monday of the current ISO week through today) and
/// `this_month` are always relative to `now_ms`, and `all_time` is every
/// stored event (as are `first_event_ms` / `last_event_ms`).
pub fn summary(q: &impl Queries, filter: &Filter, b: &DayBoundary, now_ms: i64) -> Result<Summary> {
    let sources = filter_sources(q, filter)?;
    let today = b.logical_day(now_ms);
    let week = week_start(today);
    let month = today.with_day(1).unwrap_or(today);
    let bounds = q.ts_bounds(&sources)?;
    let mut s = Summary {
        today: Amount::default(),
        this_week: Amount::default(),
        this_month: Amount::default(),
        all_time: q.totals(&sources, i64::MIN, i64::MAX)?,
        first_event_ms: bounds.map(|b| b.0),
        last_event_ms: bounds.map(|b| b.1),
    };
    let days = day_amounts(q, &sources, b, Some(week.min(month)), Some(today))?;
    for (day, a) in &days {
        if *day == today {
            add_amount(&mut s.today, a);
        }
        if *day >= week {
            add_amount(&mut s.this_week, a);
        }
        if *day >= month {
            add_amount(&mut s.this_month, a);
        }
    }
    Ok(s)
}

/// One point per logical day in the range (zero days included), so charts
/// get a dense series. An open `since` starts at the first day with data;
/// an open `until` ends today.
pub fn daily(
    q: &impl Queries,
    filter: &Filter,
    b: &DayBoundary,
    now_ms: i64,
) -> Result<Vec<DayPoint>> {
    let sources = filter_sources(q, filter)?;
    let days = day_amounts(q, &sources, b, filter.range.since, filter.range.until)?;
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
/// a per-source split (sources with any events, in [`SourceKind`] order).
pub fn weekly(
    q: &impl Queries,
    filter: &Filter,
    b: &DayBoundary,
    now_ms: i64,
) -> Result<Vec<WeekPoint>> {
    let sources = filter_sources(q, filter)?;
    let days = day_source_amounts(q, &sources, b, filter.range.since, filter.range.until)?;
    let today = b.logical_day(now_ms);
    let Some((start, end)) = concrete_range(&filter.range, days.keys().next().copied(), today)
    else {
        return Ok(Vec::new());
    };
    let mut weeks: BTreeMap<NaiveDate, (Amount, BTreeMap<SourceKind, Amount>)> = BTreeMap::new();
    let mut w = week_start(start);
    while w <= end {
        weeks.insert(w, Default::default());
        w += Duration::days(7);
    }
    for (day, by_source) in &days {
        let Some(entry) = weeks.get_mut(&week_start(*day)) else {
            continue;
        };
        for (source, a) in by_source {
            add_amount(&mut entry.0, a);
            add_amount(entry.1.entry(*source).or_default(), a);
        }
    }
    Ok(weeks
        .into_iter()
        .map(|(week_start, (amount, by_source))| WeekPoint {
            week_start,
            amount,
            by_source: by_source
                .into_iter()
                .filter(|(_, a)| a.events > 0)
                .map(|(source, amount)| SourceAmount { source, amount })
                .collect(),
        })
        .collect())
}

/// Average per **active** day for each weekday (Monday first).
///
/// A day is active if its value in `metric` is positive ([`is_active`]) — the
/// same rule the gauge baseline uses, so the weekday chart and the ring agree.
/// Both averages (`avg_cost_usd`, `avg_metric_tokens`) and `active_days` are
/// over the days active in `metric`; ask again with the other metric when the
/// unit toggle changes. The current logical day is excluded: it is still in
/// progress (the gauge baseline excludes it too).
pub fn weekday_avg(
    q: &impl Queries,
    filter: &Filter,
    b: &DayBoundary,
    now_ms: i64,
    metric: Metric,
) -> Result<Vec<WeekdayPoint>> {
    let sources = filter_sources(q, filter)?;
    let today = b.logical_day(now_ms);
    let days = day_amounts(q, &sources, b, filter.range.since, filter.range.until)?;
    let mut sums = [(0.0f64, 0.0f64, 0u32); 7];
    for (day, a) in days
        .iter()
        .filter(|(d, a)| **d != today && is_active(a, metric))
    {
        let s = &mut sums[usize::from(weekday_index(*day))];
        s.0 += a.cost_usd;
        s.1 += metric_value(a, Metric::Tokens);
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
    q: &impl Queries,
    filter: &Filter,
    b: &DayBoundary,
    now_ms: i64,
    metric: Metric,
) -> Result<Vec<HeatCell>> {
    let sources = filter_sources(q, filter)?;
    let end = filter.range.until.unwrap_or_else(|| b.logical_day(now_ms));
    let start = filter
        .range
        .since
        .unwrap_or(end - Duration::days(HEATMAP_DAYS - 1));
    if start > end {
        return Ok(Vec::new());
    }
    let days = day_amounts(q, &sources, b, Some(start), Some(end))?;
    let max = days
        .values()
        .map(|a| metric_value(a, metric))
        .fold(0.0f64, f64::max);
    Ok(days_between(start, end)
        .map(|day| {
            let amount = days.get(&day).copied().unwrap_or_default();
            HeatCell {
                day,
                level: heat_level(metric_value(&amount, metric), max),
                amount,
            }
        })
        .collect())
}

/// Usage per project (git root, or cwd outside a repo), busiest first by
/// `metric`.
pub fn projects(
    q: &impl Queries,
    filter: &Filter,
    b: &DayBoundary,
    metric: Metric,
) -> Result<Vec<ProjectRow>> {
    let sources = filter_sources(q, filter)?;
    let (start, end) = utc_range(b, filter.range.since, filter.range.until);
    let mut rows: Vec<ProjectRow> = q
        .project_totals(&sources, start, end)?
        .into_iter()
        .map(|t| {
            let project = t.project.unwrap_or_else(|| UNKNOWN_PROJECT.into());
            ProjectRow {
                name: project_name(&project),
                project,
                amount: t.amount,
                sessions: t.sessions,
                last_active_ms: t.last_ms,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        metric_value(&b.amount, metric)
            .total_cmp(&metric_value(&a.amount, metric))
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
pub fn by_model(q: &impl Queries, filter: &Filter, b: &DayBoundary) -> Result<Vec<ModelRow>> {
    let sources = filter_sources(q, filter)?;
    let (start, end) = utc_range(b, filter.range.since, filter.range.until);
    let mut rows: Vec<ModelRow> = q
        .model_totals(&sources, start, end)?
        .into_iter()
        .map(|t| ModelRow {
            source: t.source,
            model: t.model,
            amount: t.amount,
        })
        .collect();
    rows.sort_by(|a, b| {
        a.source
            .cmp(&b.source)
            .then_with(|| b.amount.cost_usd.total_cmp(&a.amount.cost_usd))
            .then_with(|| total_tokens(&b.amount.tokens).cmp(&total_tokens(&a.amount.tokens)))
            .then_with(|| a.model.cmp(&b.model))
    });
    Ok(rows)
}

#[cfg(test)]
mod tests;
