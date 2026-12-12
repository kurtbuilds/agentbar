//! Tests ported from tokscale (MIT) `sessions/antigravity_cli.rs`, adapted to
//! [`UsageEvent`] (no provider id; tokens are unsigned), plus read-only checks.

use super::*;
use crate::sources::protobuf::encode::varint_field as enc_varint;
use crate::sources::protobuf::encode::{fixed64_field as enc_fixed64, len_field as enc_len};
use rusqlite::params;

const HOUR_MS: i64 = 60 * 60 * 1_000;
const DAY_MS: i64 = 24 * HOUR_MS;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// A believable "just now" instant (an hour ago).
fn recent_epoch_seconds() -> i64 {
    chrono::Utc::now().timestamp() - 3_600
}

fn parse_file(path: &Path) -> Vec<UsageEvent> {
    AntigravityParser.parse(path, None).unwrap().events
}

/// One blob whose `chatModel.#9` is exactly `gen9`.
fn build_row_with_gen9(gen9: &[u8], response_id: &str) -> Vec<u8> {
    let usage = [
        enc_varint(2, 500),
        enc_varint(9, 300),
        enc_len(11, response_id.as_bytes()),
    ]
    .concat();
    let chat_model = [
        enc_len(4, &usage),
        enc_len(9, gen9),
        enc_len(19, b"gemini-3-flash-a"),
    ]
    .concat();
    enc_len(1, &chat_model)
}

fn ctx_with<'a>(
    models: &'a SessionModels,
    steps: &'a StepTimestamps,
    fallback: i64,
    anchor: Option<i64>,
) -> GenContext<'a> {
    GenContext {
        session_id: "s",
        cwd: None,
        session_timestamp: fallback,
        session_anchor: anchor,
        session_models: models,
        step_timestamps: steps,
        now_ms: now_ms(),
    }
}

fn gen9_timestamp(gen9: &[u8], session_fallback: i64) -> i64 {
    gen9_timestamp_anchored(gen9, session_fallback, Some(session_fallback))
}

fn gen9_timestamp_anchored(gen9: &[u8], fallback: i64, anchor: Option<i64>) -> i64 {
    let (models, steps) = (SessionModels::default(), StepTimestamps::default());
    let ctx = ctx_with(&models, &steps, fallback, anchor);
    parse_gen_metadata(
        &build_row_with_gen9(gen9, "resp"),
        &ctx,
        &mut HashSet::new(),
        None,
        0,
    )
    .expect("row parses")
    .ts_ms
}

/// Parse one row with no conversation-level attribution.
fn parse_isolated_row(blob: &[u8], session_timestamp: i64) -> Option<UsageEvent> {
    let (models, steps) = (SessionModels::default(), StepTimestamps::default());
    let ctx = ctx_with(&models, &steps, session_timestamp, Some(session_timestamp));
    parse_gen_metadata(blob, &ctx, &mut HashSet::new(), None, 0)
}

fn build_gen_metadata() -> Vec<u8> {
    build_row(Some("gemini-3-flash-a"), None, "resp-1")
}

fn build_gen_metadata_with_model(model: &str) -> Vec<u8> {
    build_row(Some(model), None, "resp-1")
}

/// One blob with either model field independently present or absent.
fn build_row(model: Option<&str>, display: Option<&str>, response_id: &str) -> Vec<u8> {
    let usage = [
        enc_varint(1, 1132), // model enum, not a count
        enc_varint(2, 500),
        enc_varint(5, 16000),
        enc_varint(9, 40),
        enc_varint(10, 300),
        enc_len(11, response_id.as_bytes()),
    ]
    .concat();
    let mut chat_model = enc_len(4, &usage);
    if let Some(model) = model {
        chat_model.extend(enc_len(19, model.as_bytes()));
    }
    if let Some(display) = display {
        chat_model.extend(enc_len(21, display.as_bytes()));
    }
    enc_len(1, &chat_model)
}

fn write_conversation(path: &Path, blobs: &[Vec<u8>]) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("CREATE TABLE gen_metadata (idx integer, data blob, size integer);")
        .unwrap();
    for (idx, blob) in blobs.iter().enumerate() {
        conn.execute(
            "INSERT INTO gen_metadata (idx, data, size) VALUES (?1, ?2, 0)",
            params![idx as i64, blob],
        )
        .unwrap();
    }
}

fn build_trajectory_meta() -> Vec<u8> {
    let workspace = enc_len(1, b"file:///Users/synthetic/My%20Project/");
    let created = [enc_varint(1, 1_781_502_653), enc_varint(2, 0)].concat();
    [enc_len(1, &workspace), enc_len(2, &created)].concat()
}

fn models_of(events: &[UsageEvent]) -> Vec<&str> {
    events.iter().map(|e| e.model.as_str()).collect()
}

// --- roots, discovery, read-only opening ----------------------------------

#[test]
fn roots_and_companions() {
    let env = Env {
        home: PathBuf::from("/h"),
        vars: HashMap::new(),
        ..Default::default()
    };
    assert_eq!(
        AntigravityParser.roots(&env),
        [
            PathBuf::from("/h/.gemini/antigravity-cli/conversations"),
            PathBuf::from("/h/.gemini/antigravity/conversations"),
        ]
    );
    let p = Path::new("/x/conv.db");
    assert_eq!(AntigravityParser.file_kind(p), FileKind::Rewritable);
    assert_eq!(
        AntigravityParser.companion_paths(p),
        [PathBuf::from("/x/conv.db-wal")]
    );
}

#[test]
fn discovers_only_db_files() {
    let dir = tempfile::tempdir().unwrap();
    write_conversation(&dir.path().join("a.db"), &[build_gen_metadata()]);
    std::fs::write(dir.path().join("a.db-wal"), b"").unwrap();
    std::fs::write(dir.path().join("notes.txt"), b"").unwrap();
    let files = AntigravityParser.discover_files(dir.path());
    assert_eq!(files, [dir.path().join("a.db")]);
}

/// Names, sizes and mtimes of everything in `dir`.
fn listing(dir: &Path) -> Vec<(std::ffi::OsString, u64, std::time::SystemTime)> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let m = e.as_ref().unwrap().metadata().unwrap();
            (e.unwrap().file_name(), m.len(), m.modified().unwrap())
        })
        .collect();
    v.sort();
    v
}

