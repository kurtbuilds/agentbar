//! Antigravity conversation database parser (CLI and IDE extension).
//!
//! Ported from tokscale (MIT): `crates/tokscale-core/src/sessions/antigravity_cli.rs`
//! (decoding, timestamp layouts, model recovery, workspace URIs and its unit
//! tests), the Antigravity entries of `pricing/aliases.rs`, and the
//! `AntigravityCli` / `AntigravityExtension` roots in `clients.rs`.
//!
//! Each conversation is a SQLite file `<root>/<uuid>.db`. Every
//! `gen_metadata.data` row is a `GeneratorMetadata` protobuf:
//!
//! - `#1` chatModel
//!   - `#4` usage (`ModelUsageStats`): `#1` model enum (not a count), `#2`
//!     input (non-cached), `#3` total output (= `#9 + #10`), `#4` cache write,
//!     `#5` cache read, `#9` thinking, `#10` response output, `#11` response id
//!   - `#19` response model (machine id, optional), `#21` display label
//!   - `#9` per-generation time, in one of three layouts:
//!     1. agy ≤ 1.1.17: `#9.#4` = `{#1 seconds, #2 nanos}`;
//!     2. agy 1.1.18: `#9.#2` = `u64::MAX` sentinel plus 8 opaque bytes in
//!        `#9.#10`, decoded by inference pinned to the session's lifetime;
//!     3. later agy: `#9` holds cache metadata, and the time comes from the
//!        `steps` table (`step_type = 15`), joined by response id or index.
//!        Rows with no matching step are interpolated between the nearest
//!        dated rows.
//!
//!   A row nothing dates falls back to the session created-at, then to the
//!   file's birth time (never its mtime, which moves on every rewrite).
//! - `trajectory_metadata_blob`: `#1.#1` workspace `file://` URI, `#2`
//!   created-at `{#1 seconds, #2 nanos}`.
//!
//! The database is opened strictly read-only; see [`open_readonly`].

