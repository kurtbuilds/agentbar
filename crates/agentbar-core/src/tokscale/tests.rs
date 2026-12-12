use super::*;
use crate::model::{TokenBreakdown, UsageEvent};
use crate::store::{EventRecord, Store};
use chrono::TimeZone;
use chrono_tz::America::Los_Angeles;
use serde_json::{Value, json};

fn la(y: i32, m: u32, d: u32, h: u32, mi: u32) -> i64 {
    Los_Angeles
        .with_ymd_and_hms(y, m, d, h, mi, 0)
        .earliest()
        .unwrap()
        .timestamp_millis()
}

/// Friday 2026-12-11, noon in Los Angeles.
fn now() -> i64 {
    la(2026, 12, 11, 12, 0)
}

struct Ev {
    source: SourceKind,
    ts: i64,
    model: &'static str,
    tokens: TokenBreakdown,
    cost: Option<f64>,
}

fn ev(source: SourceKind, ts: i64, model: &'static str, cost: Option<f64>) -> Ev {
    Ev {
        source,
        ts,
        model,
        tokens: TokenBreakdown {
            input: 100,
            output: 20,
            reasoning: 5,
            cache_read: 1000,
            cache_write_5m: 30,
            cache_write_1h: 7,
        },
        cost,
    }
}

fn put(store: &Store, evs: &[Ev]) -> Vec<String> {
    let mut keys = Vec::new();
    for e in evs {
        let key = format!("k{}", store.event_count(None).unwrap());
        store
            .upsert_events(&[EventRecord {
                event: UsageEvent {
                    source: e.source,
                    dedup_key: key.clone(),
                    ts_ms: e.ts,
                    model: e.model.into(),
                    session_id: None,
                    cwd: None,
                    tokens: e.tokens,
                },
                project: None,
                parser_version: 1,
            }])
            .unwrap();
        store
            .exec(
                "UPDATE usage_event SET cost_usd = ?1, price_version = 1 WHERE dedup_key = ?2",
                rusqlite::params![e.cost, key],
            )
            .unwrap();
        keys.push(key);
    }
    keys
}

fn build_from(store: &Store) -> Payload {
    payload(
        store,
        &SourceKind::ALL,
        Los_Angeles,
        now(),
        "agentbar-test",
        Some(Device {
            id: "dev-1".into(),
            name: None,
        }),
    )
    .unwrap()
}

/// tokscale's client ids (`SUPPORTED_CLIENT_TYPES`) that AgentBar can send.
const TOKSCALE_CLIENTS: [&str; 3] = ["claude", "codex", "antigravity"];

fn exceeds(actual: f64, expected: f64, rel: f64, abs: f64) -> bool {
    (actual - expected).abs() > (expected.abs() * rel).max(abs)
}

fn is_day(s: &str) -> bool {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok_and(|d| fmt_day(d) == s)
}