/// A WAL-mode database, as Antigravity writes it, closed cleanly (so no
/// `-wal` or `-shm` is left behind).
fn clean_wal_mode_conversation(path: &Path) {
    {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
    }
    write_conversation(path, &[build_gen_metadata()]);
}

#[test]
fn reading_creates_and_modifies_nothing() {
    // No WAL at all.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wal mode #1.db");
    clean_wal_mode_conversation(&path);
    let before = listing(dir.path());
    assert_eq!(before.len(), 1, "no -wal/-shm left behind by the writer");
    assert_eq!(parse_file(&path).len(), 1);
    assert_eq!(listing(dir.path()), before);

    // An empty WAL and no -shm (a cleanly checkpointed, still-open db).
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty-wal.db");
    clean_wal_mode_conversation(&path);
    std::fs::write(sibling(&path, "-wal"), b"").unwrap();
    let before = listing(dir.path());
    assert_eq!(before.len(), 2);
    assert_eq!(parse_file(&path).len(), 1);
    assert_eq!(listing(dir.path()), before);
}

#[test]
fn a_live_wal_without_shm_is_read_from_a_private_copy() {
    // A writer with uncheckpointed rows; its db and WAL are copied without
    // the -shm, as after a crash.
    let src = tempfile::tempdir().unwrap();
    let live = src.path().join("live.db");
    let writer = Connection::open(&live).unwrap();
    writer.pragma_update(None, "journal_mode", "wal").unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    writer
        .execute_batch("CREATE TABLE gen_metadata (idx integer, data blob, size integer);")
        .unwrap();
    for (i, id) in ["resp-1", "resp-2"].iter().enumerate() {
        writer
            .execute(
                "INSERT INTO gen_metadata VALUES (?1, ?2, 0)",
                params![i as i64, build_row(Some("gemini-3-flash-a"), None, id)],
            )
            .unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crashed.db");
    std::fs::copy(&live, &path).unwrap();
    std::fs::copy(sibling(&live, "-wal"), sibling(&path, "-wal")).unwrap();
    assert!(std::fs::metadata(sibling(&path, "-wal")).unwrap().len() > 0);

    let before = listing(dir.path());
    assert_eq!(before.len(), 2, "db and -wal, no -shm");
    let events = parse_file(&path);
    assert_eq!(listing(dir.path()), before, "no -shm created");
    let keys: Vec<_> = events.iter().map(|e| e.dedup_key.as_str()).collect();
    assert_eq!(keys, ["resp-1", "resp-2"], "WAL rows are read");
}

#[test]
fn reads_uncheckpointed_rows_from_a_live_wal_without_blocking_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.db");
    let writer = Connection::open(&path).unwrap();
    writer.pragma_update(None, "journal_mode", "wal").unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    writer
        .execute_batch("CREATE TABLE gen_metadata (idx integer, data blob, size integer);")
        .unwrap();
    writer
        .execute(
            "INSERT INTO gen_metadata VALUES (0, ?1, 0)",
            params![build_gen_metadata()],
        )
        .unwrap();
    assert!(
        std::fs::metadata(dir.path().join("live.db-wal"))
            .unwrap()
            .len()
            > 0
    );

    assert_eq!(parse_file(&path).len(), 1);
    // The writer can keep writing while (and after) we read.
    writer
        .execute(
            "INSERT INTO gen_metadata VALUES (1, ?1, 0)",
            params![build_row(Some("gemini-3-flash-a"), None, "resp-2")],
        )
        .unwrap();
    assert_eq!(parse_file(&path).len(), 2);
}

#[test]
fn unreadable_database_is_a_format_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("junk.db");
    std::fs::write(&path, b"this is not sqlite").unwrap();
    assert!(matches!(
        AntigravityParser.parse(&path, None),
        Err(ParseError::Format { .. })
    ));
    assert!(
        AntigravityParser
            .parse(Path::new("/nonexistent/x.db"), None)
            .is_err()
    );
}

#[test]
fn database_without_gen_metadata_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("other.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE t (x);")
        .unwrap();
    assert!(parse_file(&path).is_empty());
}

// --- tokens, model, workspace ----------------------------------------------

#[test]
fn parses_tokens_model_and_workspace_from_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session-test.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE gen_metadata (idx integer, data blob, size integer);
             CREATE TABLE trajectory_metadata_blob (id text, data blob);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data, size) VALUES (0, ?1, 0)",
            params![build_gen_metadata()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
            params![build_trajectory_meta()],
        )
        .unwrap();
    }
    let events = parse_file(&path);
    assert_eq!(events.len(), 1);
    let e = &events[0];
    assert_eq!(e.source, SourceKind::Antigravity);
    // `gemini-3-flash-a` is the legacy responseModel of the High tier.
    assert_eq!(e.model, "gemini-3.5-flash-high");
    assert_eq!(e.session_id.as_deref(), Some("session-test"));
    assert_eq!(
        e.tokens,
        TokenBreakdown {
            input: 500,
            output: 300,
            reasoning: 40,
            cache_read: 16000,
            cache_write_5m: 0,
            cache_write_1h: 0,
        }
    );
    assert_eq!(e.dedup_key, "resp-1");
    assert_eq!(e.ts_ms, 1_781_502_653_000);
    assert_eq!(e.cwd.as_deref(), Some("/Users/synthetic/My Project"));
}

