use super::*;
use crate::model::UsageEvent;
use crate::store::{EventRecord, Store};
use chrono::TimeZone;
use chrono_tz::America::Los_Angeles;

pub(crate) fn la(y: i32, m: u32, d: u32, h: u32, mi: u32) -> i64 {
    Los_Angeles
        .with_ymd_and_hms(y, m, d, h, mi, 0)
        .earliest()
        .unwrap()
        .timestamp_millis()
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn boundary() -> DayBoundary {
    DayBoundary::new(Los_Angeles, 4)
}

struct Ev<'a> {
    source: SourceKind,
    ts: i64,
    cost: Option<f64>,
    input: u64,
    project: Option<&'a str>,
    session: Option<&'a str>,
    model: &'a str,
}

fn ev(ts: i64, cost: f64) -> Ev<'static> {
    Ev {
        source: SourceKind::Claude,
        ts,
        cost: Some(cost),
        input: 10,
        project: None,
        session: None,
        model: "m",
    }
}

fn put(store: &Store, evs: &[Ev<'_>]) {
    for (i, e) in evs.iter().enumerate() {
        let key = format!("k{}-{}", store.event_count(None).unwrap(), i);
        store
            .upsert_events(&[EventRecord {
                event: UsageEvent {
                    source: e.source,
                    dedup_key: key.clone(),
                    ts_ms: e.ts,
                    model: e.model.into(),
                    session_id: e.session.map(Into::into),
                    cwd: e.project.map(Into::into),
                    tokens: TokenBreakdown {
                        input: e.input,
                        cache_read: 1000,
                        ..Default::default()
                    },
                },
                project: e.project.map(Into::into),
                parser_version: 1,
            }])
            .unwrap();
        store
            .exec(
                "UPDATE usage_event SET cost_usd = ?1, price_version = 1 WHERE dedup_key = ?2",
                rusqlite::params![e.cost, key],
            )
            .unwrap();
    }
}

fn overall() -> Filter {
    Filter::default()
}

fn range(since: Option<NaiveDate>, until: Option<NaiveDate>) -> Filter {
    Filter {
        range: DateRange { since, until },
        source: None,
    }
}

/// Wednesday 2026-12-09, noon in Los Angeles.
fn now() -> i64 {
    la(2026, 12, 9, 12, 0)
}

#[test]
fn summary_buckets_today_week_month_all() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(la(2026, 12, 9, 10, 0), 1.0),
            ev(la(2026, 12, 7, 9, 0), 2.0),
            ev(la(2026, 12, 1, 9, 0), 4.0),
            ev(la(2026, 11, 30, 9, 0), 8.0),
            // 03:00 on the 9th is still logical Dec 8 (rollover 04:00).
            ev(la(2026, 12, 9, 3, 0), 16.0),
        ],
    );
    let sum = summary(&s, &overall(), &boundary(), now()).unwrap();
    assert_eq!(sum.today.cost_usd, 1.0);
    assert_eq!(sum.this_week.cost_usd, 19.0);
    assert_eq!(sum.this_month.cost_usd, 23.0);
    assert_eq!(sum.all_time.cost_usd, 31.0);
    assert_eq!(sum.all_time.events, 5);
    assert_eq!(sum.all_time.tokens.input, 50);
    assert_eq!(sum.first_event_ms, Some(la(2026, 11, 30, 9, 0)));
    assert_eq!(sum.last_event_ms, Some(la(2026, 12, 9, 10, 0)));
}

#[test]
fn overall_means_enabled_sources_and_unpriced_is_tracked() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(la(2026, 12, 9, 10, 0), 1.0),
            Ev {
                source: SourceKind::Codex,
                cost: None,
                input: 5,
                ..ev(la(2026, 12, 9, 11, 0), 0.0)
            },
        ],
    );
    let b = boundary();
    let sum = summary(&s, &overall(), &b, now()).unwrap();
    assert_eq!(sum.today.events, 2);
    assert_eq!(sum.today.unpriced_tokens, 1005);

    s.set_source_enabled(SourceKind::Codex, false).unwrap();
    let sum = summary(&s, &overall(), &b, now()).unwrap();
    assert_eq!((sum.today.events, sum.today.unpriced_tokens), (1, 0));
    // An explicit source is reported even when disabled.
    let codex = Filter {
        source: Some(SourceKind::Codex),
        ..Filter::default()
    };
    assert_eq!(summary(&s, &codex, &b, now()).unwrap().today.events, 1);

    // No enabled sources at all.
    s.set_source_enabled(SourceKind::Claude, false).unwrap();
    assert_eq!(
        summary(&s, &overall(), &b, now()).unwrap().all_time.events,
        0
    );
}