/// The checks of tokscale's `validateSubmission`
/// (`packages/frontend/src/lib/validation/submission.ts`), run on the JSON
/// as the server receives it. Returns every error, like the server.
fn server_errors(json: &Value, server_now_ms: i64) -> Vec<String> {
    let mut errors = Vec::new();
    let p: Payload = match serde_json::from_value(json.clone()) {
        Ok(p) => p,
        Err(e) => return vec![format!("schema: {e}")],
    };
    // Schema-level rules zod enforces.
    if p.meta.version.chars().count() > 20 {
        errors.push("meta.version longer than 20".into());
    }
    for d in [&p.meta.date_range.start, &p.meta.date_range.end] {
        if !is_day(d) {
            errors.push(format!("bad date {d}"));
        }
    }
    if let Some(dev) = &p.device
        && !Device::is_valid_id(&dev.id)
    {
        errors.push(format!("bad device id {}", dev.id));
    }
    for c in &p.summary.clients {
        if !TOKSCALE_CLIENTS.contains(&c.as_str()) {
            errors.push(format!("unknown client {c}"));
        }
    }
    let mut seen = BTreeSet::new();
    for day in &p.contributions {
        if !is_day(&day.date) {
            errors.push(format!("bad date {}", day.date));
        }
        if !seen.insert(day.date.clone()) {
            errors.push(format!("duplicate date {}", day.date));
        }
        if day.intensity > 4 {
            errors.push(format!("intensity {} on {}", day.intensity, day.date));
        }
        for r in &day.clients {
            if !TOKSCALE_CLIENTS.contains(&r.client.as_str()) {
                errors.push(format!("unknown client {}", r.client));
            }
            if r.model_id.is_empty() {
                errors.push(format!("empty modelId on {}", day.date));
            }
            if r.cost < 0.0 || !r.cost.is_finite() {
                errors.push(format!("bad cost on {}", day.date));
            }
        }
    }

    // No future dates (server: UTC today + 2 days).
    let max_day = DateTime::<Utc>::from_timestamp_millis(server_now_ms + 2 * 86_400_000)
        .unwrap()
        .format("%Y-%m-%d")
        .to_string();
    if p.meta.date_range.end > max_day {
        errors.push("date range extends into the future".into());
    }
    for day in &p.contributions {
        if day.date > max_day {
            errors.push(format!("future date {}", day.date));
        }
    }

    // Summary totals within 1% of the day sums.
    let token_sum: f64 = p.contributions.iter().map(|d| d.totals.tokens as f64).sum();
    let cost_sum: f64 = p.contributions.iter().map(|d| d.totals.cost).sum();
    let total_tokens = p.summary.total_tokens as f64;
    if (token_sum - total_tokens).abs() > total_tokens * 0.01
        && (token_sum - total_tokens).abs() > 100.0
    {
        errors.push("summary tokens disagree with days".into());
    }
    if (cost_sum - p.summary.total_cost).abs() > p.summary.total_cost * 0.01
        && (cost_sum - p.summary.total_cost).abs() > 0.1
    {
        errors.push("summary cost disagrees with days".into());
    }
    if p.summary.total_cost > 0.0 && p.summary.total_tokens == 0 {
        errors.push("cost submitted without tokens".into());
    }

    for day in &p.contributions {
        if day.totals.cost > 0.0 && day.totals.tokens == 0 {
            errors.push(format!("{}: cost without tokens", day.date));
        }
        if exceeds(
            day.token_breakdown.total() as f64,
            day.totals.tokens as f64,
            0.01,
            100.0,
        ) {
            errors.push(format!(
                "{}: tokenBreakdown disagrees with totals",
                day.date
            ));
        }
        if !day.clients.is_empty() {
            let t: f64 = day.clients.iter().map(|c| c.tokens.total() as f64).sum();
            let c: f64 = day.clients.iter().map(|c| c.cost).sum();
            if exceeds(t, day.totals.tokens as f64, 0.01, 100.0) {
                errors.push(format!("{}: client tokens disagree with totals", day.date));
            }
            if exceeds(c, day.totals.cost, 0.01, 0.1) {
                errors.push(format!("{}: client cost disagrees with totals", day.date));
            }
        }
    }
    errors
}

#[test]
fn maps_fields_and_groups_by_day_source_and_model() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(
                SourceKind::Claude,
                la(2026, 12, 10, 9, 0),
                "opus",
                Some(1.0),
            ),
            ev(
                SourceKind::Claude,
                la(2026, 12, 10, 15, 0),
                "opus",
                Some(2.0),
            ),
            ev(
                SourceKind::Claude,
                la(2026, 12, 10, 16, 0),
                "sonnet",
                Some(0.5),
            ),
            ev(
                SourceKind::Codex,
                la(2026, 12, 10, 17, 0),
                "gpt-5",
                Some(0.25),
            ),
        ],
    );
    let p = build_from(&s);
    assert_eq!(p.contributions.len(), 1);
    let day = &p.contributions[0];
    assert_eq!(day.date, "2026-12-10");
    let rows: Vec<(&str, &str, u64, f64)> = day
        .clients
        .iter()
        .map(|r| (r.client.as_str(), r.model_id.as_str(), r.messages, r.cost))
        .collect();
    assert_eq!(
        rows,
        [
            ("claude", "opus", 2, 3.0),
            ("claude", "sonnet", 1, 0.5),
            ("codex", "gpt-5", 1, 0.25),
        ]
    );
    // Two cache-write tiers fold into cacheWrite; the rest map one to one.
    assert_eq!(
        day.clients[0].tokens,
        Tokens {
            input: 200,
            output: 40,
            cache_read: 2000,
            cache_write: 74,
            reasoning: 10,
        }
    );
    assert_eq!(day.totals.tokens, 4 * 1162);
    assert_eq!(day.token_breakdown.total(), day.totals.tokens);
    assert_eq!(day.totals.cost, 3.75);
    assert_eq!(day.totals.messages, 4);
    assert_eq!(day.totals.cost_is_complete, None);
    assert_eq!(day.intensity, 4);
    assert_eq!(p.summary.clients, ["claude", "codex"]);
    assert_eq!(p.summary.models, ["gpt-5", "opus", "sonnet"]);
    assert!(server_errors(&serde_json::to_value(&p).unwrap(), now()).is_empty());
}