use super::protobuf::{
    fixed64_field, message_field, non_empty_string_field, string_field, varint_field,
};
use super::util::{
    birth_ms, canonical_roots, counts_plausible, env_dir, file_name_ends_with, io_err, walk_files,
};
use crate::model::{SourceKind, TokenBreakdown, UsageEvent};
use crate::parser::{Env, FileKind, ParseError, ParseOutput, Resume, SourceParser};
use rusqlite::{Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

pub struct AntigravityParser;

impl SourceParser for AntigravityParser {
    fn kind(&self) -> SourceKind {
        SourceKind::Antigravity
    }

    /// 2: birth-time fallback and neighbour-interpolated times, absurd counts
    /// skipped, last-wins repeated scalars.
    fn parser_version(&self) -> u32 {
        2
    }

    fn roots(&self, env: &Env) -> Vec<PathBuf> {
        let gemini = env
            .var("GEMINI_CLI_HOME")
            .map(|d| env_dir(&env.home, d))
            .unwrap_or_else(|| env.home.join(".gemini"));
        canonical_roots(vec![
            gemini.join("antigravity-cli/conversations"),
            env.home.join(".gemini/antigravity/conversations"),
        ])
    }

    fn discover_files(&self, root: &Path) -> Vec<PathBuf> {
        walk_files(root, |p| file_name_ends_with(p, ".db"))
    }

    fn file_kind(&self, _path: &Path) -> FileKind {
        FileKind::Rewritable
    }

    /// Only the `-wal`. The `-shm` index is also written by *readers* (read
    /// marks), including us, so watching it would make every parse trigger
    /// the next one.
    fn companion_paths(&self, path: &Path) -> Vec<PathBuf> {
        vec![sibling(path, "-wal")]
    }

    fn parse(&self, path: &Path, _resume: Option<&Resume>) -> Result<ParseOutput, ParseError> {
        let fmt = |e: rusqlite::Error| ParseError::Format {
            path: path.to_path_buf(),
            message: format!("sqlite: {e}"),
        };
        let db = open_readonly(path).map_err(|e| match e {
            OpenError::Sqlite(e) => fmt(e),
            OpenError::Io(e) => io_err(path, e),
        })?;
        let session_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();
        let (events, skipped) =
            parse_conn(&db.conn, &session_id, || birth_ms(path)).map_err(fmt)?;
        Ok(ParseOutput {
            events,
            resume: Resume::default(),
            skipped,
        })
    }
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// A read-only connection, plus the private copy it reads when the original
/// could not be read in place (dropped after the connection).
struct ReadOnlyDb {
    conn: Connection,
    _copy: Option<tempfile::TempDir>,
}

enum OpenError {
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
}

/// Open a conversation database without ever blocking or modifying it, and
/// without creating anything next to it.
///
/// - `mode=ro` + `SQLITE_OPEN_READ_ONLY`, `PRAGMA query_only`: no writes.
/// - When there is no live WAL (`-wal` missing or empty, i.e. the agent is
///   not mid-session) the file is opened `immutable=1`: no locks and no
///   `-wal`/`-shm` files are created. A plain read-only open of a WAL-mode
///   database would otherwise create both next to it.
/// - With a live WAL *and* its `-shm` index we must read through the WAL to
///   see recent turns, so we join as an ordinary WAL reader, which never
///   blocks the writer.
/// - A live WAL *without* `-shm` (the writer crashed, or someone deleted the
///   index): joining would create `-shm` next to the agent's database, so
///   the database and its WAL are copied into a private temporary directory
///   (conversation databases are small) and the copy is read instead.
/// - One deferred transaction gives all queries the same snapshot.
fn open_readonly(path: &Path) -> Result<ReadOnlyDb, OpenError> {
    let live_wal = std::fs::metadata(sibling(path, "-wal")).is_ok_and(|m| m.len() > 0);
    let has_shm = std::fs::symlink_metadata(sibling(path, "-shm")).is_ok();
    let (target, copy) = if live_wal && !has_shm {
        let dir = tempfile::Builder::new()
            .prefix("agentbar-agy-")
            .tempdir()
            .map_err(OpenError::Io)?;
        let copy = dir.path().join("conversation.db");
        std::fs::copy(path, &copy).map_err(OpenError::Io)?;
        // A WAL frame torn by a concurrent writer fails its checksum and is
        // ignored by SQLite, so an unsynchronized copy is still consistent
        // (at worst it misses the newest frames, read on the next parse).
        std::fs::copy(sibling(path, "-wal"), sibling(&copy, "-wal")).map_err(OpenError::Io)?;
        (copy, Some(dir))
    } else {
        (path.to_path_buf(), None)
    };
    let uri = format!(
        "file:{}?mode=ro{}",
        uri_escape(&target.to_string_lossy()),
        if live_wal { "" } else { "&immutable=1" }
    );
    let open = || -> rusqlite::Result<Connection> {
        let conn = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_millis(500))?;
        conn.pragma_update(None, "query_only", true)?;
        conn.execute_batch("BEGIN DEFERRED")?;
        Ok(conn)
    };
    let conn = open().map_err(OpenError::Sqlite)?;
    Ok(ReadOnlyDb { conn, _copy: copy })
}

fn uri_escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/._-~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

/// Everything a row needs from the rest of its conversation.
struct GenContext<'a> {
    session_id: &'a str,
    cwd: Option<&'a str>,
    /// Last-resort time for a row nothing else dates: the decoded
    /// created-at, else the file's birth time.
    session_timestamp: i64,
    /// Decoded created-at only; the sole anchor for inferred 1.1.18 times.
    session_anchor: Option<i64>,
    session_models: &'a SessionModels,
    step_timestamps: &'a StepTimestamps,
    now_ms: i64,
}

