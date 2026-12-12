//! `agentbar sources|ingest|summary` on the synthetic fixtures.

mod common;

use common::{Fixture, assert_golden};

#[test]
fn summary_is_the_default_command_and_ingests_first() {
    let f = Fixture::new();
    let out = f.stdout(&[]);
    assert_golden("summary.txt", &out);
    assert_eq!(f.stdout(&["summary"]), out);
}

#[test]
fn summary_filters() {
    let f = Fixture::new();
    f.stdout(&["ingest"]);
    let out = f.stdout(&[
        "summary",
        "--no-ingest",
        "--since",
        "2026-11-02",
        "--until",
        "2026-11-03",
    ]);
    assert_golden("summary-range.txt", &out);
    let codex = f.stdout(&["summary", "--no-ingest", "--source", "codex"]);
    assert!(codex.starts_with("All time, codex only\n"), "{codex}");
    assert!(codex.contains("gpt-5-codex") && !codex.contains("Claude"));
    // The default command takes the same flags.
    assert_eq!(f.stdout(&["--no-ingest", "--source", "codex"]), codex);
    let none = f.stdout(&["summary", "--no-ingest", "--since", "2027-01-01"]);
    assert_eq!(none, "Since 2027-01-01: no usage recorded\n");
}

#[test]
fn no_ingest_reports_only_what_is_stored() {
    let f = Fixture::new();
    let out = f.stdout(&["--no-ingest"]);
    assert_eq!(out, "All time: no usage recorded\n");
}

#[test]
fn bad_arguments_fail() {
    let f = Fixture::new();
    let r = f.run(&["summary", "--source", "gemini"]);
    assert!(!r.ok);
    assert!(r.stderr.contains("unknown source `gemini`"), "{}", r.stderr);
    let r = f.run(&["sources", "--enable", "codex", "--disable", "codex"]);
    assert!(!r.ok);
}

#[test]
fn ingest_then_incremental_then_full() {
    let f = Fixture::new();
    let first = f.stdout(&["ingest"]);
    // Upserts count merges too (msg_01 is in two files), so their number
    // depends on file order; `sources_lists_and_toggles` checks the stored events.
    assert!(first.contains(" event(s) added or updated"), "{first}");
    let again = f.stdout(&["ingest"]);
    assert!(again.contains("0 event(s) added or updated"), "{again}");
    // Every file unchanged on the second run.
    let claude = again.lines().find(|l| l.contains("Claude Code")).unwrap();
    let cols: Vec<_> = claude.split_whitespace().collect();
    assert_eq!(cols[2..5], ["3", "0", "3"], "{again}");
    let full = f.stdout(&["ingest", "--full"]);
    let claude = full.lines().find(|l| l.contains("Claude Code")).unwrap();
    let cols: Vec<_> = claude.split_whitespace().collect();
    assert_eq!(cols[2..5], ["3", "3", "0"], "{full}");
}

#[test]
fn sources_lists_and_toggles() {
    let f = Fixture::new();
    let out = f.stdout(&["sources"]);
    let row = |out: &str, id: &str| -> Vec<String> {
        let line = out
            .lines()
            .find(|l| l.trim_start().starts_with(&format!("{id} ")))
            .unwrap_or_else(|| panic!("no {id} row in:\n{out}"))
            .to_string();
        line.split_whitespace().map(String::from).collect()
    };
    // ID, name (two words), status, roots, files, events, oldest, newest.
    assert_eq!(
        row(&out, "claude")[..7],
        ["claude", "Claude", "Code", "enabled", "1", "3", "7"]
    );
    assert_eq!(
        row(&out, "codex")[..6],
        ["codex", "Codex", "enabled", "2", "2", "5"]
    );
    assert_eq!(
        row(&out, "antigravity")[..8],
        [
            "antigravity",
            "Antigravity",
            "enabled",
            "1",
            "1",
            "2",
            "2026-11-02",
            "15:00"
        ]
    );

    let out = f.stdout(&["sources", "--disable", "codex"]);
    assert!(out.starts_with("Disabled Codex (codex)\n"), "{out}");
    assert_eq!(row(&out, "codex")[2], "disabled");
    // A disabled source is left out of the summary.
    let summary = f.stdout(&["summary"]);
    assert!(!summary.contains("gpt-5-codex"), "{summary}");
    let out = f.stdout(&["sources", "--enable", "codex", "--no-ingest"]);
    assert_eq!(row(&out, "codex")[2], "enabled");
}

#[test]
fn tokscale_writes_a_consistent_payload() {
    let f = Fixture::new();
    let out = f.stdout(&["tokscale"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let days = v["contributions"].as_array().unwrap();
    assert!(!days.is_empty());
    // No tokscale device.json in the temp home: AgentBar's machine id.
    assert!(v["device"]["id"].as_str().is_some_and(|id| !id.is_empty()));
    assert!(
        v["meta"]["version"]
            .as_str()
            .unwrap()
            .starts_with("agentbar-")
    );
    let day_tokens: u64 = days
        .iter()
        .map(|d| d["totals"]["tokens"].as_u64().unwrap())
        .sum();
    assert_eq!(v["summary"]["totalTokens"].as_u64().unwrap(), day_tokens);
    for d in days {
        let rows: u64 = d["clients"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                ["input", "output", "cacheRead", "cacheWrite", "reasoning"]
                    .iter()
                    .map(|k| c["tokens"][k].as_u64().unwrap())
                    .sum::<u64>()
            })
            .sum();
        assert_eq!(rows, d["totals"]["tokens"].as_u64().unwrap(), "{d}");
    }

    // --out writes the same JSON to a file; --device-id overrides.
    let path = f.home.path().join("payload.json");
    let r = f.run(&[
        "tokscale",
        "--no-ingest",
        "--device-id",
        "my-mac",
        "--out",
        path.to_str().unwrap(),
    ]);
    assert!(r.ok, "{}", r.stderr);
    assert!(r.stdout.is_empty());
    assert!(r.stderr.contains("Nothing was sent"), "{}", r.stderr);
    let file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(file["device"]["id"], "my-mac");
    assert_eq!(file["contributions"], v["contributions"]);
    assert!(!f.run(&["tokscale", "--device-id", "bad id"]).ok);
}
