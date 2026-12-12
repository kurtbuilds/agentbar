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
        parser_version: 1,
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
        .conn()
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
    s.conn()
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
    s.conn()
        .execute(
            "INSERT INTO file_cursor (path, source_id, parser_version) VALUES ('/x', 'claude', 1), ('/y', 'codex', 1)",
            [],
        )
        .unwrap();
    assert_eq!(s.delete_source_data(SourceKind::Claude).unwrap(), 1);
    assert_eq!(s.event_count(None).unwrap(), 1);
    let cursors: i64 = s
        .conn()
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

// ---- merge semantics -----------------------------------------------------

fn cw(w5: u64, w1: u64) -> TokenBreakdown {
    TokenBreakdown {
        cache_write_5m: w5,
        cache_write_1h: w1,
        ..Default::default()
    }
}

fn versioned(key: &str, ts: i64, tokens: TokenBreakdown, version: u32) -> EventRecord {
    EventRecord {
        parser_version: version,
        ..ev(key, ts, tokens)
    }
}

#[test]
fn merge_tokens_cache_write_split_rule() {
    // Total-only copy (500 in 5m) + split copy (200 + 300): not 500 + 300.
    assert_eq!(merge_tokens(&cw(500, 0), &cw(200, 300)), cw(200, 300));
    assert_eq!(merge_tokens(&cw(200, 300), &cw(500, 0)), cw(200, 300));
    // A partial split copy and a larger total-only copy: total wins, 1h kept.
    assert_eq!(merge_tokens(&cw(100, 100), &cw(500, 0)), cw(400, 100));
    // Two split copies (streaming growth): field-wise max of the parts.
    assert_eq!(merge_tokens(&cw(100, 300), &cw(200, 300)), cw(200, 300));
    // No split anywhere: plain max.
    assert_eq!(merge_tokens(&cw(500, 0), &cw(700, 0)), cw(700, 0));
    // Identical copies are a fixed point.
    assert_eq!(merge_tokens(&cw(200, 300), &cw(200, 300)), cw(200, 300));
    // Other fields are plain field-wise max.
    let a = TokenBreakdown {
        input: 10,
        output: 1,
        reasoning: 5,
        cache_read: 3,
        ..cw(0, 0)
    };
    let b = TokenBreakdown {
        input: 2,
        output: 9,
        reasoning: 4,
        cache_read: 7,
        ..cw(0, 0)
    };
    assert_eq!(merge_tokens(&a, &b), a.merge_max(&b));
    // Saturates instead of overflowing.
    assert_eq!(
        merge_tokens(&cw(u64::MAX, 1), &cw(0, 0)),
        cw(u64::MAX - 1, 1)
    );
}

#[test]
fn store_merge_applies_the_split_rule() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events(&[ev("k", 1, cw(500, 0))]).unwrap();
    s.upsert_events(&[ev("k", 1, cw(200, 300))]).unwrap();
    let got = s.get_event(SourceKind::Claude, "k").unwrap().unwrap();
    assert_eq!(got.tokens, cw(200, 300));
    // And the other order.
    s.upsert_events(&[ev("j", 1, cw(200, 300)), ev("j", 1, cw(500, 0))])
        .unwrap();
    let got = s.get_event(SourceKind::Claude, "j").unwrap().unwrap();
    assert_eq!(got.tokens, cw(200, 300));
}

