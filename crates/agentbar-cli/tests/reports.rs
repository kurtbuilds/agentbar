//! Golden tests for `daily`, `weekly`, `gauge` and `--json` on the fixtures
//! (UTC, 4am rollover, fixed `--until` / `--at`).

mod common;

use common::{Fixture, assert_golden};

/// One fixture DB per test file run, ingested once.
fn ingested() -> Fixture {
    let f = Fixture::new();
    f.stdout(&["ingest"]);
    f
}

fn golden(f: &Fixture, name: &str, args: &[&str]) {
    let mut full = vec!["--no-ingest"];
    full.extend(args);
    assert_golden(name, &f.stdout(&full));
}

#[test]
fn daily() {
    let f = ingested();
    golden(&f, "daily.txt", &["daily", "--until", "2026-11-05"]);
    golden(
        &f,
        "daily.json",
        &["daily", "--until", "2026-11-05", "--json"],
    );
    golden(
        &f,
        "daily-codex.txt",
        &[
            "daily",
            "--since",
            "2026-11-02",
            "--until",
            "2026-11-04",
            "--source",
            "codex",
        ],
    );
}

#[test]
fn weekly() {
    let f = ingested();
    golden(&f, "weekly.txt", &["weekly", "--until", "2026-11-08"]);
    golden(
        &f,
        "weekly.json",
        &["weekly", "--until", "2026-11-08", "--json"],
    );
}

#[test]
fn gauge() {
    let f = ingested();
    // Trailing-7 mode on the last fixture day.
    golden(&f, "gauge.txt", &["gauge", "--at", "2026-11-04T20:00:00Z"]);
    golden(
        &f,
        "gauge.json",
        &["gauge", "--at", "2026-11-04T20:00:00Z", "--json"],
    );
    golden(
        &f,
        "gauge-tokens-claude.txt",
        &[
            "gauge",
            "--at",
            "2026-11-02T20:00:00Z",
            "--metric",
            "tokens",
            "--source",
            "claude",
        ],
    );
    // A month later there is no recent history: time-of-day mode, half the
    // logical day (04:00 → 04:00) gone at 16:00.
    golden(
        &f,
        "gauge-time-of-day.txt",
        &["gauge", "--at", "2026-12-05T16:00:00Z"],
    );
}

#[test]
fn summary_json() {
    let f = ingested();
    golden(&f, "summary.json", &["summary", "--json"]);
    // The default command takes --json too.
    assert_eq!(
        f.stdout(&["--no-ingest", "--json"]),
        f.stdout(&["--no-ingest", "summary", "--json"])
    );
}

#[test]
fn empty_reports() {
    let f = Fixture::new();
    assert_eq!(
        f.stdout(&[
            "--no-ingest",
            "daily",
            "--since",
            "2026-11-01",
            "--until",
            "2026-11-02"
        ]),
        "2026-11-01 .. 2026-11-02: no usage recorded\n"
    );
    assert_eq!(f.stdout(&["--no-ingest", "weekly", "--json"]), "[]\n");
}

#[test]
fn bad_gauge_arguments_fail() {
    let f = Fixture::new();
    assert!(!f.run(&["gauge", "--metric", "watts"]).ok);
    assert!(!f.run(&["gauge", "--at", "yesterday"]).ok);
    let r = f.run(&["--json", "daily"]);
    assert!(!r.ok);
    assert!(r.stderr.contains("go after the subcommand"), "{}", r.stderr);
}