#[test]
fn overlarge_varint_token_counts_are_skipped() {
    // tokscale saturates these; we reject the row and count it as skipped,
    // since a `u64::MAX` count would poison every sum (and can't be bound to
    // a SQLite INTEGER).
    let row = |counts: &[(u64, u64)], id: &str| {
        let mut usage = enc_varint(1, 1132);
        for &(f, v) in counts {
            usage.extend(enc_varint(f, v));
        }
        usage.extend(enc_len(11, id.as_bytes()));
        let chat_model = [enc_len(4, &usage), enc_len(19, b"gemini-3-flash-a")].concat();
        enc_len(1, &chat_model)
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overflow.db");
    write_conversation(
        &path,
        &[
            row(
                &[(2, u64::MAX), (3, u64::MAX), (4, u64::MAX), (9, u64::MAX)],
                "resp-overflow",
            ),
            row(&[(5, 1_000_000_000_001)], "resp-just-over"),
            row(&[(2, 1_000_000_000_000), (10, 7)], "resp-at-bound"),
        ],
    );
    let out = AntigravityParser.parse(&path, None).unwrap();
    assert_eq!(out.skipped, 2);
    assert_eq!(out.events.len(), 1);
    assert_eq!(out.events[0].dedup_key, "resp-at-bound");
    assert_eq!(out.events[0].tokens.input, 1_000_000_000_000);
}

#[test]
fn output_and_thinking_map_to_fields_9_and_10() {
    let usage = [
        enc_varint(1, 1132),
        enc_varint(2, 500),
        enc_varint(3, 340),
        enc_varint(4, 125),
        enc_varint(5, 16000),
        enc_varint(9, 40),
        enc_varint(10, 300),
        enc_len(11, b"invariant-1"),
    ]
    .concat();
    let chat_model = [enc_len(4, &usage), enc_len(19, b"gemini-3-flash-a")].concat();
    let e = parse_isolated_row(&enc_len(1, &chat_model), 0).unwrap();
    assert_eq!(e.tokens.input, 500);
    assert_eq!(e.tokens.cache_write_5m, 125);
    assert_eq!(e.tokens.cache_read, 16000);
    assert_eq!(e.tokens.output, 300);
    assert_eq!(e.tokens.reasoning, 40);
    assert_eq!(e.tokens.output + e.tokens.reasoning, 340);
}

#[test]
fn output_falls_back_to_field_3() {
    // Only #3: all of it is output.
    let usage = [enc_varint(2, 200), enc_varint(3, 150), enc_len(11, b"f3")].concat();
    let chat_model = [enc_len(4, &usage), enc_len(19, b"gemini-3-flash-a")].concat();
    let e = parse_isolated_row(&enc_len(1, &chat_model), 0).unwrap();
    assert_eq!((e.tokens.output, e.tokens.reasoning), (150, 0));

    // #3 and #9 but no #10: output = #3 - #9.
    let usage = [
        enc_varint(2, 100),
        enc_varint(3, 340),
        enc_varint(9, 40),
        enc_len(11, b"f3b"),
    ]
    .concat();
    let chat_model = [enc_len(4, &usage), enc_len(19, b"gemini-3-flash-a")].concat();
    let e = parse_isolated_row(&enc_len(1, &chat_model), 0).unwrap();
    assert_eq!((e.tokens.output, e.tokens.reasoning), (300, 40));
}

#[test]
fn dedupes_repeated_response_ids_and_skips_zero_usage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dupes.db");
    // A failed generation writes only the model enum (#1) and a response id:
    // #1 is not a token count, so the row is zero usage.
    let failed_usage = [enc_varint(1, 1026), enc_len(11, b"failed")].concat();
    let failed = enc_len(1, &enc_len(4, &failed_usage));
    write_conversation(&path, &[build_gen_metadata(), build_gen_metadata(), failed]);
    let events = parse_file(&path);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].dedup_key, "resp-1");
    // No trajectory blob: the row falls back to the file's birth time.
    assert!(events[0].ts_ms > 0);
}

#[test]
fn undated_rows_fall_back_to_birth_time_not_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("undated.db");
    write_conversation(&path, &[build_gen_metadata()]);
    let Ok(born) = std::fs::metadata(&path).and_then(|m| m.created()) else {
        return; // No birth time on this filesystem: mtime is all there is.
    };
    let born = chrono::DateTime::<chrono::Utc>::from(born).timestamp_millis();
    for days in [1, 30] {
        // The agent rewriting the file moves its mtime forward, not the
        // row's time.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(days * 86_400);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert_eq!(parse_file(&path)[0].ts_ms, born);
    }
}

#[test]
fn rows_without_response_id_are_keyed_by_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conv-x.db");
    write_conversation(
        &path,
        &[
            build_row(Some("gemini-3-flash-a"), None, ""),
            build_row(Some("gemini-3-flash-a"), None, "  "),
        ],
    );
    let keys: Vec<_> = parse_file(&path).into_iter().map(|e| e.dedup_key).collect();
    assert_eq!(keys, ["conv-x:idx0", "conv-x:idx1"]);
}

#[test]
fn malformed_blob_returns_none_without_panic() {
    let (models, steps) = (SessionModels::default(), StepTimestamps::default());
    let ctx = ctx_with(&models, &steps, 0, None);
    for blob in [
        vec![],
        vec![0xff; 16],
        vec![0x0a, 0x50, 0x01],
        enc_len(1, &[0x22, 0x7f]),
    ] {
        assert!(parse_gen_metadata(&blob, &ctx, &mut HashSet::new(), None, 0).is_none());
    }
    let _ = SessionModels::from_blobs([&[0xffu8; 9][..], &[][..]]);
}

#[test]
fn resolves_current_antigravity_cli_response_model() {
    let e = parse_isolated_row(
        &build_gen_metadata_with_model("gemini-3-flash-agent"),
        1_000,
    )
    .unwrap();
    assert_eq!(e.model, "gemini-3.5-flash-high");
}

#[test]
fn gemini_default_response_model_is_preserved() {
    let e = parse_isolated_row(&build_gen_metadata_with_model("gemini-default"), 1_000).unwrap();
    assert_eq!(e.model, "gemini-default");
}

#[test]
fn missing_response_model_is_recovered_from_the_display_label() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("continuation.db");
    write_conversation(
        &path,
        &[
            build_row(
                Some("gemini-3.6-flash"),
                Some("Gemini 3.6 Flash (High)"),
                "resp-0",
            ),
            build_row(None, Some("Gemini 3.6 Flash (High)"), "resp-1"),
        ],
    );
    assert_eq!(
        models_of(&parse_file(&path)),
        ["gemini-3.6-flash", "gemini-3.6-flash"]
    );
}

#[test]
fn recovery_reads_the_whole_conversation_not_just_earlier_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gap-first.db");
    write_conversation(
        &path,
        &[
            build_row(None, Some("Gemini 3.6 Flash (High)"), "resp-0"),
            build_row(
                Some("gemini-3.6-flash"),
                Some("Gemini 3.6 Flash (High)"),
                "resp-1",
            ),
        ],
    );
    assert_eq!(parse_file(&path)[0].model, "gemini-3.6-flash");
}

