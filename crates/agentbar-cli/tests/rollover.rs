//! The CLI takes its day boundary from the app's `rollover_hour` setting in
//! the database, so both agree on what "a day" is; `--rollover-hour` still
//! overrides it.

mod common;

use agentbar_core::{Store, settings::keys};
use common::{Fixture, assert_golden};

const DAILY: &[&str] = &["--no-ingest", "daily", "--until", "2026-11-05"];

fn with_flag(hour: &str) -> Vec<&str> {
    let mut v = vec!["--rollover-hour", hour];
    v.extend(DAILY);
    v
}

#[test]
fn rollover_hour_comes_from_the_database() {
    let f = Fixture::new();
    f.stdout(&["ingest"]);
    // Unset: the 4am default, as in the other goldens.
    assert_golden("daily.txt", &f.stdout(DAILY));

    Store::open(&f.db)
        .unwrap()
        .set_setting(keys::ROLLOVER_HOUR, "12")
        .unwrap();
    let from_setting = f.stdout(DAILY);
    assert_golden("daily-rollover-12.txt", &from_setting);
    assert_eq!(from_setting, f.stdout(&with_flag("12")));

    // The flag wins over the setting.
    assert_golden("daily.txt", &f.stdout(&with_flag("4")));
}

#[test]
fn gauge_uses_the_stored_rollover_hour() {
    let f = Fixture::new();
    f.stdout(&["ingest"]);
    Store::open(&f.db)
        .unwrap()
        .set_setting(keys::ROLLOVER_HOUR, "12")
        .unwrap();
    // Time-of-day mode a month after the fixtures: at 18:00 with a noon
    // rollover a quarter of the logical day has gone.
    let out = f.stdout(&[
        "--no-ingest",
        "gauge",
        "--at",
        "2026-12-04T18:00:00Z",
        "--json",
    ]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["mode"], "time_of_day", "{out}");
    let fill = v["fill"].as_f64().unwrap();
    assert!((fill - 0.25).abs() < 1e-9, "{out}");
}
