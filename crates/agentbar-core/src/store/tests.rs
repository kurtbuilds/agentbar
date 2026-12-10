use super::*;

fn ev(key: &str, ts: i64, tokens: TokenBreakdown) -> EventRecord {
    EventRecord {
        event: UsageEvent {
            source: SourceKind::Claude,
            dedup_key: key.into(),
            ts_ms: ts,
            model: "claude-sonnet-4-5".into(),
            session_id: None,
            cwd: None,
            tokens,
        },
        project: None,
    }
}

fn tb(input: u64, output: u64, cache_read: u64) -> TokenBreakdown {
    TokenBreakdown {
        input,
        output,
        cache_read,
        ..Default::default()
    }
}

#[test]
fn migrates_and_seeds_sources() {
    let s = Store::open_in_memory().unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    let rows = s.sources().unwrap();
    assert_eq!(
        rows.iter().map(|r| r.kind).collect::<Vec<_>>(),
        SourceKind::ALL.to_vec()
    );
    assert!(rows.iter().all(|r| r.enabled && r.detected_at.is_none()));
    assert_eq!(rows[0].display_name, "Claude Code");
}

#[test]
fn reopen_file_db_is_idempotent_and_uses_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/dir/agentbar.sqlite");
    {
        let s = Store::open(&path).unwrap();
        s.set_source_enabled(SourceKind::Codex, false).unwrap();
        s.rename_source(SourceKind::Claude, "Work Claude").unwrap();
        s.upsert_events(&[ev("a", 1, tb(1, 1, 1))]).unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.path(), Some(path.as_path()));
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    let mode: String = s
        .conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    // Seeding again does not clobber user choices.
    assert!(!s.is_enabled(SourceKind::Codex).unwrap());
    assert_eq!(
        s.source(SourceKind::Claude).unwrap().display_name,
        "Work Claude"
    );
    assert_eq!(s.event_count(None).unwrap(), 1);
}

#[test]
fn rejects_newer_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    Store::open(&path)
        .unwrap()
        .set_meta("schema_version", "999")
        .unwrap();
    match Store::open(&path) {
        Err(StoreError::SchemaTooNew { found: 999, .. }) => {}
        other => panic!("expected SchemaTooNew, got {other:?}"),
    }
}

#[test]
fn upsert_merges_fieldwise_max_and_min_ts() {
    let s = Store::open_in_memory().unwrap();
    assert_eq!(s.upsert_events(&[ev("k", 2000, tb(10, 1, 0))]).unwrap(), 1);
    // Partial streaming record, later final record with bigger output, both in one batch.
    let n = s
        .upsert_events(&[ev("k", 1000, tb(3, 50, 0)), ev("k", 3000, tb(0, 0, 7))])
        .unwrap();
    assert_eq!(n, 2);
    let got = s.get_event(SourceKind::Claude, "k").unwrap().unwrap();
    assert_eq!(got.ts_ms, 1000);
    assert_eq!(got.tokens, tb(10, 50, 7));
    assert_eq!(s.event_count(Some(SourceKind::Claude)).unwrap(), 1);
    // Re-emitting an already-covered event is a no-op.
    assert_eq!(s.upsert_events(&[ev("k", 5000, tb(1, 1, 1))]).unwrap(), 0);
}

#[test]
fn upsert_keeps_non_null_metadata() {
    let s = Store::open_in_memory().unwrap();
    let mut a = ev("k", 1, tb(1, 0, 0));
    a.event.session_id = Some("s1".into());
    s.upsert_events(&[a]).unwrap();

    let mut b = ev("k", 1, tb(1, 0, 0));
    b.event.cwd = Some("/w/p".into());
    b.project = Some("/w".into());
    b.event.session_id = Some("other".into());
    assert_eq!(s.upsert_events(&[b]).unwrap(), 1);

    let c = ev("k", 1, tb(1, 0, 0)); // all-null metadata must not erase
    assert_eq!(s.upsert_events(&[c]).unwrap(), 0);

    let got = s.get_event(SourceKind::Claude, "k").unwrap().unwrap();
    assert_eq!(got.session_id.as_deref(), Some("s1"));
    assert_eq!(got.cwd.as_deref(), Some("/w/p"));
    assert_eq!(got.project.as_deref(), Some("/w"));
}