#[test]
fn recovered_model_still_resolves_through_the_alias_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aliased.db");
    write_conversation(
        &path,
        &[
            build_row(
                Some("gemini-3-flash-a"),
                Some("Gemini 3.5 Flash (High)"),
                "resp-0",
            ),
            build_row(None, Some("Gemini 3.5 Flash (High)"), "resp-1"),
        ],
    );
    assert_eq!(parse_file(&path)[1].model, "gemini-3.5-flash-high");
}

#[test]
fn a_display_label_no_row_identified_is_not_guessed_at() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("switched.db");
    write_conversation(
        &path,
        &[
            build_row(
                Some("gemini-3.6-flash"),
                Some("Gemini 3.6 Flash (High)"),
                "resp-0",
            ),
            build_row(None, Some("Gemini 3.1 Pro"), "resp-1"),
        ],
    );
    assert_eq!(
        models_of(&parse_file(&path)),
        ["gemini-3.6-flash", "unknown"]
    );
}

#[test]
fn a_display_label_used_by_two_models_is_not_used_for_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ambiguous.db");
    write_conversation(
        &path,
        &[
            build_row(Some("gemini-3-flash-a"), Some("Gemini Flash"), "resp-0"),
            build_row(Some("gemini-3.6-flash"), Some("Gemini Flash"), "resp-1"),
            build_row(None, Some("Gemini Flash"), "resp-2"),
        ],
    );
    assert_eq!(parse_file(&path)[2].model, "unknown");
}

#[test]
fn two_spellings_of_one_priced_model_are_not_an_ambiguous_label() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aliased.db");
    write_conversation(
        &path,
        &[
            build_row(
                Some("gemini-pro-default"),
                Some("Gemini 3.1 Pro (High)"),
                "resp-0",
            ),
            build_row(
                Some("gemini-pro-agent"),
                Some("Gemini 3.1 Pro (High)"),
                "resp-1",
            ),
            build_row(None, Some("Gemini 3.1 Pro (High)"), "resp-2"),
        ],
    );
    assert_eq!(parse_file(&path)[2].model, "gemini-3.1-pro");
}

#[test]
fn a_row_with_no_model_fields_falls_back_to_a_single_model_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let single = dir.path().join("single-model.db");
    write_conversation(
        &single,
        &[
            build_row(
                Some("gemini-3.6-flash"),
                Some("Gemini 3.6 Flash (High)"),
                "resp-0",
            ),
            build_row(None, None, "resp-1"),
        ],
    );
    assert_eq!(parse_file(&single)[1].model, "gemini-3.6-flash");

    let mixed = dir.path().join("mixed-models.db");
    write_conversation(
        &mixed,
        &[
            build_row(Some("gemini-3.6-flash"), None, "resp-0"),
            build_row(Some("gemini-3.1-pro"), None, "resp-1"),
            build_row(None, None, "resp-2"),
        ],
    );
    assert_eq!(parse_file(&mixed)[2].model, "unknown");
}

#[test]
fn a_label_no_row_identified_withholds_the_sole_model_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unnamed-second-model.db");
    write_conversation(
        &path,
        &[
            build_row(
                Some("gemini-3.6-flash"),
                Some("Gemini 3.6 Flash (High)"),
                "resp-0",
            ),
            build_row(None, Some("Gemini 3.1 Pro"), "resp-1"),
            build_row(None, None, "resp-2"),
        ],
    );
    assert_eq!(
        models_of(&parse_file(&path)),
        ["gemini-3.6-flash", "unknown", "unknown"]
    );
}

#[test]
fn routing_label_row_is_resolved_from_sibling_display_label() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing-sibling.db");
    write_conversation(
        &path,
        &[
            build_row(
                Some("gemini-3.5-flash-high"),
                Some("Gemini 3.5 Flash (High)"),
                "resp-0",
            ),
            build_row(
                Some("gemini-default"),
                Some("Gemini 3.5 Flash (High)"),
                "resp-1",
            ),
        ],
    );
    assert_eq!(parse_file(&path)[1].model, "gemini-3.5-flash-high");
}

#[test]
fn routing_label_does_not_poison_by_display_ambiguity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing-no-poison.db");
    write_conversation(
        &path,
        &[
            build_row(
                Some("gemini-3.6-flash"),
                Some("Gemini 3.6 Flash (High)"),
                "resp-0",
            ),
            build_row(
                Some("gemini-default"),
                Some("Gemini 3.6 Flash (High)"),
                "resp-1",
            ),
            build_row(None, Some("Gemini 3.6 Flash (High)"), "resp-2"),
        ],
    );
    let events = parse_file(&path);
    assert_eq!(events[1].model, "gemini-3.6-flash");
    assert_eq!(events[2].model, "gemini-3.6-flash");
}

#[test]
fn routing_label_resolved_from_display_label_parsing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing-display.db");
    write_conversation(
        &path,
        &[
            build_row(
                Some("gemini-default"),
                Some("Gemini 3.5 Flash (Low)"),
                "resp-0",
            ),
            build_row(
                Some("gemini-default"),
                Some("Gemini 3.5 Flash (Medium)"),
                "resp-1",
            ),
        ],
    );
    assert_eq!(
        models_of(&parse_file(&path)),
        ["gemini-3.5-flash-extra-low", "gemini-3.5-flash-medium"]
    );
}

#[test]
fn routing_label_without_any_evidence_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing-unresolved.db");
    write_conversation(
        &path,
        &[build_row(
            Some("gemini-default"),
            Some("Gemini 9.9 Flash (Mystery)"),
            "resp-0",
        )],
    );
    assert_eq!(parse_file(&path)[0].model, "gemini-default");
}

#[test]
fn routing_label_recover_still_resolves_through_the_alias_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing-alias.db");
    write_conversation(
        &path,
        &[build_row(
            Some("gemini-default"),
            Some("Gemini 3.5 Flash (High)"),
            "resp-0",
        )],
    );
    assert_eq!(parse_file(&path)[0].model, "gemini-3.5-flash-high");
}