fn parse_conn(
    conn: &Connection,
    session_id: &str,
    birth: impl FnOnce() -> i64,
) -> rusqlite::Result<(Vec<UsageEvent>, u64)> {
    // Not an Antigravity generation database at all: nothing to read.
    if !table_exists(conn, "gen_metadata")? {
        return Ok((Vec::new(), 0));
    }
    let meta = read_trajectory_meta(conn)?;
    let steps = read_step_timestamps(conn)?;

    // Buffered so a row missing `#19` can borrow attribution from any row.
    let mut stmt = conn.prepare("SELECT idx, data FROM gen_metadata ORDER BY idx")?;
    let rows: Vec<(Option<i64>, Vec<u8>)> = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, Option<i64>>(0).unwrap_or(None),
                r.get::<_, Option<Vec<u8>>>(1)
                    .unwrap_or(None)
                    .unwrap_or_default(),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let models = SessionModels::from_blobs(rows.iter().map(|(_, b)| b.as_slice()));
    let ctx = GenContext {
        session_id,
        cwd: meta.workspace.as_deref(),
        session_timestamp: meta.created_ms.unwrap_or_else(birth),
        session_anchor: meta.created_ms,
        session_models: &models,
        step_timestamps: &steps,
        now_ms: chrono::Utc::now().timestamp_millis(),
    };
    let mut seen = HashSet::new();
    let (mut events, mut skipped) = (Vec::new(), 0);
    for (n, (idx, blob)) in rows.iter().enumerate() {
        match decode_gen_row(blob, &ctx, &mut seen, *idx, n) {
            GenRow::Event(e, dated) => events.push(Dated {
                row: n,
                event: e,
                dated,
            }),
            GenRow::Ignored => {}
            GenRow::Implausible => skipped += 1,
        }
    }
    date_from_neighbours(&mut events);
    Ok((events.into_iter().map(|d| d.event).collect(), skipped))
}

/// An event, its row position, and whether its time came from the row
/// itself (`chatModel.#9` or the `steps` table) rather than the fallback.
struct Dated {
    row: usize,
    event: UsageEvent,
    dated: bool,
}

/// Newer agy versions only date turns through the `steps` table, and some
/// rows (continuations, tool turns) have no matching step. Instead of the
/// session's creation time (which puts a long session's tail on its first
/// day), such a row takes a time interpolated by row position between the
/// nearest dated rows before and after it, or the nearest one on its only
/// side. With no dated row at all, the session fallback stays.
fn date_from_neighbours(events: &mut [Dated]) {
    let dated: Vec<(usize, i64)> = events
        .iter()
        .filter(|d| d.dated)
        .map(|d| (d.row, d.event.ts_ms))
        .collect();
    if dated.is_empty() {
        return;
    }
    for d in events.iter_mut().filter(|d| !d.dated) {
        let after = dated.partition_point(|&(row, _)| row < d.row);
        let before = after.checked_sub(1).map(|i| dated[i]);
        d.event.ts_ms = match (before, dated.get(after).copied()) {
            (Some((r0, t0)), Some((r1, t1))) => {
                let (r0, t0, r1, t1) = (r0 as i128, t0 as i128, r1 as i128, t1 as i128);
                let t = t0 + (t1 - t0) * (d.row as i128 - r0) / (r1 - r0);
                i64::try_from(t).unwrap_or(d.event.ts_ms)
            }
            (Some((_, t)), None) | (None, Some((_, t))) => t,
            (None, None) => d.event.ts_ms,
        };
    }
}

enum GenRow {
    /// The event, and whether its time is the row's own (see [`Dated`]).
    Event(UsageEvent, bool),
    /// Zero usage, an already seen response id, or an undecodable blob.
    Ignored,
    /// A token count beyond [`super::util::MAX_TOKEN_COUNT`] (e.g. an
    /// unset `-1` varint); counted in [`ParseOutput::skipped`].
    Implausible,
}

/// One `gen_metadata` row → one event, or `None` (see [`decode_gen_row`]).
#[cfg(test)]
fn parse_gen_metadata(
    blob: &[u8],
    ctx: &GenContext<'_>,
    seen_response_ids: &mut HashSet<String>,
    gen_idx: Option<i64>,
    row: usize,
) -> Option<UsageEvent> {
    match decode_gen_row(blob, ctx, seen_response_ids, gen_idx, row) {
        GenRow::Event(e, _) => Some(e),
        GenRow::Ignored | GenRow::Implausible => None,
    }
}