#[test]
fn daily_is_dense_and_respects_range() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(la(2026, 12, 5, 10, 0), 1.0),
            ev(la(2026, 12, 7, 10, 0), 2.0),
            ev(la(2026, 12, 7, 23, 0), 3.0),
        ],
    );
    let b = boundary();
    let d = daily(&s, &overall(), &b, now()).unwrap();
    assert_eq!(d.first().unwrap().day, date(2026, 12, 5));
    assert_eq!(d.last().unwrap().day, date(2026, 12, 9));
    assert_eq!(
        d.iter().map(|p| p.amount.cost_usd).collect::<Vec<_>>(),
        vec![1.0, 0.0, 5.0, 0.0, 0.0]
    );
    let d = daily(
        &s,
        &range(Some(date(2026, 12, 6)), Some(date(2026, 12, 7))),
        &b,
        now(),
    )
    .unwrap();
    assert_eq!(d.len(), 2);
    assert_eq!(d[1].amount.events, 2);
    // Empty store, open range: nothing to show.
    let empty = Store::open_in_memory().unwrap();
    assert!(daily(&empty, &overall(), &b, now()).unwrap().is_empty());
}

#[test]
fn rollover_hour_changes_bucketing() {
    let s = Store::open_in_memory().unwrap();
    put(&s, &[ev(la(2026, 12, 9, 2, 0), 1.0)]);
    let f = range(Some(date(2026, 12, 8)), Some(date(2026, 12, 9)));
    let at4 = daily(&s, &f, &DayBoundary::new(Los_Angeles, 4), now()).unwrap();
    assert_eq!((at4[0].amount.events, at4[1].amount.events), (1, 0));
    let at0 = daily(&s, &f, &DayBoundary::new(Los_Angeles, 0), now()).unwrap();
    assert_eq!((at0[0].amount.events, at0[1].amount.events), (0, 1));
}

#[test]
fn dst_days_bucket_correctly() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            // Spring forward 2026-03-08 02:00 → 03:00. Logical Mar 7 is 23h long.
            ev(la(2026, 3, 7, 4, 0), 1.0),
            ev(la(2026, 3, 8, 3, 30), 2.0),
            ev(la(2026, 3, 8, 4, 0), 4.0),
            // Fall back 2026-11-01 02:00 → 01:00. Logical Oct 31 is 25h long.
            ev(la(2026, 10, 31, 4, 0), 8.0),
            ev(la(2026, 11, 1, 1, 30), 16.0), // first (PDT) 01:30
            ev(la(2026, 11, 1, 1, 30) + 3_600_000, 32.0), // second (PST) 01:30
            ev(la(2026, 11, 1, 3, 59), 64.0),
            ev(la(2026, 11, 1, 4, 0), 128.0),
        ],
    );
    let b = boundary();
    let one = |d: NaiveDate| {
        let pts = daily(&s, &range(Some(d), Some(d)), &b, now()).unwrap();
        assert_eq!(pts.len(), 1);
        pts[0].amount.cost_usd
    };
    assert_eq!(one(date(2026, 3, 7)), 3.0);
    assert_eq!(one(date(2026, 3, 8)), 4.0);
    assert_eq!(one(date(2026, 10, 31)), 8.0 + 16.0 + 32.0 + 64.0);
    assert_eq!(one(date(2026, 11, 1)), 128.0);
}

