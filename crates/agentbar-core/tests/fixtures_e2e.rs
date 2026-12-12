//! End to end: the synthetic logs under `fixtures/` → the built-in parsers →
//! a temporary database → every query.
//!
//! Fixture contents (UTC; the day boundary below is UTC with a 0h rollover,
//! so logical days are calendar days):
//! - Claude, 2026-11-01: msg_01 (streaming duplicate, also copied into the
//!   resumed session), msg_02, msg_03, msg_04 (no requestId), the subagent's
//!   msg_20; `<synthetic>` and a truncated line are skipped.
//! - Claude, 2026-11-02: msg_10 from the resumed session.
//! - Codex, 2026-11-03: one session present in both `sessions/` and
//!   `archived_sessions/` (`.zst`), counted once.
//! - Antigravity, 2026-11-02 and 2026-11-04: two rows (and a repeated one).

use agentbar_core::{
    DateRange, DayBoundary, Engine, Env, Filter, GaugeMode, Metric, SourceKind, Store,
    TokenBreakdown,
};
use chrono::NaiveDate;
use std::path::{Path, PathBuf};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .canonicalize()
        .unwrap()
}

/// An environment whose only logs are the fixtures.
fn fixture_env(home: &Path) -> Env {
    let f = fixtures();
    let var = |k: &str, sub: &str| (k.to_string(), f.join(sub).display().to_string());
    Env {
        home: home.to_path_buf(),
        vars: [
            var("CLAUDE_CONFIG_DIR", "claude"),
            var("CODEX_HOME", "codex"),
            var("GEMINI_CLI_HOME", "antigravity"),
        ]
        .into(),
        ..Default::default()
    }
}

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn utc() -> DayBoundary {
    DayBoundary::new(chrono_tz::UTC, 0)
}

/// 2026-11-05T12:00:00Z: the day after the last fixture event.
const NOW_MS: i64 = 1_793_880_000_000;
/// 2026-11-04T20:00:00Z: after the last fixture event, on its day.
const ON_LAST_DAY_MS: i64 = 1_793_822_400_000;

fn tokens(
    input: u64,
    output: u64,
    reasoning: u64,
    cache_read: u64,
    cw5m: u64,
    cw1h: u64,
) -> TokenBreakdown {
    TokenBreakdown {
        input,
        output,
        reasoning,
        cache_read,
        cache_write_5m: cw5m,
        cache_write_1h: cw1h,
    }
}

fn ingested() -> (tempfile::TempDir, Engine) {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join("agentbar.sqlite")).unwrap();
    let engine = Engine::with_builtin_parsers(store, fixture_env(tmp.path())).unwrap();
    let report = engine.ingest().unwrap();
    assert_eq!(report.errors().count(), 0, "{report:?}");
    (tmp, engine)
}