fn decode_gen_row(
    blob: &[u8],
    ctx: &GenContext<'_>,
    seen_response_ids: &mut HashSet<String>,
    gen_idx: Option<i64>,
    row: usize,
) -> GenRow {
    let Some(chat_model) = message_field(blob, 1) else {
        return GenRow::Ignored;
    };
    let Some(usage) = message_field(chat_model, 4) else {
        return GenRow::Ignored;
    };

    let count = |f| varint_field(usage, f).unwrap_or(0);
    let input = count(2);
    let total_output = count(3);
    let cache_write = count(4);
    let cache_read = count(5);
    let reasoning = count(9);
    let response_output = count(10);
    if !counts_plausible(&[
        input,
        total_output,
        cache_write,
        cache_read,
        reasoning,
        response_output,
    ]) {
        return GenRow::Implausible;
    }
    let output = if response_output > 0 {
        response_output
    } else {
        total_output.saturating_sub(reasoning)
    };
    let tokens = TokenBreakdown {
        input,
        output,
        reasoning,
        cache_read,
        cache_write_5m: cache_write,
        cache_write_1h: 0,
    };
    if tokens.is_zero() {
        return GenRow::Ignored;
    }

    let response_id = string_field(usage, 11)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(id) = response_id
        && !seen_response_ids.insert(id.to_string())
    {
        return GenRow::Ignored;
    }

    // Layouts 1–2, then layout 3 (steps table); else neighbouring rows
    // (`date_from_neighbours`), then the session fallback.
    let own_ts = message_field(chat_model, 9)
        .and_then(|g9| generation_timestamp_ms_at(g9, ctx.session_anchor, ctx.now_ms))
        .or_else(|| response_id.and_then(|id| ctx.step_timestamps.by_response_id.get(id).copied()))
        .or_else(|| gen_idx.and_then(|i| ctx.step_timestamps.by_gen_idx.get(&i).copied()));
    let ts_ms = own_ts.unwrap_or(ctx.session_timestamp);

    let response_model = non_empty_string_field(chat_model, 19);
    let model_raw = response_model
        .filter(|m| !is_routing_label(m))
        .or_else(|| ctx.session_models.recover(chat_model))
        .or_else(|| non_empty_string_field(chat_model, 21).and_then(display_label_to_model_id))
        .or(response_model)
        .unwrap_or("unknown");
    let model = resolve_alias(model_raw).unwrap_or(model_raw).to_string();

    let dedup_key = match (response_id, gen_idx) {
        (Some(id), _) => id.to_string(),
        (None, Some(idx)) => format!("{}:idx{idx}", ctx.session_id),
        (None, None) => format!("{}:row{row}", ctx.session_id),
    };

    GenRow::Event(
        UsageEvent {
            source: SourceKind::Antigravity,
            dedup_key,
            ts_ms,
            model,
            session_id: Some(ctx.session_id.to_string()),
            cwd: ctx.cwd.map(str::to_string),
            tokens,
        },
        own_ts.is_some(),
    )
}

// ---------------------------------------------------------------------------
// Model attribution
// ---------------------------------------------------------------------------

/// tokscale `SessionModels`: machine ids recovered from the conversation as a
/// whole for rows whose `#19` is missing (continuation/tool turns). The `#21`
/// display label is only ever a join key within one file, never a pricing key.
#[derive(Default)]
struct SessionModels {
    /// Label → the `#19` seen with it. A label seen with two ids that resolve
    /// to different models is dropped as ambiguous.
    by_display: HashMap<String, String>,
    /// The file's only `#19`, if every row agrees and every label in the file
    /// was identified by some row. Serves rows with neither `#19` nor `#21`.
    sole_model: Option<String>,
}