#[test]
fn resolves_orchestrator_and_worker_response_models_and_shared_argon_label() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("orchestrator.db");
    write_conversation(
        &path,
        &[
            build_row(
                Some("gemini-flash-worker-agy"),
                Some("Gemini 4 Hydrogen (Orchestrator)"),
                "resp-0",
            ),
            build_row(
                Some("gemini-pro-orchestrator-neon"),
                Some("Orchestrator (Neon)"),
                "resp-1",
            ),
            build_row(
                Some("gemini-pro-orchestrator-g1-pro"),
                Some("Orchestrator (Argon)"),
                "resp-2",
            ),
            build_row(
                Some("gemini-pro-orchestrator-argon"),
                Some("Orchestrator (Argon)"),
                "resp-3",
            ),
            build_row(None, Some("Orchestrator (Argon)"), "resp-4"),
        ],
    );
    assert_eq!(
        models_of(&parse_file(&path)),
        [
            "gemini-4-hydrogen",
            "gemini-4-neon",
            "gemini-4-argon",
            "gemini-4-argon",
            "gemini-4-argon"
        ]
    );
}

#[test]
fn alias_lookup_is_case_insensitive() {
    assert_eq!(
        resolve_alias("MODEL_PLACEHOLDER_M537"),
        Some("gemini-4-neon")
    );
    assert_eq!(
        resolve_alias("gemini-3-flash-a"),
        Some("gemini-3.5-flash-high")
    );
    assert_eq!(resolve_alias("gemini-4-neon"), None);
}

// --- timestamps ---------------------------------------------------------------

#[test]
fn per_generation_timestamp_overrides_session_fallback() {
    let session_fallback = 111_000_i64;
    let gen_time = [enc_varint(1, 1_781_000_000), enc_varint(2, 250_000_000)].concat();
    let gen9 = enc_len(4, &gen_time);
    assert_eq!(
        gen9_timestamp_anchored(&gen9, session_fallback, Some(session_fallback)),
        1_781_000_000 * 1000 + 250
    );
    let e = parse_isolated_row(&build_gen_metadata(), session_fallback).unwrap();
    assert_eq!(e.ts_ms, session_fallback);
}

#[test]
fn agy_1_1_18_gen9_field_10_dates_the_turn() {
    let seconds = 1_781_502_653_i64;
    let expected_ms = seconds * 1_000;
    let session_fallback = expected_ms - 60_000;
    let sentinel = enc_varint(2, u64::MAX);

    // (1) nested {#1 seconds, #2 nanos}.
    let nested_ts = [enc_varint(1, seconds as u64), enc_varint(2, 250_000_000)].concat();
    let gen9 = [sentinel.clone(), enc_len(10, &nested_ts)].concat();
    assert_eq!(gen9_timestamp(&gen9, session_fallback), expected_ms + 250);

    for (unit, scalar) in [
        ("seconds", seconds as u64),
        ("millis", (seconds * 1_000) as u64),
        ("micros", (seconds * 1_000_000) as u64),
        ("nanos", (seconds * 1_000_000_000) as u64),
    ] {
        // (2) nested scalar in field 1, varint and fixed64.
        let gen9 = [sentinel.clone(), enc_len(10, &enc_varint(1, scalar))].concat();
        assert_eq!(
            gen9_timestamp(&gen9, session_fallback),
            expected_ms,
            "{unit}"
        );
        let gen9 = [sentinel.clone(), enc_len(10, &enc_fixed64(1, scalar))].concat();
        assert_eq!(
            gen9_timestamp(&gen9, session_fallback),
            expected_ms,
            "{unit}"
        );

        // (3) 8 raw bytes, either order.
        assert_eq!(epoch_scalar_with_unit(scalar.swap_bytes()), None, "{unit}");
        for raw in [scalar.to_le_bytes(), scalar.to_be_bytes()] {
            let gen9 = [sentinel.clone(), enc_len(10, &raw)].concat();
            assert_eq!(
                gen9_timestamp(&gen9, session_fallback),
                expected_ms,
                "{unit}"
            );
        }
    }
}

#[test]
fn ambiguous_competing_endianness_payload_falls_back_to_session_timestamp() {
    let wide_session_fallback = 1_781_502_653_000_i64;
    for intended_ms in [1_788_132_511_000_i64, 1_788_274_719_000] {
        let gen9 = [
            enc_varint(2, u64::MAX),
            enc_len(10, &(intended_ms as u64).to_be_bytes()),
        ]
        .concat();
        assert_eq!(
            gen9_timestamp(&gen9, wide_session_fallback),
            wide_session_fallback
        );
    }
}

#[test]
fn competing_endianness_verdict_does_not_depend_on_the_scan_clock() {
    let raw = 1_788_274_719_000_u64.to_be_bytes();
    let anchor = 1_781_502_653_000_i64;
    let le = epoch_scalar_with_unit(u64::from_le_bytes(raw));
    let be = epoch_scalar_with_unit(u64::from_be_bytes(raw));
    assert_eq!(le, Some((EpochUnit::Nanos, 1_781_589_670_136)));
    assert_eq!(be, Some((EpochUnit::Millis, 1_788_274_719_000)));
    let verdicts = [le.unwrap().1 + DAY_MS, be.unwrap().1 + DAY_MS]
        .map(|now| inferred_epoch_ms_at(&raw, Some(anchor), now));
    assert_eq!(verdicts, [None, None]);
}

struct EndiannessCase {
    raw: [u8; 8],
    anchor: i64,
    turn_ms: i64,
    le: Option<(EpochUnit, i64)>,
    be: Option<(EpochUnit, i64)>,
    verdict: Option<i64>,
}

fn assert_one_verdict_at_every_clock(cases: &[EndiannessCase]) {
    const YEAR_MS: i64 = 365 * DAY_MS;
    for c in cases {
        assert_eq!(epoch_scalar_with_unit(u64::from_le_bytes(c.raw)), c.le);
        assert_eq!(epoch_scalar_with_unit(u64::from_be_bytes(c.raw)), c.be);
        for elapsed in [0, DAY_MS, 30 * DAY_MS, YEAR_MS, 5 * YEAR_MS, 25 * YEAR_MS] {
            assert_eq!(
                inferred_epoch_ms_at(&c.raw, Some(c.anchor), c.turn_ms + elapsed),
                c.verdict,
                "raw {:02x?} scanned {elapsed} ms after the turn",
                c.raw
            );
        }
    }
}