#[test]
fn newer_parser_version_replaces_the_row() {
    let s = Store::open_in_memory().unwrap();
    let mut old = versioned("k", 1000, tb(500, 0, 0), 1);
    old.event.model = "wrong-model".into();
    old.event.session_id = Some("s-old".into());
    old.event.cwd = Some("/old".into());
    old.project = Some("/old".into());
    s.upsert_events(&[old.clone()]).unwrap();
    s.exec(
        "UPDATE usage_event SET cost_usd = 9.0, price_version = 3",
        [],
    )
    .unwrap();

    // Same version: a smaller value cannot lower the stored one.
    s.upsert_events(&[versioned("k", 1000, tb(5, 0, 0), 1)])
        .unwrap();
    assert_eq!(
        s.get_event(SourceKind::Claude, "k")
            .unwrap()
            .unwrap()
            .tokens
            .input,
        500
    );

    // A fixed parser: every field is replaced, even downwards / later ts.
    let mut new = versioned("k", 2000, tb(5, 0, 0), 2);
    new.event.session_id = Some("s-new".into());
    assert_eq!(s.upsert_events(&[new]).unwrap(), 1);
    let got = s.get_event(SourceKind::Claude, "k").unwrap().unwrap();
    assert_eq!(got.tokens, tb(5, 0, 0));
    assert_eq!(got.model, "claude-sonnet-4-5");
    assert_eq!(got.ts_ms, 2000);
    assert_eq!(got.session_id.as_deref(), Some("s-new"));
    assert_eq!((got.cwd, got.project), (None, None));
    assert_eq!((got.cost_usd, got.price_version), (None, None));
    assert_eq!(got.parser_version, 2);

    // An older parser is ignored entirely.
    assert_eq!(
        s.upsert_events(&[versioned("k", 1, tb(900, 0, 0), 1)])
            .unwrap(),
        0
    );
    let got = s.get_event(SourceKind::Claude, "k").unwrap().unwrap();
    assert_eq!((got.tokens.input, got.ts_ms), (5, 2000));
}

#[test]
fn legacy_rows_are_version_zero_and_get_replaced() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events(&[versioned("k", 1, tb(500, 0, 0), 0)])
        .unwrap();
    s.upsert_events(&[versioned("k", 1, tb(5, 0, 0), 1)])
        .unwrap();
    assert_eq!(
        s.get_event(SourceKind::Claude, "k")
            .unwrap()
            .unwrap()
            .tokens
            .input,
        5
    );
}

#[test]
fn equal_version_metadata_prefers_non_null_then_earliest() {
    let s = Store::open_in_memory().unwrap();
    let mut late = ev("k", 2000, tb(1, 0, 0));
    late.event.session_id = Some("late".into());
    late.event.cwd = Some("/late".into());
    late.project = Some("/late-p".into());
    late.event.model = "late-model".into();
    s.upsert_events(&[late]).unwrap();

    // An earlier sighting with metadata wins over the later one…
    let mut early = ev("k", 1000, tb(1, 0, 0));
    early.event.session_id = Some("early".into());
    early.event.cwd = Some("/early".into());
    early.project = Some("/early-p".into());
    early.event.model = "early-model".into();
    s.upsert_events(&[early]).unwrap();
    // …but an even earlier one without metadata does not erase it.
    let mut earliest = ev("k", 500, tb(1, 0, 0));
    earliest.event.model = String::new();
    s.upsert_events(&[earliest]).unwrap();
    // A later sighting changes nothing but can fill gaps (none left here).
    let mut later = ev("k", 3000, tb(1, 0, 0));
    later.event.session_id = Some("later".into());
    assert_eq!(s.upsert_events(&[later]).unwrap(), 0);

    let got = s.get_event(SourceKind::Claude, "k").unwrap().unwrap();
    assert_eq!(got.ts_ms, 500);
    assert_eq!(got.session_id.as_deref(), Some("early"));
    assert_eq!(got.cwd.as_deref(), Some("/early"));
    assert_eq!(got.project.as_deref(), Some("/early-p"));
    assert_eq!(got.model, "early-model");
}