#[test]
fn weekly_is_dense_with_source_split() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(la(2026, 11, 24, 10, 0), 1.0), // Tue, week of Nov 23
            Ev {
                source: SourceKind::Codex,
                ..ev(la(2026, 11, 29, 10, 0), 2.0) // Sun, same week
            },
            // Mon Dec 7 03:00 is logical Sun Dec 6 → week of Nov 30.
            ev(la(2026, 12, 7, 3, 0), 4.0),
            ev(la(2026, 12, 9, 10, 0), 8.0),
            Ev {
                source: SourceKind::Antigravity,
                ..ev(la(2026, 12, 9, 10, 0), 100.0)
            },
        ],
    );
    s.set_source_enabled(SourceKind::Antigravity, false)
        .unwrap();
    let w = weekly(&s, &overall(), &boundary(), now()).unwrap();
    assert_eq!(
        w.iter().map(|p| p.week_start).collect::<Vec<_>>(),
        vec![date(2026, 11, 23), date(2026, 11, 30), date(2026, 12, 7)]
    );
    assert_eq!(
        w.iter().map(|p| p.amount.cost_usd).collect::<Vec<_>>(),
        vec![3.0, 4.0, 8.0]
    );
    assert_eq!(
        w[0].by_source
            .iter()
            .map(|s| (s.source, s.amount.cost_usd))
            .collect::<Vec<_>>(),
        vec![(SourceKind::Claude, 1.0), (SourceKind::Codex, 2.0)]
    );
    assert_eq!(w[2].by_source.len(), 1);
}

#[test]
fn weekday_avg_counts_active_days_only_and_skips_today() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            // Two active Wednesdays (Nov 25, Dec 2); Nov 18 has no usage.
            ev(la(2026, 11, 25, 10, 0), 2.0),
            ev(la(2026, 12, 2, 10, 0), 4.0),
            ev(la(2026, 12, 2, 11, 0), 2.0),
            // Today (Wed Dec 9) is in progress: excluded.
            ev(la(2026, 12, 9, 10, 0), 100.0),
            // Monday.
            ev(la(2026, 12, 7, 10, 0), 1.0),
        ],
    );
    let w = weekday_avg(&s, &overall(), &boundary(), now(), Metric::Cost).unwrap();
    assert_eq!(w.len(), 7);
    assert_eq!(w[0].weekday, 0);
    assert_eq!((w[0].avg_cost_usd, w[0].active_days), (1.0, 1));
    assert_eq!((w[2].avg_cost_usd, w[2].active_days), (4.0, 2));
    // metric_tokens excludes cache reads: 10 or 20 input per day.
    assert_eq!(w[2].avg_metric_tokens, 15.0);
    assert_eq!((w[4].avg_cost_usd, w[4].active_days), (0.0, 0));
}

#[test]
fn heatmap_levels_and_default_window() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(la(2026, 12, 9, 10, 0), 100.0),
            ev(la(2026, 12, 8, 10, 0), 75.0),
            ev(la(2026, 12, 7, 10, 0), 50.0),
            ev(la(2026, 12, 6, 10, 0), 25.0),
            ev(la(2026, 12, 5, 10, 0), 24.0),
            ev(la(2025, 12, 9, 10, 0), 1.0), // just outside the 365-day window
        ],
    );
    let b = boundary();
    let h = heatmap(&s, &overall(), &b, now(), Metric::Cost).unwrap();
    assert_eq!(h.len(), 365);
    assert_eq!(h[0].day, date(2025, 12, 10));
    assert_eq!(h.last().unwrap().day, date(2026, 12, 9));
    let levels: Vec<u8> = h[h.len() - 5..].iter().map(|c| c.level).collect();
    assert_eq!(levels, vec![1, 2, 3, 4, 4]);
    assert_eq!(h[0].level, 0);

    // Tokens metric: every day has 10 metric tokens → all level 4.
    let h = heatmap(&s, &overall(), &b, now(), Metric::Tokens).unwrap();
    assert!(h[h.len() - 5..].iter().all(|c| c.level == 4));

    // Year view.
    let y = heatmap(
        &s,
        &range(Some(date(2025, 1, 1)), Some(date(2025, 12, 31))),
        &b,
        now(),
        Metric::Cost,
    )
    .unwrap();
    assert_eq!(y.len(), 365);
    assert_eq!(y.iter().filter(|c| c.level > 0).count(), 1);
}

#[test]
fn heat_level_thresholds() {
    assert_eq!(heat_level(0.0, 10.0), 0);
    assert_eq!(heat_level(0.1, 10.0), 1);
    assert_eq!(heat_level(2.5, 10.0), 2);
    assert_eq!(heat_level(5.0, 10.0), 3);
    assert_eq!(heat_level(7.5, 10.0), 4);
    assert_eq!(heat_level(1.0, 0.0), 0);
}