#[test]
fn a_mirror_beyond_the_old_horizon_cannot_enter_the_contest_late() {
    assert_one_verdict_at_every_clock(&[
        EndiannessCase {
            raw: [0x00, 0x00, 0x01, 0xa0, 0x78, 0xf4, 0x03, 0x1b],
            anchor: 1_788_734_000_000,
            turn_ms: 1_788_735_652_635,
            le: Some((EpochUnit::Nanos, 1_946_668_262_871)),
            be: Some((EpochUnit::Millis, 1_788_735_652_635)),
            verdict: None,
        },
        EndiannessCase {
            raw: [0x00, 0x00, 0x01, 0xa0, 0x78, 0xf4, 0x01, 0x1b],
            anchor: 1_788_734_000_000,
            turn_ms: 1_788_735_652_123,
            le: Some((EpochUnit::Nanos, 1_946_105_312_918)),
            be: Some((EpochUnit::Millis, 1_788_735_652_123)),
            verdict: None,
        },
    ]);
}

#[test]
fn a_finer_unit_mirror_never_unseats_the_little_endian_reading() {
    assert_one_verdict_at_every_clock(&[
        EndiannessCase {
            raw: 1_781_395_221_u64.to_le_bytes(),
            anchor: 1_781_395_221_000 - 60_000,
            turn_ms: 1_781_395_221_000,
            le: Some((EpochUnit::Seconds, 1_781_395_221_000)),
            be: Some((EpochUnit::Nanos, 1_580_531_927_520)),
            verdict: Some(1_781_395_221_000),
        },
        EndiannessCase {
            raw: 1_781_395_200_000_022_u64.to_le_bytes(),
            anchor: 1_781_395_200_000 - 60_000,
            turn_ms: 1_781_395_200_000,
            le: Some((EpochUnit::Micros, 1_781_395_200_000)),
            be: Some((EpochUnit::Nanos, 1_639_338_182_377)),
            verdict: Some(1_781_395_200_000),
        },
        EndiannessCase {
            raw: 1_781_502_653_000_u64.to_le_bytes(),
            anchor: 1_781_502_653_000 - 60_000,
            turn_ms: 1_781_502_653_000,
            le: Some((EpochUnit::Millis, 1_781_502_653_000)),
            be: None,
            verdict: Some(1_781_502_653_000),
        },
    ]);
}

#[test]
fn genuine_le_millis_payload_dates_the_turn_with_competing_reversed_nanos() {
    let le_millis = (1_788_132_511_000_i64 & !0xff) | 0x18;
    let gen9 = [
        enc_varint(2, u64::MAX),
        enc_len(10, &(le_millis as u64).to_le_bytes()),
    ]
    .concat();
    assert_eq!(gen9_timestamp(&gen9, 1_740_000_000_000), le_millis);
}

#[test]
fn unrecognised_gen9_payloads_fall_back_to_the_session_timestamp() {
    let fallback = 1_781_502_653_000_i64;
    assert_eq!(gen9_timestamp(&enc_varint(2, u64::MAX), fallback), fallback);
    let sentinel_payload = [
        enc_varint(2, u64::MAX),
        enc_len(10, &u64::MAX.to_le_bytes()),
    ]
    .concat();
    assert_eq!(gen9_timestamp(&sentinel_payload, fallback), fallback);
    assert_eq!(epoch_scalar_to_ms(u64::MAX), None);
    let opaque = [0x9a, 0x3f, 0x00, 0x11, 0xc4, 0x7e, 0x5d, 0x02];
    assert_eq!(gen9_timestamp(&enc_len(10, &opaque), fallback), fallback);
    for bogus in [631_152_000_u64, 7_258_118_400] {
        assert_eq!(
            gen9_timestamp(&enc_len(10, &bogus.to_le_bytes()), fallback),
            fallback
        );
        assert_eq!(
            gen9_timestamp(&enc_len(10, &enc_varint(1, bogus)), fallback),
            fallback
        );
    }
}

#[test]
fn explicit_field_4_timestamp_outranks_the_inferred_field_10_reading() {
    let seconds = recent_epoch_seconds();
    let explicit = [enc_varint(1, seconds as u64), enc_varint(2, 500_000_000)].concat();
    let other = ((seconds - 7_200) * 1_000_000) as u64;
    let gen9 = [enc_len(4, &explicit), enc_len(10, &other.to_le_bytes())].concat();
    assert_eq!(
        gen9_timestamp(&gen9, 1_781_502_653_000),
        seconds * 1_000 + 500
    );
}

#[test]
fn explicit_field_4_timestamp_is_not_bounded_by_the_session_window() {
    let session_start = now_ms() - 3 * DAY_MS;
    let long_before = 1_609_459_200_i64;
    let gen9 = enc_len(
        4,
        &[enc_varint(1, long_before as u64), enc_varint(2, 0)].concat(),
    );
    assert_eq!(gen9_timestamp(&gen9, session_start), long_before * 1_000);
}

#[test]
fn inferred_gen9_timestamps_must_land_inside_the_session_window() {
    let now = now_ms();
    let session_start = now - 3 * DAY_MS;
    let payload = |ms: i64| enc_len(10, &(ms as u64).to_le_bytes());

    for inside in [
        session_start + HOUR_MS,
        now - HOUR_MS,
        session_start - HOUR_MS / 2,
    ] {
        assert_eq!(gen9_timestamp(&payload(inside), session_start), inside);
    }
    for outside in [
        session_start - 2 * HOUR_MS,
        session_start - DAY_MS,
        now + 2 * 365 * DAY_MS,
    ] {
        assert!(plausible_epoch_ms(outside));
        assert_eq!(
            gen9_timestamp(&payload(outside), session_start),
            session_start
        );
    }
}

#[test]
fn an_opaque_payload_that_reads_as_a_plausible_date_is_still_rejected() {
    let session_start = now_ms() - 3 * DAY_MS;
    let opaque = [0x37, 0xa9, 0x5c, 0xd3, 0x1e, 0x4b, 0x62, 0x17];
    assert_eq!(
        epoch_scalar_to_ms(u64::from_le_bytes(opaque)),
        Some(1_684_991_806_357)
    );
    assert_eq!(
        gen9_timestamp(&enc_len(10, &opaque), session_start),
        session_start
    );
}