#[test]
fn commit_file_prices_rows_in_the_same_transaction() {
    let s = Store::open_in_memory().unwrap();
    let p = crate::Pricing::bundled();
    let cursor = FileCursor {
        path: "/f".into(),
        source: SourceKind::Claude,
        size: 1,
        mtime_ns: 1,
        inode: 1,
        byte_offset: 0,
        parser_version: 1,
        state: Vec::new(),
        companion_mtime_ns: None,
        prefix_hash: None,
    };
    let mut known = ev("a", 1, tb(1_000_000, 0, 0));
    known.event.model = "claude-sonnet-4-6".into();
    let mut unknown = ev("b", 1, tb(1, 0, 0));
    unknown.event.model = "mystery".into();
    s.commit_file(&[known, unknown], &cursor, None, &p).unwrap();
    let a = s.get_event(SourceKind::Claude, "a").unwrap().unwrap();
    assert!(a.cost_usd.unwrap() > 0.0);
    assert_eq!(a.price_version, Some(p.version()));
    let b = s.get_event(SourceKind::Claude, "b").unwrap().unwrap();
    assert_eq!((b.cost_usd, b.price_version), (None, Some(p.version())));
    // Nothing left for the pricing pass.
    assert_eq!(s.reprice(&p).unwrap(), 0);
    // A merge that grows tokens is repriced at commit too.
    let mut grown = ev("a", 1, tb(2_000_000, 0, 0));
    grown.event.model = "claude-sonnet-4-6".into();
    s.commit_file(&[grown], &cursor, None, &p).unwrap();
    let a2 = s.get_event(SourceKind::Claude, "a").unwrap().unwrap();
    assert!((a2.cost_usd.unwrap() - 2.0 * a.cost_usd.unwrap()).abs() < 1e-9);
}

// ---- schema ----------------------------------------------------------------

fn query_plan(s: &Store, sql: &str) -> String {
    let mut stmt = s
        .conn()
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap();
    stmt.query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn queries_use_the_indexes() {
    let s = Store::open_in_memory().unwrap();
    let plan = query_plan(
        &s,
        "SELECT ts_utc / 900000 AS b, TOTAL(input), TOTAL(cost_usd) FROM usage_event
         WHERE source_id IN ('claude') AND ts_utc >= 0 AND ts_utc < 10 GROUP BY b",
    );
    assert!(
        plan.contains("COVERING INDEX usage_event_source_ts"),
        "{plan}"
    );
    let plan = query_plan(
        &s,
        "SELECT rowid FROM usage_event WHERE price_version IS NULL",
    );
    assert!(plan.contains("usage_event_unpriced"), "{plan}");
}

#[test]
fn migrates_a_v1_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v1.sqlite");
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(migrations::MIGRATIONS[0]).unwrap();
        c.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO meta VALUES ('schema_version', '1');
             INSERT INTO usage_event (source_id, dedup_key, ts_utc, model, input, output,
                reasoning, cache_read, cache_write_5m, cache_write_1h)
             VALUES ('claude', 'k', 1, 'm', 500, 0, 0, 0, 0, 0);",
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    let got = s.get_event(SourceKind::Claude, "k").unwrap().unwrap();
    assert_eq!(got.parser_version, 0);
    // Existing rows were ingested here; their log is unknown.
    assert_eq!(got.origin_machine.as_deref(), Some(s.machine_id()));
    assert_eq!(got.origin_file, None);
    // ...and are uploaded on the first sync.
    let pending = s.rollup_pending().unwrap();
    assert_eq!(pending.len(), 1);
    assert!(!pending[0].delete);
    // Any versioned parser replaces legacy rows.
    s.upsert_events(&[versioned("k", 1, tb(5, 0, 0), 1)])
        .unwrap();
    assert_eq!(
        s.get_event(SourceKind::Claude, "k")
            .unwrap()
            .unwrap()
            .tokens
            .input,
        5
    );
}

#[test]
fn concurrent_opens_of_a_fresh_db_migrate_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fresh.sqlite");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let (path, barrier) = (path.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                Store::open(&path).map(|s| s.schema_version().unwrap())
            })
        })
        .collect();
    for h in handles {
        assert_eq!(h.join().unwrap().unwrap(), SCHEMA_VERSION);
    }
}

// ---- active price table ------------------------------------------------------

#[test]
fn active_price_table_roundtrips() {
    let s = Store::open_in_memory().unwrap();
    assert!(s.active_pricing().unwrap().is_none());
    assert_eq!(s.active_price_version().unwrap(), None);
    let bundled = crate::Pricing::bundled();
    let p = s.active_pricing_or_seed(crate::Pricing::bundled).unwrap();
    assert_eq!(p.version(), bundled.version());
    let loaded = s.active_pricing().unwrap().unwrap();
    assert_eq!(loaded.version(), bundled.version());
    assert_eq!(loaded.models(), bundled.models());
    assert_eq!(s.active_price_version().unwrap(), Some(bundled.version()));
}