#[test]
fn days_run_midnight_to_midnight_in_the_timezone() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            // The app's 04:00 rollover would put these on the same day;
            // tokscale's days start at midnight.
            ev(SourceKind::Claude, la(2026, 12, 9, 23, 50), "m", Some(1.0)),
            ev(SourceKind::Claude, la(2026, 12, 10, 0, 10), "m", Some(1.0)),
        ],
    );
    let p = build_from(&s);
    let dates: Vec<&str> = p.contributions.iter().map(|c| c.date.as_str()).collect();
    assert_eq!(dates, ["2026-12-09", "2026-12-10"]);
    assert_eq!(p.meta.date_range.start, "2026-12-09");
    assert_eq!(p.meta.date_range.end, "2026-12-10");
}

#[test]
fn unpriced_tokens_mark_the_day_cost_incomplete() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(
                SourceKind::Claude,
                la(2026, 12, 9, 9, 0),
                "known",
                Some(1.0),
            ),
            ev(
                SourceKind::Claude,
                la(2026, 12, 9, 10, 0),
                "new-model",
                None,
            ),
            ev(
                SourceKind::Claude,
                la(2026, 12, 10, 9, 0),
                "known",
                Some(1.0),
            ),
        ],
    );
    let p = build_from(&s);
    assert_eq!(p.contributions[0].totals.cost_is_complete, Some(false));
    assert_eq!(p.contributions[0].totals.cost, 1.0);
    assert_eq!(p.contributions[1].totals.cost_is_complete, None);
    let v = serde_json::to_value(&p).unwrap();
    assert_eq!(
        v["contributions"][0]["totals"]["costIsComplete"],
        json!(false)
    );
    assert!(
        v["contributions"][1]["totals"]
            .get("costIsComplete")
            .is_none()
    );
}

#[test]
fn only_this_machines_events_are_submitted() {
    let s = Store::open_in_memory().unwrap();
    let keys = put(
        &s,
        &[
            ev(SourceKind::Claude, la(2026, 12, 10, 9, 0), "m", Some(1.0)),
            ev(SourceKind::Claude, la(2026, 12, 10, 10, 0), "m", Some(2.0)),
        ],
    );
    // A row owned by another Mac, and another Mac's synced hourly rollup.
    s.exec(
        "UPDATE usage_event SET origin_machine = 'other-mac' WHERE dedup_key = ?1",
        [&keys[1]],
    )
    .unwrap();
    s.exec(
        "INSERT INTO remote_rollup (name, machine_id, source_id, ts_utc, model, project,
            input, output, reasoning, cache_read, cache_write_5m, cache_write_1h,
            cost_usd, unpriced_tokens, events)
         VALUES ('r1', 'other-mac', 'claude', ?1, 'm', NULL, 9, 9, 0, 0, 0, 0, 4.0, 0, 3)",
        [la(2026, 12, 10, 11, 0)],
    )
    .unwrap();
    let p = build_from(&s);
    assert_eq!(p.summary.total_cost, 1.0);
    assert_eq!(p.contributions[0].totals.messages, 1);
}

#[test]
fn future_events_are_left_out() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(SourceKind::Claude, la(2026, 12, 11, 9, 0), "m", Some(1.0)),
            ev(SourceKind::Claude, la(2026, 12, 20, 9, 0), "m", Some(1.0)),
        ],
    );
    let p = build_from(&s);
    assert_eq!(p.meta.date_range.end, "2026-12-11");
    assert_eq!(p.contributions.len(), 1);
}