#[test]
fn a_missing_session_anchor_declines_every_inferred_reading() {
    let seconds = recent_epoch_seconds() | 1;
    let fallback = 1_781_502_653_000_i64;
    let payloads = [
        enc_len(
            10,
            &[enc_varint(1, seconds as u64), enc_varint(2, 0)].concat(),
        ),
        enc_len(10, &enc_varint(1, (seconds * 1_000) as u64)),
        enc_len(10, &((seconds * 1_000_000) as u64).to_le_bytes()),
    ];
    for anchor in [None, Some(0_i64), Some(-1)] {
        for gen9 in &payloads {
            assert_eq!(gen9_timestamp_anchored(gen9, fallback, anchor), fallback);
        }
    }
}

#[test]
fn epoch_scalar_unit_detection_is_unambiguous() {
    let s = 1_781_502_653_i64;
    assert_eq!(epoch_scalar_to_ms(s as u64), Some(s * 1_000));
    assert_eq!(epoch_scalar_to_ms((s * 1_000) as u64), Some(s * 1_000));
    assert_eq!(epoch_scalar_to_ms((s * 1_000_000) as u64), Some(s * 1_000));
    assert_eq!(
        epoch_scalar_to_ms((s * 1_000_000_000) as u64),
        Some(s * 1_000)
    );
    assert_eq!(epoch_scalar_to_ms(42), None);
}

#[test]
fn proto_timestamp_ms_rejects_overflow_and_bad_nanos() {
    let ts = |s: u64, n: u64| [enc_varint(1, s), enc_varint(2, n)].concat();
    assert_eq!(proto_timestamp_ms(&ts(u64::MAX, 0)), None);
    assert_eq!(proto_timestamp_ms(&ts(i64::MAX as u64, 0)), None);
    assert_eq!(proto_timestamp_ms(&ts(1, 1_000_000_000)), None);
    assert_eq!(proto_timestamp_ms(&ts(1, u64::MAX)), None);
    assert_eq!(proto_timestamp_ms(&ts(1, 999_999_999)), Some(1_999));
    assert_eq!(proto_timestamp_ms(&[]), None);
}

fn steps_db(path: &Path, gen_rows: &[(i64, Vec<u8>)], steps: &[Vec<u8>]) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE gen_metadata (idx integer, data blob, size integer);
         CREATE TABLE trajectory_metadata_blob (id text, data blob);
         CREATE TABLE steps (idx integer, step_type integer, metadata blob);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
        params![build_trajectory_meta()],
    )
    .unwrap();
    for (idx, row) in gen_rows {
        conn.execute(
            "INSERT INTO gen_metadata (idx, data, size) VALUES (?1, ?2, 0)",
            params![idx, row],
        )
        .unwrap();
    }
    for (n, meta) in steps.iter().enumerate() {
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata) VALUES (?1, 15, ?2)",
            params![n as i64, meta],
        )
        .unwrap();
    }
    // A non-planner step that must be ignored.
    conn.execute(
        "INSERT INTO steps (idx, step_type, metadata) VALUES (99, 14, ?1)",
        params![enc_len(1, &enc_varint(1, 1))],
    )
    .unwrap();
}

#[test]
fn steps_table_dates_modern_agy_turns_by_response_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steps-timestamp.db");
    let (t1, t2) = (1_789_200_000_i64, 1_789_217_157_i64);
    let cache_metadata = enc_len(10, b"cache metadata payload that is not a timestamp");
    let step = |s: i64, id: &str| {
        [
            enc_len(1, &[enc_varint(1, s as u64), enc_varint(2, 0)].concat()),
            enc_len(9, &enc_len(11, id.as_bytes())),
        ]
        .concat()
    };
    steps_db(
        &path,
        &[
            (0, build_row_with_gen9(&cache_metadata, "resp-step-1")),
            (1, build_row_with_gen9(&cache_metadata, "resp-step-2")),
        ],
        &[step(t1, "resp-step-1"), step(t2, "resp-step-2")],
    );
    let ts: Vec<_> = parse_file(&path).iter().map(|e| e.ts_ms).collect();
    assert_eq!(ts, [t1 * 1_000, t2 * 1_000]);
}

#[test]
fn steps_table_dates_modern_agy_turns_by_gen_idx_with_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steps-gap-timestamp.db");
    let (t1, t2) = (1_789_200_000_i64, 1_789_217_157_i64);
    let cache_metadata = enc_len(10, b"cache metadata payload that is not a timestamp");
    let step = |s: i64, idx: u64| {
        [
            enc_len(1, &[enc_varint(1, s as u64), enc_varint(2, 0)].concat()),
            enc_len(20, &enc_varint(3, idx)),
        ]
        .concat()
    };
    steps_db(
        &path,
        &[
            (3, build_row_with_gen9(&cache_metadata, "")),
            (7, build_row_with_gen9(&cache_metadata, "")),
        ],
        &[step(t1, 3), step(t2, 7)],
    );
    let ts: Vec<_> = parse_file(&path).iter().map(|e| e.ts_ms).collect();
    assert_eq!(ts, [t1 * 1_000, t2 * 1_000]);
}

#[test]
fn rows_without_a_step_are_dated_from_neighbouring_steps() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steps-interpolated.db");
    let (t1, t2) = (1_789_200_000_i64, 1_789_200_400_i64);
    let cache_metadata = enc_len(10, b"cache metadata payload that is not a timestamp");
    let step = |s: i64, idx: u64| {
        [
            enc_len(1, &[enc_varint(1, s as u64), enc_varint(2, 0)].concat()),
            enc_len(20, &enc_varint(3, idx)),
        ]
        .concat()
    };
    let rows: Vec<_> = (0..6)
        .map(|i| (i, build_row_with_gen9(&cache_metadata, &format!("r{i}"))))
        .collect();
    // Steps for rows 1 and 5 only.
    steps_db(&path, &rows, &[step(t1, 1), step(t2, 5)]);
    let ts: Vec<_> = parse_file(&path).iter().map(|e| e.ts_ms).collect();
    let (m1, m2) = (t1 * 1_000, t2 * 1_000);
    let q = (m2 - m1) / 4;
    assert_eq!(ts, [m1, m1, m1 + q, m1 + 2 * q, m1 + 3 * q, m2]);
}