fn source_filter(kind: SourceKind) -> Filter {
    Filter {
        source: Some(kind),
        ..Filter::default()
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

#[test]
fn detects_every_source_and_dedupes_across_files() {
    let (_tmp, engine) = ingested();
    let found: Vec<_> = engine
        .detected_sources()
        .unwrap()
        .into_iter()
        .map(|s| (s.kind, s.file_count(), s.event_count))
        .collect();
    assert_eq!(
        found,
        [
            // msg_01 is in two files and streamed twice: one event.
            (SourceKind::Claude, 3, 7),
            // The same session in sessions/ and archived_sessions/: once.
            (SourceKind::Codex, 2, 5),
            (SourceKind::Antigravity, 1, 2),
        ]
    );
    // A second ingest changes nothing.
    assert_eq!(engine.ingest().unwrap().events_upserted(), 0);
    assert_eq!(engine.store().event_count(None).unwrap(), 14);
}

#[test]
fn summary_per_source() {
    let (_tmp, engine) = ingested();
    let r = engine.reader().unwrap();
    let b = utc();
    // (source, tokens, cost, unpriced tokens). Claude's 2 unpriced tokens are
    // msg_04 (claude-sonnet-4-5, not in the bundled price snapshot).
    let expect = [
        (
            SourceKind::Claude,
            tokens(94, 269, 0, 3_400, 600, 300),
            0.014939,
            2,
        ),
        (
            SourceKind::Codex,
            tokens(4_000, 490, 160, 3_600, 0, 0),
            0.01195,
            0,
        ),
        (
            SourceKind::Antigravity,
            tokens(1_700, 1_100, 40, 16_000, 300, 0),
            0.034085,
            0,
        ),
    ];
    for (kind, t, cost, unpriced) in expect {
        let s = r.summary(&source_filter(kind), &b, NOW_MS).unwrap();
        assert_eq!(s.all_time.tokens, t, "{kind}");
        assert!(
            close(s.all_time.cost_usd, cost),
            "{kind}: {}",
            s.all_time.cost_usd
        );
        assert_eq!(s.all_time.unpriced_tokens, unpriced, "{kind}");
    }
    let all = r.summary(&Filter::default(), &b, NOW_MS).unwrap();
    assert_eq!(all.all_time.events, 14);
    assert_eq!(all.all_time.tokens.total(), 32_053);
    assert!(close(all.all_time.cost_usd, 0.014939 + 0.01195 + 0.034085));
    // NOW is Thursday 2026-11-05: this ISO week is Mon 11-02 .. today.
    assert_eq!(all.today.events, 0);
    assert_eq!(all.this_week.events, 8);
    assert_eq!(all.this_month.events, 14);
    assert_eq!(all.first_event_ms, Some(1_793_527_201_000));
    assert_eq!(all.last_event_ms, Some(1_793_817_000_000));
}

#[test]
fn by_model_rows() {
    let (_tmp, engine) = ingested();
    let rows = engine
        .reader()
        .unwrap()
        .by_model(&Filter::default(), &utc())
        .unwrap();
    let got: Vec<_> = rows
        .iter()
        .map(|r| (r.source, r.model.as_str(), r.amount.events))
        .collect();
    assert_eq!(
        got,
        [
            (SourceKind::Claude, "claude-opus-4-5-20251101", 4),
            (SourceKind::Claude, "claude-opus-4-6", 1),
            (SourceKind::Claude, "claude-haiku-4-5", 1),
            (SourceKind::Claude, "claude-sonnet-4-5-20250929", 1),
            (SourceKind::Codex, "gpt-5-codex", 3),
            (SourceKind::Codex, "gpt-5.1-codex-max", 2),
            (SourceKind::Antigravity, "claude-opus-4-6", 1),
            (SourceKind::Antigravity, "gemini-3.5-flash-high", 1),
        ]
    );
}

#[test]
fn daily_weekly_weekday_heatmap() {
    let (_tmp, engine) = ingested();
    let r = engine.reader().unwrap();
    let b = utc();
    let all = Filter::default();

    let daily: Vec<_> = r
        .daily(&all, &b, NOW_MS)
        .unwrap()
        .into_iter()
        .map(|p| (p.day, p.amount.events, p.amount.tokens.total()))
        .collect();
    assert_eq!(
        daily,
        [
            (day(2026, 11, 1), 6, 3_819),
            (day(2026, 11, 2), 2, 17_684),
            (day(2026, 11, 3), 5, 8_250),
            (day(2026, 11, 4), 1, 2_300),
            (day(2026, 11, 5), 0, 0),
        ]
    );

    // 2026-11-01 is a Sunday, so it is the last day of its ISO week.
    let weekly = r.weekly(&all, &b, NOW_MS).unwrap();
    let weeks: Vec<_> = weekly
        .iter()
        .map(|w| {
            let sources: Vec<_> = w.by_source.iter().map(|s| s.source).collect();
            (w.week_start, w.amount.events, sources)
        })
        .collect();
    assert_eq!(
        weeks,
        [
            (day(2026, 10, 26), 6, vec![SourceKind::Claude]),
            (day(2026, 11, 2), 8, SourceKind::ALL.to_vec()),
        ]
    );

    let weekday = r.weekday_avg(&all, &b, NOW_MS, Metric::Cost).unwrap();
    let active: Vec<_> = weekday.iter().map(|w| w.active_days).collect();
    assert_eq!(active, [1, 1, 1, 0, 0, 0, 1]); // Mon, Tue, Wed, Sun
    assert!(close(weekday[2].avg_cost_usd, 0.027875));

    let range = Filter {
        range: DateRange {
            since: Some(day(2026, 11, 1)),
            until: Some(day(2026, 11, 7)),
        },
        source: None,
    };
    let levels: Vec<_> = r
        .heatmap(&range, &b, NOW_MS, Metric::Cost)
        .unwrap()
        .iter()
        .map(|c| c.level)
        .collect();
    // Max is 11-04 ($0.0279); the others are 27%..49% of it (level 2: >=25%).
    assert_eq!(levels, [2, 2, 2, 4, 0, 0, 0]);
}

#[test]
fn projects_and_source_filter() {
    let (_tmp, engine) = ingested();
    let r = engine.reader().unwrap();
    let b = utc();
    let rows: Vec<_> = r
        .projects(&Filter::default(), &b, Metric::Tokens)
        .unwrap()
        .into_iter()
        .map(|p| (p.name, p.amount.events))
        .collect();
    assert_eq!(
        rows,
        [
            ("codex-project".to_string(), 5),
            ("agy-project".to_string(), 2),
            ("project".to_string(), 7),
        ]
    );
    let codex_only = r
        .projects(&source_filter(SourceKind::Codex), &b, Metric::Cost)
        .unwrap();
    assert_eq!(codex_only.len(), 1);
}

#[test]
fn gauge_modes() {
    let (_tmp, engine) = ingested();
    let r = engine.reader().unwrap();
    let b = utc();

    // On 11-04: trailing-7 baseline over 11-01..11-03 (history < 28 days).
    let g = r
        .gauge(&Filter::default(), &b, ON_LAST_DAY_MS, Metric::Cost)
        .unwrap();
    assert_eq!(g.mode, GaugeMode::Trailing7d);
    assert_eq!(g.day, day(2026, 11, 4));
    assert_eq!(
        g.baseline_days,
        [day(2026, 11, 1), day(2026, 11, 2), day(2026, 11, 3)]
    );
    let baseline = (0.013519 + 0.00763 + 0.01195) / 3.0;
    assert!(close(g.baseline.unwrap(), baseline));
    assert!(close(g.today, 0.027875));
    assert!(close(g.fill, 0.027875 / baseline));

    // Long after the fixtures: no recent history.
    let later = NOW_MS + 30 * 86_400_000;
    let g = r
        .gauge(&Filter::default(), &b, later, Metric::Tokens)
        .unwrap();
    assert_eq!(g.mode, GaugeMode::TimeOfDay);
    assert!(close(g.fill, 0.5));
}