#[test]
fn token_growth_resets_cost_for_repricing() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events(&[ev("k", 1, tb(1, 1, 0))]).unwrap();
    s.conn
        .execute(
            "UPDATE usage_event SET cost_usd = 1.5, price_version = 3",
            [],
        )
        .unwrap();
    // Earlier ts but same tokens: cost is kept.
    s.upsert_events(&[ev("k", 0, tb(1, 1, 0))]).unwrap();
    let got = s.get_event(SourceKind::Claude, "k").unwrap().unwrap();
    assert_eq!(
        (got.ts_ms, got.cost_usd, got.price_version),
        (0, Some(1.5), Some(3))
    );
    // More tokens: cost must be recomputed.
    s.upsert_events(&[ev("k", 0, tb(1, 2, 0))]).unwrap();
    let got = s.get_event(SourceKind::Claude, "k").unwrap().unwrap();
    assert_eq!((got.cost_usd, got.price_version), (None, None));
}

#[test]
fn same_key_different_sources_are_distinct() {
    let s = Store::open_in_memory().unwrap();
    let a = ev("k", 1, tb(1, 0, 0));
    let mut b = a.clone();
    b.event.source = SourceKind::Codex;
    s.upsert_events(&[a, b]).unwrap();
    assert_eq!(s.event_count(None).unwrap(), 2);
    assert_eq!(s.event_count(Some(SourceKind::Codex)).unwrap(), 1);
}

#[test]
fn huge_token_counts_saturate() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events(&[ev("k", 1, tb(u64::MAX, 0, 0))]).unwrap();
    let got = s.get_event(SourceKind::Claude, "k").unwrap().unwrap();
    assert_eq!(got.tokens.input, i64::MAX as u64);
}

#[test]
fn source_flags_and_detection() {
    let s = Store::open_in_memory().unwrap();
    s.set_source_enabled(SourceKind::Antigravity, false)
        .unwrap();
    assert_eq!(
        s.enabled_sources().unwrap(),
        vec![SourceKind::Claude, SourceKind::Codex]
    );
    assert!(s.mark_detected(SourceKind::Codex, 100).unwrap());
    assert!(!s.mark_detected(SourceKind::Codex, 200).unwrap());
    assert_eq!(s.source(SourceKind::Codex).unwrap().detected_at, Some(100));
    s.rename_source(SourceKind::Codex, "  ").unwrap();
    assert_eq!(s.source(SourceKind::Codex).unwrap().display_name, "Codex");
}

#[test]
fn delete_source_data_only_touches_that_source() {
    let s = Store::open_in_memory().unwrap();
    let a = ev("a", 1, tb(1, 0, 0));
    let mut b = ev("b", 5, tb(1, 0, 0));
    b.event.source = SourceKind::Codex;
    s.upsert_events(&[a, b]).unwrap();
    s.conn
        .execute(
            "INSERT INTO file_cursor (path, source_id, parser_version) VALUES ('/x', 'claude', 1), ('/y', 'codex', 1)",
            [],
        )
        .unwrap();
    assert_eq!(s.delete_source_data(SourceKind::Claude).unwrap(), 1);
    assert_eq!(s.event_count(None).unwrap(), 1);
    let cursors: i64 = s
        .conn
        .query_row("SELECT COUNT(*) FROM file_cursor", [], |r| r.get(0))
        .unwrap();
    assert_eq!(cursors, 1);
    assert_eq!(s.event_ts_bounds(SourceKind::Claude).unwrap(), None);
    assert_eq!(s.event_ts_bounds(SourceKind::Codex).unwrap(), Some((5, 5)));
    // The source row itself survives.
    assert_eq!(s.sources().unwrap().len(), 3);
}

#[test]
fn settings_and_meta_roundtrip() {
    let s = Store::open_in_memory().unwrap();
    assert_eq!(s.setting("rollover_hour").unwrap(), None);
    s.set_setting("rollover_hour", "4").unwrap();
    s.set_setting("rollover_hour", "5").unwrap();
    assert_eq!(s.setting("rollover_hour").unwrap().as_deref(), Some("5"));
    s.delete_setting("rollover_hour").unwrap();
    assert_eq!(s.setting("rollover_hour").unwrap(), None);
    s.set_meta("last_ingest", "123").unwrap();
    assert_eq!(s.meta("last_ingest").unwrap().as_deref(), Some("123"));
}
