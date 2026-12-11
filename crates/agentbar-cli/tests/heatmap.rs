//! `agentbar heatmap` on the fixtures (UTC, fixed `--now`).

mod common;

use common::{Fixture, assert_golden};

const NOW: &str = "2026-11-05T12:00:00Z";

#[test]
fn year_grid() {
    let f = Fixture::new();
    f.stdout(&["ingest"]);
    let out = f.stdout(&["--no-ingest", "--now", NOW, "heatmap", "--year", "2026"]);
    assert_golden("heatmap-2026.txt", &out);
    let tokens = f.stdout(&[
        "--no-ingest",
        "--now",
        NOW,
        "heatmap",
        "--metric",
        "tokens",
        "--source",
        "claude",
    ]);
    assert_golden("heatmap-tokens-claude.txt", &tokens);
}

#[test]
fn json_cells() {
    let f = Fixture::new();
    f.stdout(&["ingest"]);
    let out = f.stdout(&[
        "--no-ingest",
        "--now",
        NOW,
        "heatmap",
        "--year",
        "2026",
        "--json",
    ]);
    let cells: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(cells.len(), 365);
    let levels: Vec<(String, u64)> = cells
        .iter()
        .filter(|c| c["level"].as_u64().unwrap() > 0)
        .map(|c| {
            (
                c["day"].as_str().unwrap().to_string(),
                c["level"].as_u64().unwrap(),
            )
        })
        .collect();
    let want = [
        ("2026-11-01", 2),
        ("2026-11-02", 2),
        ("2026-11-03", 2),
        ("2026-11-04", 4),
    ];
    assert_eq!(
        levels,
        want.map(|(d, l)| (d.to_string(), l)).to_vec(),
        "{out}"
    );
}