#[test]
fn projects_group_and_sort() {
    let s = Store::open_in_memory().unwrap();
    let base = ev(la(2026, 12, 9, 10, 0), 1.0);
    put(
        &s,
        &[
            Ev {
                project: Some("/w/alpha"),
                session: Some("s1"),
                ..ev(la(2026, 12, 1, 10, 0), 1.0)
            },
            Ev {
                project: Some("/w/alpha"),
                session: Some("s1"),
                ..ev(la(2026, 12, 2, 10, 0), 1.0)
            },
            Ev {
                project: Some("/w/alpha"),
                session: Some("s2"),
                ..ev(la(2026, 12, 3, 10, 0), 1.0)
            },
            Ev {
                project: Some("/w/beta/"),
                session: Some("s3"),
                input: 1000,
                ..ev(la(2026, 12, 4, 10, 0), 2.0)
            },
            Ev { ..base },
        ],
    );
    let b = boundary();
    let p = projects(&s, &overall(), &b, Metric::Cost).unwrap();
    assert_eq!(
        p.iter()
            .map(|r| (r.name.as_str(), r.amount.cost_usd, r.sessions))
            .collect::<Vec<_>>(),
        vec![
            ("alpha", 3.0, 2),
            ("beta", 2.0, 1),
            (UNKNOWN_PROJECT, 1.0, 0)
        ]
    );
    assert_eq!(p[0].project, "/w/alpha");
    assert_eq!(p[0].last_active_ms, la(2026, 12, 3, 10, 0));
    let p = projects(&s, &overall(), &b, Metric::Tokens).unwrap();
    assert_eq!(p[0].name, "beta");
    let p = projects(&s, &range(Some(date(2026, 12, 3)), None), &b, Metric::Cost).unwrap();
    assert_eq!(p[0].amount.events, 1);
}

#[test]
fn by_model_rows() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            Ev {
                model: "a",
                ..ev(la(2026, 12, 1, 10, 0), 1.0)
            },
            Ev {
                model: "b",
                ..ev(la(2026, 12, 1, 10, 0), 5.0)
            },
            Ev {
                model: "b",
                ..ev(la(2026, 12, 2, 10, 0), 5.0)
            },
            Ev {
                model: "x",
                source: SourceKind::Codex,
                ..ev(la(2026, 12, 1, 10, 0), 0.5)
            },
        ],
    );
    let rows = by_model(&s, &overall(), &boundary()).unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| (r.source, r.model.as_str(), r.amount.cost_usd))
            .collect::<Vec<_>>(),
        vec![
            (SourceKind::Claude, "b", 10.0),
            (SourceKind::Claude, "a", 1.0),
            (SourceKind::Codex, "x", 0.5)
        ]
    );
}

#[test]
fn summary_ignores_the_range_filter() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(la(2026, 12, 9, 10, 0), 1.0),
            ev(la(2026, 12, 7, 9, 0), 2.0),
            ev(la(2025, 6, 1, 9, 0), 4.0),
        ],
    );
    let b = boundary();
    let full = summary(&s, &overall(), &b, now()).unwrap();
    // A range that excludes everything (or only part) changes nothing:
    // today/week/month are calendar periods, all_time is all time.
    for f in [
        range(Some(date(2026, 1, 1)), Some(date(2026, 1, 2))),
        range(Some(date(2026, 12, 8)), None),
    ] {
        assert_eq!(summary(&s, &f, &b, now()).unwrap(), full);
    }
    assert_eq!(full.all_time.cost_usd, 7.0);
    assert_eq!(full.this_week.cost_usd, 3.0);
    assert_eq!(full.first_event_ms, Some(la(2025, 6, 1, 9, 0)));
}