#[test]
fn summary_years_and_intensity_follow_tokscale() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(SourceKind::Claude, la(2025, 12, 30, 9, 0), "m", Some(8.0)),
            ev(SourceKind::Claude, la(2026, 1, 2, 9, 0), "m", Some(4.0)),
            ev(SourceKind::Claude, la(2026, 3, 1, 9, 0), "m", Some(1.0)),
            ev(SourceKind::Codex, la(2026, 3, 2, 9, 0), "m", Some(0.0)),
        ],
    );
    let p = build_from(&s);
    let intensities: Vec<u8> = p.contributions.iter().map(|c| c.intensity).collect();
    // cost / max: 1.0, 0.5, 0.125, 0.0
    assert_eq!(intensities, [4, 3, 1, 0]);
    assert_eq!(p.summary.total_days, 4);
    // A day with tokens but no cost is still active.
    assert_eq!(p.summary.active_days, 4);
    assert_eq!(p.summary.total_cost, 13.0);
    assert_eq!(p.summary.average_per_day, 13.0 / 4.0);
    assert_eq!(p.summary.max_cost_in_single_day, 8.0);
    assert_eq!(p.summary.total_tokens, 4 * 1162);
    let years: Vec<(&str, u64, f64, &str, &str)> = p
        .years
        .iter()
        .map(|y| {
            (
                y.year.as_str(),
                y.total_tokens,
                y.total_cost,
                y.range.start.as_str(),
                y.range.end.as_str(),
            )
        })
        .collect();
    assert_eq!(
        years,
        [
            ("2025", 1162, 8.0, "2025-12-30", "2025-12-30"),
            ("2026", 3 * 1162, 5.0, "2026-01-02", "2026-03-02"),
        ]
    );
    assert!(server_errors(&serde_json::to_value(&p).unwrap(), now()).is_empty());
}

#[test]
fn empty_store_gives_a_valid_empty_payload() {
    let s = Store::open_in_memory().unwrap();
    let p = build_from(&s);
    assert!(p.contributions.is_empty());
    assert_eq!(p.meta.date_range.start, "2026-12-11");
    assert_eq!(p.summary.average_per_day, 0.0);
    assert!(server_errors(&serde_json::to_value(&p).unwrap(), now()).is_empty());
}

#[test]
fn empty_model_is_sent_as_unknown() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[ev(
            SourceKind::Claude,
            la(2026, 12, 10, 9, 0),
            "",
            Some(1.0),
        )],
    );
    let p = build_from(&s);
    assert_eq!(p.contributions[0].clients[0].model_id, UNKNOWN_MODEL);
}

#[test]
fn json_uses_tokscales_field_names() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[ev(
            SourceKind::Codex,
            la(2026, 12, 10, 9, 0),
            "gpt-5",
            Some(0.5),
        )],
    );
    let v = serde_json::to_value(build_from(&s)).unwrap();
    let keys = |v: &Value| -> Vec<String> {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    assert_eq!(
        keys(&v),
        ["contributions", "device", "meta", "summary", "years"]
    );
    assert_eq!(keys(&v["meta"]), ["dateRange", "generatedAt", "version"]);
    assert_eq!(
        keys(&v["summary"]),
        [
            "activeDays",
            "averagePerDay",
            "clients",
            "maxCostInSingleDay",
            "models",
            "totalCost",
            "totalDays",
            "totalTokens"
        ]
    );
    let day = &v["contributions"][0];
    assert_eq!(
        keys(day),
        ["clients", "date", "intensity", "tokenBreakdown", "totals"]
    );
    assert_eq!(
        keys(&day["tokenBreakdown"]),
        ["cacheRead", "cacheWrite", "input", "output", "reasoning"]
    );
    assert_eq!(
        keys(&day["clients"][0]),
        ["client", "cost", "messages", "modelId", "tokens"]
    );
    assert_eq!(
        keys(&v["years"][0]),
        ["range", "totalCost", "totalTokens", "year"]
    );
    assert_eq!(v["meta"]["generatedAt"], json!("2026-12-11T20:00:00.000Z"));
}

