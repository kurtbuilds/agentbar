//! Query timing at 250k synthetic events (a heavy year of usage).
//!
//! `cargo test --release -p agentbar-core --test bench_queries -- --ignored --nocapture`

use agentbar_core::store::EventRecord;
use agentbar_core::{
    DayBoundary, Filter, Metric, Pricing, Reader, SourceKind, Store, TokenBreakdown, UsageEvent,
    aggregate, gauge,
};
use std::time::{Duration, Instant};

const EVENTS: i64 = 250_000;
const NOW_MS: i64 = 1_796_000_000_000;

fn time<T>(label: &str, f: impl Fn() -> T) -> Duration {
    f(); // warm the page cache and statement cache
    let runs = 5;
    let t = Instant::now();
    for _ in 0..runs {
        std::hint::black_box(f());
    }
    let per = t.elapsed() / runs;
    eprintln!("{label:<10} {per:?}");
    per
}

#[test]
#[ignore = "timing; run in release with --ignored --nocapture"]
fn bench_250k_events() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db.sqlite")).unwrap();
    let records: Vec<EventRecord> = (0..EVENTS)
        .map(|i| EventRecord {
            event: UsageEvent {
                source: SourceKind::ALL[(i % 3) as usize],
                dedup_key: format!("k{i}"),
                ts_ms: NOW_MS - (i * 365 * 86_400_000 / EVENTS),
                model: "claude-sonnet-4-6".into(),
                session_id: Some(format!("s{}", i / 50)),
                cwd: Some(format!("/w/p{}", i % 20)),
                tokens: TokenBreakdown {
                    input: 100,
                    output: 50,
                    cache_read: 1000,
                    ..Default::default()
                },
            },
            project: Some(format!("/w/p{}", i % 20)),
            parser_version: 1,
        })
        .collect();
    store.upsert_events(&records).unwrap();
    store.reprice(&Pricing::bundled()).unwrap();
    let reader: Reader = store.reader().unwrap();
    let b = DayBoundary::new(chrono_tz::America::Los_Angeles, 4);
    let f = Filter::default();

    let gauge = time("gauge", || {
        gauge::gauge(&reader, &f, &b, NOW_MS, Metric::Cost).unwrap()
    });
    let summary = time("summary", || {
        aggregate::summary(&reader, &f, &b, NOW_MS).unwrap()
    });
    let heatmap = time("heatmap", || {
        aggregate::heatmap(&reader, &f, &b, NOW_MS, Metric::Cost).unwrap()
    });
    time("daily", || {
        aggregate::daily(&reader, &f, &b, NOW_MS).unwrap()
    });
    time("weekly", || {
        aggregate::weekly(&reader, &f, &b, NOW_MS).unwrap()
    });
    time("projects", || {
        aggregate::projects(&reader, &f, &b, Metric::Cost).unwrap()
    });
    time("buckets", || {
        use agentbar_core::Queries;
        reader
            .buckets(&SourceKind::ALL, i64::MIN, i64::MAX)
            .unwrap()
    });
    time("reprice", || store.reprice(&Pricing::bundled()).unwrap());

    // Loose regression guard (the pre-index implementation took ~80ms for
    // the gauge on a laptop).
    assert!(gauge < Duration::from_millis(40), "gauge took {gauge:?}");
    let _ = (summary, heatmap);
}