impl SessionModels {
    fn from_blobs<'a>(blobs: impl IntoIterator<Item = &'a [u8]>) -> SessionModels {
        let mut by_display: HashMap<&str, Option<&str>> = HashMap::new();
        let mut distinct: HashSet<&str> = HashSet::new();
        let mut unresolved_labels: Vec<&str> = Vec::new();

        for blob in blobs {
            let Some(chat_model) = message_field(blob, 1) else {
                continue;
            };
            let label = non_empty_string_field(chat_model, 21);
            let Some(model) = non_empty_string_field(chat_model, 19) else {
                unresolved_labels.extend(label);
                continue;
            };
            // A routing label names the router, not the model: no evidence.
            if is_routing_label(model) {
                unresolved_labels.extend(label);
                continue;
            }
            distinct.insert(model);
            if let Some(label) = label {
                by_display
                    .entry(label)
                    .and_modify(|resolved| {
                        if let Some(existing) = *resolved
                            && existing != model
                            && resolve_alias(existing).unwrap_or(existing)
                                != resolve_alias(model).unwrap_or(model)
                        {
                            *resolved = None;
                        }
                    })
                    .or_insert(Some(model));
            }
        }

        let by_display: HashMap<String, String> = by_display
            .into_iter()
            .filter_map(|(label, model)| Some((label.to_string(), model?.to_string())))
            .collect();
        let every_label_identified = unresolved_labels
            .iter()
            .all(|label| by_display.contains_key(*label));
        let sole_model = match (distinct.len(), every_label_identified) {
            (1, true) => distinct.iter().next().map(|m| (*m).to_string()),
            _ => None,
        };
        SessionModels {
            by_display,
            sole_model,
        }
    }

    /// Best `#19` for a row that has none (or only a routing label).
    fn recover(&self, chat_model: &[u8]) -> Option<&str> {
        match non_empty_string_field(chat_model, 21) {
            Some(label) => self.by_display.get(label).map(String::as_str),
            None => self.sole_model.as_deref(),
        }
    }
}

/// Antigravity CLI's generic router id; carries no model identity.
fn is_routing_label(model: &str) -> bool {
    model.trim().eq_ignore_ascii_case("gemini-default")
}

/// Display labels verified against real databases (tokscale #1116).
fn display_label_to_model_id(label: &str) -> Option<&'static str> {
    match label.trim() {
        "Gemini 3.5 Flash (Low)" => Some("gemini-3.5-flash-extra-low"),
        "Gemini 3.5 Flash (Medium)" => Some("gemini-3.5-flash-medium"),
        "Gemini 3.5 Flash (High)" => Some("gemini-3.5-flash-high"),
        _ => None,
    }
}