// ---- reader ------------------------------------------------------------------

#[test]
fn reader_queries_do_not_wait_for_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path().join("db.sqlite")).unwrap();
    s.upsert_events(&[ev("a", 1_700_000_000_000, tb(1, 0, 0))])
        .unwrap();
    let reader = s.reader().unwrap();
    // The writer holds the write lock with uncommitted changes.
    s.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
    s.exec(
        "INSERT INTO usage_event (source_id, dedup_key, ts_utc, model, input, output,
            reasoning, cache_read, cache_write_5m, cache_write_1h)
         VALUES ('claude', 'c', 1700000000000, 'm', 1, 0, 0, 0, 0, 0)",
        [],
    )
    .unwrap();
    let t = std::time::Instant::now();
    let r2 = reader.clone();
    let n = std::thread::spawn(move || {
        r2.totals(&[SourceKind::Claude], i64::MIN, i64::MAX)
            .unwrap()
            .events
    })
    .join()
    .unwrap();
    assert!(t.elapsed() < std::time::Duration::from_secs(2));
    assert_eq!(n, 1, "readers see the last committed state");
    s.conn().execute_batch("COMMIT").unwrap();
    assert_eq!(
        reader
            .totals(&[SourceKind::Claude], i64::MIN, i64::MAX)
            .unwrap()
            .events,
        2
    );
    // Readers cannot write.
    use super::queries::sealed::WithConn;
    assert!(
        reader
            .with_conn(|c| Ok(c.execute("DELETE FROM usage_event", [])?))
            .is_err()
    );
}

#[test]
fn absurd_stored_values_do_not_break_queries() {
    let s = Store::open_in_memory().unwrap();
    for (i, ts) in [i64::MIN, -1, 0, i64::MAX].into_iter().enumerate() {
        s.exec(
            "INSERT INTO usage_event (source_id, dedup_key, ts_utc, model, input, output,
                reasoning, cache_read, cache_write_5m, cache_write_1h)
             VALUES ('claude', ?1, ?2, 'm', ?3, ?3, ?3, ?3, ?3, ?3)",
            rusqlite::params![format!("k{i}"), ts, i64::MAX],
        )
        .unwrap();
    }
    let r = s.reader().unwrap();
    let all = r.totals(&SourceKind::ALL, i64::MIN, i64::MAX).unwrap();
    // The open-ended range is [i64::MIN, i64::MAX): the i64::MAX row is out.
    assert_eq!(all.events, 3);
    assert_eq!(all.tokens.input, u64::MAX, "sums saturate");
    assert_eq!(all.unpriced_tokens, u64::MAX);
    assert_eq!(
        r.buckets(&SourceKind::ALL, i64::MIN, i64::MAX)
            .unwrap()
            .len(),
        2, // -1 and 0 share bucket 0 (truncating division); harmless
    );
    // Every aggregation survives (no panic, no error).
    use crate::query::{Filter, Metric};
    let b = crate::DayBoundary::new(chrono_tz::UTC, 4);
    let f = Filter::default();
    let now = 1_796_000_000_000;
    crate::aggregate::summary(&r, &f, &b, now).unwrap();
    crate::aggregate::daily(&r, &f, &b, now).unwrap();
    crate::aggregate::weekly(&r, &f, &b, now).unwrap();
    crate::aggregate::weekday_avg(&r, &f, &b, now, Metric::Tokens).unwrap();
    crate::aggregate::heatmap(&r, &f, &b, now, Metric::Tokens).unwrap();
    crate::aggregate::projects(&r, &f, &b, Metric::Cost).unwrap();
    crate::aggregate::by_model(&r, &f, &b).unwrap();
    crate::gauge::gauge(&r, &f, &b, now, Metric::Cost).unwrap();
}

