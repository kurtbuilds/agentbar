use super::*;
use crate::model::SourceKind;
use crate::model::{TokenBreakdown, UsageEvent};
use crate::store::{EventRecord, Store};
use crate::time::DayBoundary;
use chrono::{Datelike, TimeZone, Weekday};
use chrono_tz::America::Los_Angeles;

fn la(d: NaiveDate, h: u32, mi: u32) -> i64 {
    Los_Angeles
        .with_ymd_and_hms(d.year(), d.month(), d.day(), h, mi, 0)
        .earliest()
        .unwrap()
        .timestamp_millis()
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn b() -> DayBoundary {
    DayBoundary::new(Los_Angeles, 4)
}

/// Record usage at `ts` costing `cost` (None = unpriced), with `tokens`
/// input tokens plus 1000 cache reads.
fn use_at(s: &Store, source: SourceKind, ts: i64, cost: Option<f64>, tokens: u64) {
    let key = format!("k{}", s.event_count(None).unwrap());
    s.upsert_events(&[EventRecord {
        event: UsageEvent {
            source,
            dedup_key: key.clone(),
            ts_ms: ts,
            model: "m".into(),
            session_id: None,
            cwd: None,
            tokens: TokenBreakdown {
                input: tokens,
                cache_read: 1000,
                ..Default::default()
            },
        },
        project: None,
        parser_version: 1,
    }])
    .unwrap();
    s.exec(
        "UPDATE usage_event SET cost_usd = ?1, price_version = 1 WHERE dedup_key = ?2",
        rusqlite::params![cost, key],
    )
    .unwrap();
}

/// Usage of `cost` dollars at noon on `day`.
fn spend(s: &Store, day: NaiveDate, cost: f64) {
    use_at(s, SourceKind::Claude, la(day, 12, 0), Some(cost), 100);
}

fn g(s: &Store, now: i64) -> Gauge {
    gauge(s, &Filter::default(), &b(), now, Metric::Cost).unwrap()
}

const WED: (i32, u32, u32) = (2026, 12, 9);

fn today() -> NaiveDate {
    date(WED.0, WED.1, WED.2)
}

fn ago(n: i64) -> NaiveDate {
    today() - Duration::days(n)
}

#[test]
fn empty_history_uses_time_of_day() {
    let s = Store::open_in_memory().unwrap();
    // Noon with a 04:00 rollover: 8 of 24 hours elapsed.
    let r = g(&s, la(today(), 12, 0));
    assert_eq!(r.mode, GaugeMode::TimeOfDay);
    assert!((r.fill - 8.0 / 24.0).abs() < 1e-9);
    assert_eq!((r.today, r.baseline), (0.0, None));
    assert!(r.baseline_days.is_empty());
    assert_eq!(r.day, today());
    // Full ring right before the next rollover.
    let r = g(&s, la(today() + Duration::days(1), 3, 59));
    assert!(r.fill > 0.99 && r.fill <= 1.0);
}

#[test]
fn first_day_with_usage_is_still_time_of_day() {
    let s = Store::open_in_memory().unwrap();
    spend(&s, today(), 5.0);
    let r = g(&s, la(today(), 16, 0));
    assert_eq!(r.mode, GaugeMode::TimeOfDay);
    assert_eq!(r.today, 5.0);
    assert!(
        (r.fill - 0.5).abs() < 1e-9,
        "today's usage never forms its own baseline"
    );
}

#[test]
fn trailing_seven_averages_active_days_only() {
    let s = Store::open_in_memory().unwrap();
    spend(&s, ago(1), 4.0);
    spend(&s, ago(3), 8.0);
    spend(&s, ago(8), 1000.0); // outside the 7-day window
    spend(&s, today(), 3.0);
    let r = g(&s, la(today(), 12, 0));
    assert_eq!(r.mode, GaugeMode::Trailing7d);
    assert_eq!(r.baseline, Some(6.0));
    assert_eq!(r.baseline_days, vec![ago(3), ago(1)]);
    assert_eq!(r.fill, 0.5);
}

#[test]
fn stale_history_falls_back_to_time_of_day() {
    let s = Store::open_in_memory().unwrap();
    spend(&s, ago(10), 4.0);
    let r = g(&s, la(today(), 12, 0));
    assert_eq!(r.mode, GaugeMode::TimeOfDay);
}

#[test]
fn weekday_mode_needs_28_days_of_history() {
    let s = Store::open_in_memory().unwrap();
    // Three active previous Wednesdays, but history starts 21 days ago.
    for w in 1..=3 {
        spend(&s, ago(7 * w), 10.0 * w as f64);
    }
    spend(&s, ago(2), 1.0);
    let r = g(&s, la(today(), 12, 0));
    assert_eq!(r.mode, GaugeMode::Trailing7d);
    assert_eq!(r.baseline, Some(5.5));

    // Usage exactly 28 days ago makes the history span qualify.
    spend(&s, ago(28), 40.0);
    let r = g(&s, la(today(), 12, 0));
    assert_eq!(r.mode, GaugeMode::Weekday4w);
    assert_eq!(r.baseline, Some(25.0));
    assert_eq!(r.baseline_days, vec![ago(28), ago(21), ago(14), ago(7)]);
}

#[test]
fn weekday_mode_needs_two_active_same_weekdays() {
    let s = Store::open_in_memory().unwrap();
    spend(&s, ago(40), 1.0); // long history
    spend(&s, ago(7), 10.0); // only one active Wednesday
    spend(&s, ago(1), 2.0);
    let r = g(&s, la(today(), 12, 0));
    assert_eq!(r.mode, GaugeMode::Trailing7d);
    assert_eq!(r.baseline, Some(6.0));

    spend(&s, ago(21), 20.0);
    let r = g(&s, la(today(), 12, 0));
    assert_eq!(r.mode, GaugeMode::Weekday4w);
    // Zero Wednesdays (14, 28 days ago) are excluded from the mean.
    assert_eq!(r.baseline, Some(15.0));
    assert_eq!(r.baseline_days, vec![ago(21), ago(7)]);
}

#[test]
fn fill_laps_past_one() {
    let s = Store::open_in_memory().unwrap();
    spend(&s, ago(1), 2.0);
    spend(&s, today(), 5.0);
    let r = g(&s, la(today(), 23, 0));
    assert_eq!(r.fill, 2.5);
}

#[test]
fn tokens_metric_includes_cache_reads_and_unpriced_days_are_zero_in_cost() {
    let s = Store::open_in_memory().unwrap();
    use_at(&s, SourceKind::Claude, la(ago(1), 12, 0), None, 200);
    use_at(&s, SourceKind::Claude, la(today(), 12, 0), Some(1.0), 100);
    let now = la(today(), 13, 0);
    let t = gauge(&s, &Filter::default(), &b(), now, Metric::Tokens).unwrap();
    assert_eq!(t.mode, GaugeMode::Trailing7d);
    assert_eq!(
        (t.metric, t.today, t.baseline),
        (Metric::Tokens, 1100.0, Some(1200.0))
    );
    assert_eq!(t.fill, 1100.0 / 1200.0);
    // Yesterday was entirely unpriced: a zero day in cost mode.
    let c = g(&s, now);
    assert_eq!(c.mode, GaugeMode::TimeOfDay);
    assert_eq!(c.today, 1.0);
}

#[test]
fn rollover_hour_assigns_late_night_to_previous_day() {
    let s = Store::open_in_memory().unwrap();
    // 02:00 "today" belongs to yesterday's logical day.
    use_at(&s, SourceKind::Claude, la(today(), 2, 0), Some(6.0), 1);
    let r = g(&s, la(today(), 12, 0));
    assert_eq!(r.mode, GaugeMode::Trailing7d);
    assert_eq!((r.today, r.baseline), (0.0, Some(6.0)));
    assert_eq!(r.baseline_days, vec![ago(1)]);
    // Before 04:00 that same usage *is* today.
    let r = g(&s, la(today(), 3, 0));
    assert_eq!(r.day, ago(1));
    assert_eq!((r.mode, r.today), (GaugeMode::TimeOfDay, 6.0));
}

#[test]
fn disabled_sources_are_excluded_from_overall() {
    let s = Store::open_in_memory().unwrap();
    use_at(&s, SourceKind::Codex, la(ago(1), 12, 0), Some(9.0), 1);
    spend(&s, ago(1), 3.0);
    assert_eq!(g(&s, la(today(), 12, 0)).baseline, Some(12.0));
    s.set_source_enabled(SourceKind::Codex, false).unwrap();
    assert_eq!(g(&s, la(today(), 12, 0)).baseline, Some(3.0));
    let codex = Filter {
        source: Some(SourceKind::Codex),
        ..Filter::default()
    };
    let r = gauge(&s, &codex, &b(), la(today(), 12, 0), Metric::Cost).unwrap();
    assert_eq!(r.baseline, Some(9.0));
}

/// Simulate a weekday-only user starting Monday 2026-11-02 ($10 per weekday,
/// except a skipped Monday on Nov 16) and check the mode chosen at noon on
/// every day through Dec 9.
#[test]
fn calendar_simulation_mode_transitions() {
    let s = Store::open_in_memory().unwrap();
    let start = date(2026, 11, 2);
    let skipped = date(2026, 11, 16);
    let end = date(2026, 12, 9);
    let workday = |d: NaiveDate| !matches!(d.weekday(), Weekday::Sat | Weekday::Sun);
    for d in start.iter_days().take_while(|d| *d <= end) {
        if workday(d) && d != skipped {
            spend(&s, d, 10.0);
        }
    }
    for d in start.iter_days().take_while(|d| *d <= end) {
        let r = g(&s, la(d, 12, 0));
        let days_in = (d - start).num_days();
        let expected = if days_in == 0 {
            GaugeMode::TimeOfDay
        } else if days_in >= 28 && workday(d) {
            GaugeMode::Weekday4w
        } else {
            GaugeMode::Trailing7d
        };
        assert_eq!(r.mode, expected, "on {d}");
        if r.mode != GaugeMode::TimeOfDay {
            assert_eq!(
                r.baseline,
                Some(10.0),
                "on {d}: zero days never dilute the mean"
            );
            assert!(
                !r.baseline_days.contains(&d),
                "today is never in its baseline"
            );
            assert!(!r.baseline_days.contains(&skipped));
        }
    }
    // Monday Nov 30: Mondays Nov 2, 9, 23 active (16th skipped).
    let r = g(&s, la(date(2026, 11, 30), 12, 0));
    assert_eq!(
        r.baseline_days,
        vec![date(2026, 11, 2), date(2026, 11, 9), date(2026, 11, 23)]
    );
    assert_eq!(r.fill, 1.0);
}

#[test]
fn select_baseline_is_pure() {
    let t = today();
    let mut v = BTreeMap::new();
    assert_eq!(select_baseline(t, None, &v).mode, GaugeMode::TimeOfDay);
    v.insert(t - Duration::days(7), 3.0);
    v.insert(t - Duration::days(14), 0.0);
    v.insert(t - Duration::days(21), 5.0);
    let bl = select_baseline(t, Some(t - Duration::days(30)), &v);
    assert_eq!((bl.mode, bl.value), (GaugeMode::Weekday4w, Some(4.0)));
    let bl = select_baseline(t, Some(t - Duration::days(27)), &v);
    assert_eq!((bl.mode, bl.value), (GaugeMode::Trailing7d, Some(3.0)));
}