#[test]
fn rows_with_no_dated_neighbour_keep_the_session_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steps-none.db");
    let cache_metadata = enc_len(10, b"cache metadata payload that is not a timestamp");
    steps_db(
        &path,
        &[(0, build_row_with_gen9(&cache_metadata, "a"))],
        &[],
    );
    // `build_trajectory_meta`'s created-at.
    assert_eq!(parse_file(&path)[0].ts_ms, 1_781_502_653_000);
}

// --- workspace URIs ------------------------------------------------------------

#[test]
fn file_uri_to_path_handles_windows_posix_and_unc() {
    assert_eq!(
        file_uri_to_path("file:///C:/Users/Frank/obsidian-vault").as_deref(),
        Some("C:/Users/Frank/obsidian-vault")
    );
    assert_eq!(
        file_uri_to_path("file:///home/frank/project").as_deref(),
        Some("/home/frank/project")
    );
    assert_eq!(
        file_uri_to_path("file://server/share/code").as_deref(),
        Some("//server/share/code")
    );
    assert_eq!(
        file_uri_to_path("file:///D:/%E6%88%91%E7%9A%84").as_deref(),
        Some("D:/我的")
    );
    assert_eq!(
        file_uri_to_path("file:///tmp/100%25%2").as_deref(),
        Some("/tmp/100%%2")
    );
    assert_eq!(file_uri_to_path("not-a-file-uri"), None);
}

#[test]
fn workspace_paths_are_normalized() {
    assert_eq!(normalize_workspace("/a/b/").as_deref(), Some("/a/b"));
    assert_eq!(normalize_workspace("/a//b").as_deref(), Some("/a/b"));
    assert_eq!(normalize_workspace("/").as_deref(), Some("/"));
    assert_eq!(normalize_workspace("C:/").as_deref(), Some("C:/"));
    assert_eq!(
        normalize_workspace("//host/share/").as_deref(),
        Some("//host/share")
    );
    assert_eq!(normalize_workspace("  "), None);
}

#[test]
fn uri_escape_keeps_paths_with_special_characters_openable() {
    assert_eq!(uri_escape("/a b/c?d#e%f.db"), "/a%20b/c%3Fd%23e%25f.db");
}

/// `cargo test -p agentbar-core real_antigravity_summary -- --ignored --nocapture`
#[test]
#[ignore]
fn real_antigravity_summary() {
    let parser = AntigravityParser;
    let env = Env::from_process();
    let mut events = Vec::new();
    let (mut files, mut errors, mut skipped) = (0, 0, 0);
    let mut models: HashMap<String, u64> = HashMap::new();
    for root in parser.roots(&env) {
        for f in parser.discover_files(&root) {
            files += 1;
            match parser.parse(&f, None) {
                Ok(out) => {
                    skipped += out.skipped;
                    for e in &out.events {
                        *models.entry(e.model.clone()).or_default() += 1;
                    }
                    events.extend(out.events);
                }
                Err(_) => errors += 1,
            }
        }
    }
    let all = crate::sources::util::store_merge(&events);
    println!(
        "files={files} errors={errors} skipped={skipped} events={}",
        all.len()
    );
    println!("models={models:?}");
    crate::sources::util::print_monthly(all.values());
}

/// The synthetic conversation checked in under `fixtures/antigravity`, used by
/// the end-to-end ingest test and the CLI golden tests.
fn synthetic_fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/antigravity/antigravity-cli/conversations/synthetic-agy-1.db")
}

/// One fully specified row: usage fields, a response model and an explicit
/// `#9.#4` timestamp.
fn build_dated_row(model: &str, ts_secs: u64, usage: &[(u64, u64)], response_id: &str) -> Vec<u8> {
    let mut u: Vec<u8> = usage.iter().flat_map(|&(f, v)| enc_varint(f, v)).collect();
    u.extend(enc_len(11, response_id.as_bytes()));
    let gen9 = enc_len(4, &[enc_varint(1, ts_secs), enc_varint(2, 0)].concat());
    let chat_model = [
        enc_len(4, &u),
        enc_len(9, &gen9),
        enc_len(19, model.as_bytes()),
    ]
    .concat();
    enc_len(1, &chat_model)
}

/// Regenerates the fixture: `cargo test -p agentbar-core -- --ignored
/// write_synthetic_fixture`.
#[test]
#[ignore]
fn write_synthetic_fixture() {
    let path = synthetic_fixture_path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&path);
    // 2026-11-02T15:00:00Z and 2026-11-04T18:30:00Z.
    let a = build_dated_row(
        "gemini-3-flash-a",
        1_793_631_600,
        &[(2, 500), (5, 16_000), (9, 40), (10, 300)],
        "agy-resp-1",
    );
    let b = build_dated_row(
        "model_placeholder_m26",
        1_793_817_000,
        &[(2, 1_200), (4, 300), (10, 800)],
        "agy-resp-2",
    );
    // A repeated response id counts once.
    write_conversation(&path, &[a.clone(), b, a]);
    let workspace = enc_len(1, b"file:///synthetic/agy-project/");
    let created = [enc_varint(1, 1_793_631_000), enc_varint(2, 0)].concat();
    let meta = [enc_len(1, &workspace), enc_len(2, &created)].concat();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE trajectory_metadata_blob (id text, data blob);")
        .unwrap();
    conn.execute(
        "INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
        params![meta],
    )
    .unwrap();
}

#[test]
fn synthetic_fixture_parses() {
    let events = parse_file(&synthetic_fixture_path());
    assert_eq!(
        models_of(&events),
        ["gemini-3.5-flash-high", "claude-opus-4-6"]
    );
    assert_eq!(events[0].ts_ms, 1_793_631_600_000);
    assert_eq!(events[1].ts_ms, 1_793_817_000_000);
    assert_eq!(events[0].cwd.as_deref(), Some("/synthetic/agy-project"));
    assert_eq!(
        events[1].tokens,
        TokenBreakdown {
            input: 1_200,
            output: 800,
            reasoning: 0,
            cache_read: 0,
            cache_write_5m: 300,
            cache_write_1h: 0,
        }
    );
}
