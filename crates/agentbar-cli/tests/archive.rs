//! End-to-end `agentbar archive` runs against a temp DB and a temp folder.

use agentbar_core::store::EventRecord;
use agentbar_core::{SourceKind, Store, TokenBreakdown, UsageEvent};
use std::path::Path;
use std::process::Command;

fn agentbar(db: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_agentbar"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn seed(db: &Path) -> String {
    let store = Store::open(db).unwrap();
    let ev = |key: &str, ts_ms: i64| EventRecord {
        event: UsageEvent {
            source: SourceKind::Claude,
            dedup_key: key.into(),
            ts_ms,
            model: "claude-sonnet-4-5".into(),
            session_id: None,
            cwd: None,
            tokens: TokenBreakdown {
                input: 10,
                ..Default::default()
            },
        },
        project: None,
        parser_version: 1,
    };
    // 2023-11-14 and 2023-12-15 (UTC).
    store
        .upsert_events(&[ev("a", 1_700_000_000_000), ev("b", 1_702_678_400_000)])
        .unwrap();
    store.machine_id().to_string()
}

#[test]
fn push_then_status() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("agentbar.sqlite");
    let dest = dir.path().join("AgentBar");
    let dest_arg = dest.to_str().unwrap();
    let id = seed(&db);

    let (ok, out, _) = agentbar(&db, &["archive", "status", "--dest", dest_arg]);
    assert!(ok);
    assert!(out.contains(&id), "{out}");
    assert!(out.contains("(available)"), "{out}");
    assert!(out.contains("Last push:    never"), "{out}");
    assert!(
        out.contains("Not pushed:   2023-11 .. 2023-12 (2)"),
        "{out}"
    );
    assert!(out.contains("Machines (0):"), "{out}");

    let (ok, out, err) = agentbar(&db, &["archive", "push", "--dest", dest_arg]);
    assert!(ok, "{err}");
    assert!(out.contains("Pushed 2 month(s), 2 row(s)"), "{out}");
    assert!(dest.join("archive.json").is_file());
    let machine = dest.join("machines").join(&id);
    assert!(machine.join("machine.json").is_file());
    assert!(machine.join("events-2023-11.sqlite").is_file());
    assert!(machine.join("events-2023-12.sqlite").is_file());

    let (ok, out, _) = agentbar(&db, &["archive", "push", "--dest", dest_arg]);
    assert!(ok);
    assert!(out.contains("Nothing to push"), "{out}");

    let (ok, out, _) = agentbar(&db, &["archive", "status", "--dest", dest_arg]);
    assert!(ok);
    assert!(out.contains("Not pushed:   none"), "{out}");
    assert!(out.contains("Machines (1):"), "{out}");
    assert!(out.contains("months: 2023-11 .. 2023-12 (2)"), "{out}");
    assert!(out.contains("[this Mac]"), "{out}");
}

#[test]
fn pull_restores_into_an_empty_database() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.sqlite");
    let new = dir.path().join("new.sqlite");
    let dest = dir.path().join("AgentBar");
    let dest_arg = dest.to_str().unwrap();
    seed(&old);
    assert!(agentbar(&old, &["archive", "push", "--dest", dest_arg]).0);

    let (ok, out, err) = agentbar(&new, &["archive", "pull", "--dest", dest_arg]);
    assert!(ok, "{err}");
    assert!(out.contains("Imported 2 of 2 snapshot(s)"), "{out}");
    assert!(out.contains("2 event(s) added"), "{out}");
    assert_eq!(Store::open(&new).unwrap().event_count(None).unwrap(), 2);

    let (ok, out, _) = agentbar(&new, &["archive", "pull", "--dest", dest_arg]);
    assert!(ok);
    assert!(out.contains("Imported 0 of 2 snapshot(s)"), "{out}");
    assert!(out.contains("(2 unchanged), 0 event(s)"), "{out}");
    let (_, out, _) = agentbar(&new, &["archive", "status", "--dest", dest_arg]);
    assert!(out.contains("Last pull:    2"), "{out}");
    assert!(out.contains("Local events: 2"), "{out}");
}

#[test]
fn push_to_an_unavailable_destination_fails() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("agentbar.sqlite");
    seed(&db);
    let dest = dir.path().join("missing/AgentBar");
    let dest_arg = dest.to_str().unwrap();
    let (ok, _, err) = agentbar(&db, &["archive", "push", "--dest", dest_arg]);
    assert!(!ok);
    assert!(err.contains("unavailable"), "{err}");
    let (ok, out, _) = agentbar(&db, &["archive", "status", "--dest", dest_arg]);
    assert!(ok);
    assert!(out.contains("(unavailable)"), "{out}");
    assert!(out.contains("Last error:"), "{out}");
}