/// Antigravity machine ids → canonical model ids, from tokscale
/// `pricing/aliases.rs` (sources cited there: Antigravity Context Window
/// Monitor `models.ts@603e3ea`, live `agy models`). Matched case-insensitively.
const ALIASES: &[(&str, &str)] = &[
    ("model_placeholder_m26", "claude-opus-4-6"),
    ("model_placeholder_m35", "claude-sonnet-4-6"),
    ("model_placeholder_m36", "gemini-3.1-pro"),
    ("model_placeholder_m37", "gemini-3.1-pro"),
    ("model_placeholder_m16", "gemini-3.1-pro"),
    ("model_placeholder_m18", "gemini-3-flash-preview"),
    ("model_placeholder_m84", "gemini-3-flash-preview"),
    ("model_placeholder_m132", "gemini-3.5-flash-high"),
    ("model_placeholder_m133", "gemini-3.5-flash-high"),
    ("model_placeholder_m187", "gemini-3.5-flash-extra-low"),
    ("model_placeholder_m20", "gemini-3.5-flash-medium"),
    ("model_placeholder_m47", "gemini-3-flash-preview"),
    ("gemini-pro-default", "gemini-3.1-pro"),
    ("gemini-pro-agent", "gemini-3.1-pro"),
    ("gemini-3-flash-agent", "gemini-3.5-flash-high"),
    ("gemini-3-flash-b", "gemini-3.5-flash-high"),
    ("gemini-3-flash-a", "gemini-3.5-flash-high"),
    ("gemini-3-flash-c", "gemini-3-flash-preview"),
    ("gemini-3-flash", "gemini-3-flash-preview"),
    ("gemini-3.5-flash-low", "gemini-3.5-flash-medium"),
    ("gemini-3.1-pro-high", "gemini-3.1-pro"),
    ("gemini-3.1-pro-low", "gemini-3.1-pro"),
    ("gemini-3-pro-high", "gemini-3-pro"),
    ("gemini-3-pro-low", "gemini-3-pro"),
    // Gemini 4 orchestrator / worker ids (agy 1.5.x).
    ("gemini-flash-worker-agy", "gemini-4-hydrogen"),
    ("gemini-pro-orchestrator-neon", "gemini-4-neon"),
    ("gemini-pro-orchestrator-g1-pro", "gemini-4-argon"),
    ("gemini-pro-orchestrator-argon", "gemini-4-argon"),
    ("gemini-pro-orchestrator", "gemini-4-carbon"),
    ("model_placeholder_m669", "gemini-4-hydrogen"),
    ("model_placeholder_m537", "gemini-4-neon"),
    ("model_placeholder_m668", "gemini-4-argon"),
    ("model_placeholder_m681", "gemini-4-argon"),
    ("model_placeholder_m667", "gemini-4-carbon"),
    ("model_placeholder_m532", "gemini-4-neon"),
    ("model_placeholder_m533", "gemini-4-neon"),
    ("model_placeholder_m534", "gemini-4-neon"),
    ("model_placeholder_m535", "gemini-4-neon"),
    ("model_placeholder_m525", "gemini-4-hydrogen"),
    ("model_placeholder_m526", "gemini-4-hydrogen"),
    ("model_placeholder_m527", "gemini-4-hydrogen"),
    ("model_placeholder_m528", "gemini-4-hydrogen"),
    ("model_placeholder_m427", "gemini-4-carbon"),
    ("model_placeholder_m437", "gemini-4-carbon"),
    ("model_placeholder_m438", "gemini-4-carbon"),
    ("model_placeholder_m417", "gemini-4-argon"),
    ("model_placeholder_m418", "gemini-4-argon"),
    ("model_placeholder_m419", "gemini-4-argon"),
    // Claude models served through Antigravity.
    ("claude-opus-4-6-thinking", "claude-opus-4-6"),
    ("claude-sonnet-4-6-thinking", "claude-sonnet-4-6"),
    ("claude-opus-4.6-thinking", "claude-opus-4-6"),
    ("claude-sonnet-4.6-thinking", "claude-sonnet-4-6"),
    ("model_openai_gpt_oss_120b_medium", "gpt-oss-120b-medium"),
];

fn resolve_alias(model: &str) -> Option<&'static str> {
    let lower = model.trim().to_ascii_lowercase();
    ALIASES
        .iter()
        .find(|(from, _)| *from == lower)
        .map(|(_, to)| *to)
}

// ---------------------------------------------------------------------------
// Session metadata and step timestamps
// ---------------------------------------------------------------------------

struct TrajectoryMeta {
    created_ms: Option<i64>,
    workspace: Option<String>,
}

fn read_trajectory_meta(conn: &Connection) -> rusqlite::Result<TrajectoryMeta> {
    let mut meta = TrajectoryMeta {
        created_ms: None,
        workspace: None,
    };
    if !table_exists(conn, "trajectory_metadata_blob")? {
        return Ok(meta);
    }
    let blob: Option<Vec<u8>> = conn
        .query_row(
            "SELECT data FROM trajectory_metadata_blob LIMIT 1",
            [],
            |r| r.get::<_, Option<Vec<u8>>>(0),
        )
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            rusqlite::Error::InvalidColumnType(..) => Ok(None),
            e => Err(e),
        })?;
    if let Some(blob) = blob {
        meta.created_ms = message_field(&blob, 2)
            .and_then(proto_timestamp_ms)
            .filter(|&ms| ms > 0);
        meta.workspace = message_field(&blob, 1)
            .and_then(|folder| string_field(folder, 1))
            .and_then(file_uri_to_path)
            .and_then(|p| normalize_workspace(&p));
    }
    Ok(meta)
}