#[test]
fn machine_id_is_a_uuid_created_once_per_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.sqlite");
    let id = Store::open(&path).unwrap().machine_id().to_string();
    let parts: Vec<&str> = id.split('-').collect();
    assert_eq!(
        parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
        [8, 4, 4, 4, 12]
    );
    assert!(id.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
    assert!(!id.chars().any(|c| c.is_ascii_uppercase()));
    assert!(parts[2].starts_with('4'), "version 4: {id}");
    assert!(
        matches!(&parts[3][..1], "8" | "9" | "a" | "b"),
        "variant: {id}"
    );
    let reopened = Store::open(&path).unwrap();
    assert_eq!(reopened.machine_id(), id);
    assert_eq!(
        reopened.setting(MACHINE_ID_KEY).unwrap().as_deref(),
        Some(&*id)
    );
    assert_ne!(Store::open_in_memory().unwrap().machine_id(), id);
}

fn origin(machine: &str, file: Option<&str>) -> Origin {
    Origin {
        machine: Some(machine.into()),
        file: file.map(Into::into),
    }
}

#[test]
fn provenance_merges_to_the_smallest_machine_and_first_file() {
    let s = Store::open_in_memory().unwrap();
    let e = [ev("a", 1, tb(5, 0, 0))];
    let get = || s.get_event(SourceKind::Claude, "a").unwrap().unwrap();
    assert_eq!(s.upsert_events_from(&e, &origin("m-b", None)).unwrap(), 1);
    assert_eq!(get().origin_machine.as_deref(), Some("m-b"));
    assert_eq!(get().origin_file, None);
    // A larger id does not take the row; nothing changes.
    assert_eq!(s.upsert_events_from(&e, &origin("m-c", None)).unwrap(), 0);
    // A smaller id takes it even though the tokens are unchanged; a local
    // file fills the empty origin file.
    let n = s
        .upsert_events_from(&e, &origin("m-a", Some("f1")))
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(get().origin_machine.as_deref(), Some("m-a"));
    assert_eq!(get().origin_file.as_deref(), Some("f1"));
    assert!(get().price_version.is_none());
    // The first file is kept; a newer parser replacing the values does not
    // change the provenance.
    let mut newer = ev("a", 1, tb(3, 0, 0));
    newer.parser_version = 2;
    s.upsert_events_from(&[newer], &origin("m-b", Some("f2")))
        .unwrap();
    assert_eq!(get().tokens.input, 3);
    assert_eq!(get().origin_machine.as_deref(), Some("m-a"));
    assert_eq!(get().origin_file.as_deref(), Some("f1"));
    // No claimed machine leaves the owner alone.
    let none = Origin::default();
    assert_eq!(
        s.upsert_events_from(&[ev("a", 1, tb(3, 0, 0))], &none)
            .unwrap(),
        0
    );
}

#[test]
fn upsert_events_claims_rows_for_this_machine() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events(&[ev("a", 1, tb(5, 0, 0))]).unwrap();
    let got = s.get_event(SourceKind::Claude, "a").unwrap().unwrap();
    assert_eq!(got.origin_machine.as_deref(), Some(s.machine_id()));
    assert_eq!(got.origin_file, None);
}

#[test]
fn delete_events_from_files_keeps_rows_of_other_files() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events_from(&[ev("a", 1, tb(1, 0, 0))], &origin("m", Some("f1")))
        .unwrap();
    s.upsert_events_from(&[ev("b", 1, tb(1, 0, 0))], &origin("m", Some("f2")))
        .unwrap();
    s.upsert_events_from(&[ev("c", 1, tb(1, 0, 0))], &origin("m", None))
        .unwrap();
    let files = ["f1".to_string()].into_iter().collect();
    assert_eq!(
        s.delete_events_from_files(SourceKind::Claude, &files)
            .unwrap(),
        1
    );
    assert_eq!(
        s.delete_events_from_files(SourceKind::Codex, &files)
            .unwrap(),
        0
    );
    assert!(s.get_event(SourceKind::Claude, "a").unwrap().is_none());
    assert_eq!(s.event_count(None).unwrap(), 2);
}