#[test]
fn validator_catches_inconsistent_payloads() {
    // Guards the test oracle itself: a hand-broken payload must fail.
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[ev(
            SourceKind::Claude,
            la(2026, 12, 10, 9, 0),
            "m",
            Some(1.0),
        )],
    );
    let mut p = build_from(&s);
    p.contributions[0].totals.tokens += 10_000;
    p.contributions[0].clients[0].client = "nope".into();
    p.contributions.push(p.contributions[0].clone());
    let errors = server_errors(&serde_json::to_value(&p).unwrap(), now());
    assert!(errors.iter().any(|e| e.contains("tokenBreakdown")));
    assert!(errors.iter().any(|e| e.contains("unknown client")));
    assert!(errors.iter().any(|e| e.contains("duplicate date")));
}

#[test]
fn device_ids_and_version_label() {
    assert!(Device::is_valid_id("A1b2.c_d:e-f"));
    assert!(!Device::is_valid_id(""));
    assert!(!Device::is_valid_id("has space"));
    assert!(!Device::is_valid_id(&"x".repeat(97)));
    assert_eq!(version_label("0.1.0"), "agentbar-0.1.0");
    assert!(version_label("10.20.30-beta.123456").chars().count() <= 20);
}

#[test]
fn priority_tier_merges_into_the_base_model() {
    let s = Store::open_in_memory().unwrap();
    put(
        &s,
        &[
            ev(
                SourceKind::Codex,
                la(2026, 12, 10, 9, 0),
                "gpt-5.5",
                Some(1.0),
            ),
            ev(
                SourceKind::Codex,
                la(2026, 12, 10, 10, 0),
                "gpt-5.5 (priority)",
                Some(2.0),
            ),
        ],
    );
    let p = build_from(&s);
    let rows = &p.contributions[0].clients;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].model_id, "gpt-5.5");
    assert_eq!(rows[0].messages, 2);
    assert_eq!(rows[0].cost, 3.0);
    assert_eq!(p.summary.models, ["gpt-5.5"]);
}

fn write_config(home: &std::path::Path, file: &str, text: &str) {
    let dir = home.join(".config/tokscale");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file), text).unwrap();
}

#[test]
fn reads_tokscale_login_and_device() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(read_credentials(home.path()), None);
    assert_eq!(device(home.path(), "mac-1").id, "mac-1");

    write_config(
        home.path(),
        "credentials.json",
        r#"{"token":" tk_123 ","username":"octo","avatarUrl":"x","createdAt":"y"}"#,
    );
    write_config(
        home.path(),
        "device.json",
        r#"{"id":"dev_abc","createdAt":"y"}"#,
    );
    assert_eq!(
        read_credentials(home.path()),
        Some(Credentials {
            token: "tk_123".into(),
            username: Some("octo".into()),
        })
    );
    assert_eq!(device(home.path(), "mac-1").id, "dev_abc");

    write_config(
        home.path(),
        "credentials.json",
        r#"{"token":"","username":"octo"}"#,
    );
    write_config(home.path(), "device.json", r#"{"id":"has space"}"#);
    assert_eq!(read_credentials(home.path()), None);
    assert_eq!(device(home.path(), "mac-1").id, "mac-1");
    write_config(home.path(), "credentials.json", "not json");
    assert_eq!(read_credentials(home.path()), None);
}

#[test]
fn submit_url_joins_the_origin() {
    assert_eq!(
        submit_url(DEFAULT_API_URL),
        "https://tokscale.ai/api/submit"
    );
    assert_eq!(
        submit_url("http://localhost:3000/"),
        "http://localhost:3000/api/submit"
    );
}

#[test]
fn status_records_successes_and_errors() {
    let s = Store::open_in_memory().unwrap();
    assert_eq!(status(&s).unwrap(), SubmitStatus::default());
    record_result(&s, 10, Some("401: Invalid API token")).unwrap();
    assert_eq!(
        status(&s).unwrap(),
        SubmitStatus {
            last_attempt_ms: Some(10),
            last_success_ms: None,
            last_error: Some("401: Invalid API token".into()),
        }
    );
    record_result(&s, 20, None).unwrap();
    assert_eq!(
        status(&s).unwrap(),
        SubmitStatus {
            last_attempt_ms: Some(20),
            last_success_ms: Some(20),
            last_error: None,
        }
    );
    record_result(&s, 30, Some("offline")).unwrap();
    let st = status(&s).unwrap();
    assert_eq!(st.last_success_ms, Some(20));
    assert_eq!(st.last_error.as_deref(), Some("offline"));
}