#[test]
fn summary_week_spanning_a_month_start() {
    let s = Store::open_in_memory().unwrap();
    // Tue 2026-12-01 is in the same ISO week as Mon 2026-11-30.
    put(
        &s,
        &[
            ev(la(2026, 11, 30, 10, 0), 1.0),
            ev(la(2026, 12, 1, 10, 0), 2.0),
            ev(la(2026, 11, 29, 10, 0), 4.0),
        ],
    );
    let sum = summary(&s, &overall(), &boundary(), la(2026, 12, 2, 12, 0)).unwrap();
    assert_eq!(sum.today.cost_usd, 0.0);
    assert_eq!(sum.this_week.cost_usd, 3.0);
    assert_eq!(sum.this_month.cost_usd, 2.0);
    assert_eq!(sum.all_time.cost_usd, 7.0);
}

#[test]
fn weekday_avg_active_days_follow_the_metric() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            // Mon Nov 30: priced. Mon Dec 7: entirely unpriced.
            ev(la(2026, 11, 30, 10, 0), 4.0),
            Ev {
                cost: None,
                ..ev(la(2026, 12, 7, 10, 0), 0.0)
            },
        ],
    );
    let b = boundary();
    let cost = weekday_avg(&s, &overall(), &b, now(), Metric::Cost).unwrap();
    // In $ the unpriced Monday is not active (it would halve the average).
    assert_eq!((cost[0].active_days, cost[0].avg_cost_usd), (1, 4.0));
    assert_eq!(cost[0].avg_metric_tokens, 10.0);
    let tokens = weekday_avg(&s, &overall(), &b, now(), Metric::Tokens).unwrap();
    assert_eq!((tokens[0].active_days, tokens[0].avg_cost_usd), (2, 2.0));
    assert_eq!(tokens[0].avg_metric_tokens, 10.0);
    // Same rule as the gauge.
    let a = Amount {
        events: 3,
        unpriced_tokens: 30,
        tokens: TokenBreakdown {
            input: 30,
            ..Default::default()
        },
        ..Amount::default()
    };
    assert!(!is_active(&a, Metric::Cost));
    assert!(is_active(&a, Metric::Tokens));
}

#[test]
fn reader_and_store_agree() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(la(2026, 12, 9, 10, 0), 1.0),
            Ev {
                source: SourceKind::Codex,
                project: Some("/w/a"),
                session: Some("s"),
                ..ev(la(2026, 12, 1, 23, 50), 2.0)
            },
            // DST fall-back hour (logical Oct 31), and 03:59 on Nov 2 (logical Nov 1).
            ev(la(2026, 11, 1, 1, 30) + 3_600_000, 4.0),
            ev(la(2026, 11, 2, 3, 59), 8.0),
        ],
    );
    let r = s.reader().unwrap();
    let b = boundary();
    let f = overall();
    assert_eq!(
        summary(&s, &f, &b, now()).unwrap(),
        summary(&r, &f, &b, now()).unwrap()
    );
    assert_eq!(
        daily(&s, &f, &b, now()).unwrap(),
        daily(&r, &f, &b, now()).unwrap()
    );
    assert_eq!(
        weekly(&s, &f, &b, now()).unwrap(),
        weekly(&r, &f, &b, now()).unwrap()
    );
    assert_eq!(
        projects(&s, &f, &b, Metric::Cost).unwrap(),
        projects(&r, &f, &b, Metric::Cost).unwrap()
    );
    let d = daily(
        &r,
        &range(Some(date(2026, 11, 1)), Some(date(2026, 11, 1))),
        &b,
        now(),
    )
    .unwrap();
    assert_eq!(d[0].amount.cost_usd, 8.0);
}

#[test]
fn half_hour_timezones_bucket_correctly() {
    // India (+05:30) and Nepal (+05:45): day edges fall on 15-minute marks.
    for tz in [chrono_tz::Asia::Kolkata, chrono_tz::Asia::Kathmandu] {
        let s = Store::open_in_memory().unwrap();
        let b = DayBoundary::new(tz, 4);
        let start = b.day_start_ms(date(2026, 12, 8));
        put(
            &s,
            &[ev(start - 1, 1.0), ev(start, 2.0), ev(start + 899_999, 4.0)],
        );
        let d = daily(
            &s,
            &range(Some(date(2026, 12, 7)), Some(date(2026, 12, 8))),
            &b,
            start,
        )
        .unwrap();
        assert_eq!(
            d.iter().map(|p| p.amount.cost_usd).collect::<Vec<_>>(),
            vec![1.0, 6.0],
            "{tz}"
        );
    }
}