#[derive(Default)]
struct StepTimestamps {
    by_response_id: HashMap<String, i64>,
    by_gen_idx: HashMap<i64, i64>,
}

/// Modern agy dates turns in `steps` (`step_type = 15`, planner response):
/// `metadata.#1` timestamp, `#9.#11` response id, `#20.#3` generation index.
fn read_step_timestamps(conn: &Connection) -> rusqlite::Result<StepTimestamps> {
    let mut ts = StepTimestamps::default();
    if !table_exists(conn, "steps")? {
        return Ok(ts);
    }
    let mut stmt = match conn
        .prepare("SELECT metadata FROM steps WHERE step_type = 15 AND metadata IS NOT NULL")
    {
        Ok(s) => s,
        // A `steps` table of another shape: no step timestamps.
        Err(_) => return Ok(ts),
    };
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let Ok(blob) = row.get::<_, Vec<u8>>(0) else {
            continue;
        };
        let Some(ms) = message_field(&blob, 1)
            .and_then(proto_timestamp_ms)
            .filter(|&ms| ms > 0)
        else {
            continue;
        };
        if let Some(id) = message_field(&blob, 9)
            .and_then(|m| string_field(m, 11))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ts.by_response_id.insert(id.to_string(), ms);
        }
        if let Some(idx) = message_field(&blob, 20)
            .and_then(|m| varint_field(m, 3))
            .and_then(|i| i64::try_from(i).ok())
        {
            ts.by_gen_idx.insert(idx, ms);
        }
    }
    Ok(ts)
}

// ---------------------------------------------------------------------------
// Timestamps
// ---------------------------------------------------------------------------

/// Per-generation time from `chatModel.#9`: the explicit agy ≤ 1.1.17
/// `#9.#4` Timestamp, else the inferred agy 1.1.18 `#9.#10` reading.
fn generation_timestamp_ms_at(g9: &[u8], anchor: Option<i64>, now_ms: i64) -> Option<i64> {
    if let Some(ms) = message_field(g9, 4)
        .and_then(proto_timestamp_ms)
        .filter(|&ms| ms > 0)
    {
        return Some(ms);
    }
    // `#9.#2` only ever holds the unset sentinel; never consulted.
    message_field(g9, 10).and_then(|p| inferred_epoch_ms_at(p, anchor, now_ms))
}

/// Decode the 8 opaque agy 1.1.18 bytes as an epoch time. Candidates, most
/// structured first: a nested Timestamp; a nested message with the scalar in
/// field 1 (varint or fixed64); the raw bytes in either byte order. Every
/// reading must land in the session's own window, and without a decoded
/// session anchor nothing is inferred at all. See tokscale's
/// `inferred_epoch_ms` for the full rationale of the endianness contest.
fn inferred_epoch_ms_at(payload: &[u8], anchor: Option<i64>, now_ms: i64) -> Option<i64> {
    let window = session_window_ms(anchor?, now_ms)?;
    let accepted = |ms: &i64| window.contains(ms);

    if let Some(ms) =
        proto_timestamp_ms(payload).filter(|ms| plausible_epoch_ms(*ms) && accepted(ms))
    {
        return Some(ms);
    }
    if let Some(ms) = varint_field(payload, 1)
        .and_then(epoch_scalar_to_ms)
        .filter(accepted)
    {
        return Some(ms);
    }
    if let Some(ms) = fixed64_field(payload, 1)
        .and_then(epoch_scalar_to_ms)
        .filter(accepted)
    {
        return Some(ms);
    }
    let raw: [u8; 8] = payload.try_into().ok()?;
    // Settle byte order on unit ranges alone (clock-independent), then ask
    // whether the survivor belongs to this session. A big-endian reading in
    // a *finer* unit is the mirror of the little-endian one, not a rival.
    let le = epoch_scalar_with_unit(u64::from_le_bytes(raw));
    let be = epoch_scalar_with_unit(u64::from_be_bytes(raw));
    let settled = match (le, be) {
        (Some((_, l)), Some((_, b))) if l == b => Some(l),
        (Some((lu, l)), Some((bu, _))) if bu > lu => Some(l),
        (Some(_), Some(_)) => None,
        (Some((_, l)), None) => Some(l),
        (None, Some((_, b))) => Some(b),
        (None, None) => None,
    };
    settled.filter(accepted)
}

/// agy's int64 -1 "unset" marker.
const UNSET_TIME_SENTINEL: u64 = u64::MAX;

/// Declared coarsest-first; the derived `Ord` is the endianness tie-break.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EpochUnit {
    Seconds,
    Millis,
    Micros,
    Nanos,
}

fn epoch_scalar_with_unit(value: u64) -> Option<(EpochUnit, i64)> {
    if value == UNSET_TIME_SENTINEL {
        return None;
    }
    let v = i64::try_from(value).ok()?;
    [
        (EpochUnit::Seconds, v.checked_mul(1_000)),
        (EpochUnit::Millis, Some(v)),
        (EpochUnit::Micros, Some(v / 1_000)),
        (EpochUnit::Nanos, Some(v / 1_000_000)),
    ]
    .into_iter()
    .filter_map(|(u, ms)| ms.map(|ms| (u, ms)))
    .find(|&(_, ms)| plausible_epoch_ms(ms))
}

/// The unit ranges are disjoint over the plausible band, so the magnitude
/// names the unit.
fn epoch_scalar_to_ms(value: u64) -> Option<i64> {
    epoch_scalar_with_unit(value).map(|(_, ms)| ms)
}

/// 2020-01-01 ..= 2100-01-01, fixed (never the wall clock).
fn plausible_epoch_ms(ms: i64) -> bool {
    (1_577_836_800_000..=4_102_444_800_000).contains(&ms)
}

const SESSION_START_TOLERANCE_MS: i64 = 60 * 60 * 1_000;
const FUTURE_TOLERANCE_MS: i64 = 60 * 60 * 1_000;

fn session_window_ms(session_created: i64, now_ms: i64) -> Option<RangeInclusive<i64>> {
    if session_created <= 0 {
        return None;
    }
    Some(
        session_created.saturating_sub(SESSION_START_TOLERANCE_MS)
            ..=now_ms.saturating_add(FUTURE_TOLERANCE_MS),
    )
}

/// `{#1 seconds, #2 nanos}` → epoch ms; `None` on overflow or bad nanos.
fn proto_timestamp_ms(ts: &[u8]) -> Option<i64> {
    let seconds = i64::try_from(varint_field(ts, 1)?).ok()?;
    let nanos = i64::try_from(varint_field(ts, 2).unwrap_or(0)).ok()?;
    if !(0..=999_999_999).contains(&nanos) {
        return None;
    }
    seconds.checked_mul(1000)?.checked_add(nanos / 1_000_000)
}

// ---------------------------------------------------------------------------
// Workspace URIs
// ---------------------------------------------------------------------------

/// `file://` URI → path, percent-decoded. Handles `file:///posix`,
/// `file:///C:/win` and UNC `file://host/share`.
fn file_uri_to_path(uri: &str) -> Option<String> {
    let decoded = percent_decode(uri.strip_prefix("file://")?);
    let b = decoded.as_bytes();
    Some(if b.first() == Some(&b'/') {
        if b.len() >= 3 && b[2] == b':' {
            decoded[1..].to_string()
        } else {
            decoded
        }
    } else {
        format!("//{decoded}")
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Trim, collapse `//` (keeping a UNC prefix), drop a trailing `/` (but not
/// from a root).
fn normalize_workspace(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    let unc = t.starts_with("//");
    let mut body = t.trim_start_matches('/').to_string();
    while body.contains("//") {
        body = body.replace("//", "/");
    }
    let mut s = if unc {
        format!("//{body}")
    } else if t.starts_with('/') {
        format!("/{body}")
    } else {
        body
    };
    let root_len = if unc {
        2
    } else if s.len() >= 3 && s.as_bytes()[1] == b':' {
        3
    } else {
        1
    };
    while s.len() > root_len && s.ends_with('/') {
        s.pop();
    }
    Some(s)
}

#[cfg(test)]
mod tests;
