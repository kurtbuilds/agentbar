//! SQLite archive. One database is shared by the CLI and the app;
//! it is opened in WAL mode with a busy timeout so concurrent readers never
//! block. Writers are serialized by the ingest engine's lock file.
//!
//! Two handles open the same database:
//! - [`Store`]: the single **writer** connection, owned by the ingest
//!   [`crate::Engine`] (ingest, settings, source management, pricing).
//! - [`Reader`]: a cheap-to-clone, `Send + Sync` **query** handle with its own
//!   read-only connections, so UI queries never wait behind an ingest
//!   (WAL lets readers run concurrently with the writer).
//!
//! All SQL lives in this module; the aggregation layer only sees the
//! pre-aggregated results of [`Queries`].
//!
//! The store is the permanent archive: events are only removed by an explicit
//! [`Store::delete_source_data`], or by [`Store::delete_events_from_files`]
//! when a rebuild re-derives them from logs that are still on disk.
//!
//! Every row records its provenance ([`Origin`]): the machine that owns it
//! and a hash of the local log it was read from.

mod cursor;
mod merge;
mod migrations;
mod prices;
mod queries;
mod reader;
mod reprice;
mod sync;

use crate::model::{SourceKind, TokenBreakdown, UsageEvent};
use crate::pricing::Pricing;
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub use cursor::FileCursor;
pub use merge::merge_tokens;
pub use migrations::SCHEMA_VERSION;
pub use queries::{BUCKET_MS, Bucket, ModelBucket, ModelTotal, ProjectTotal, Queries};
pub use reader::Reader;

/// How long a connection waits on a locked database before failing.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("database schema version {found} is newer than supported version {supported}")]
    SchemaTooNew { found: u32, supported: u32 },
    #[error("corrupt database: {0}")]
    Corrupt(String),
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// A row of the `source` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRow {
    pub kind: SourceKind,
    pub display_name: String,
    pub enabled: bool,
    /// Unix ms when any of the source's roots was first seen on disk.
    pub detected_at: Option<i64>,
}

/// An event ready to be stored: the parser's [`UsageEvent`] plus the project
/// the ingest engine resolved from its `cwd` and the version of the parser
/// that produced it (see the merge rules on [`Store::upsert_events`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventRecord {
    pub event: UsageEvent,
    pub project: Option<String>,
    /// [`crate::SourceParser::parser_version`] of the producing parser.
    pub parser_version: u32,
}

/// A stored `usage_event` row.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredEvent {
    pub source: SourceKind,
    pub dedup_key: String,
    pub ts_ms: i64,
    pub model: String,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub project: Option<String>,
    pub tokens: TokenBreakdown,
    /// `None` = unpriced (unknown model) or not yet priced.
    pub cost_usd: Option<f64>,
    /// Price table version `cost_usd` was computed with; `None` = not yet priced.
    pub price_version: Option<i64>,
    /// Version of the parser that produced the stored values (0 = written
    /// before parser versions were recorded).
    pub parser_version: u32,
    /// Machine that owns (archives) the row; see [`Origin`].
    pub origin_machine: Option<String>,
    /// Hash of the local log the row came from; `None` for imported rows.
    pub origin_file: Option<String>,
}

/// Provenance of a batch of events: who owns them and which
/// local log they were read from. Merged into stored rows by the rules in
/// the `merge` module (smallest machine id wins; first file is kept).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Origin {
    /// Claimed owner. `None` leaves the stored owner unchanged.
    pub machine: Option<String>,
    /// [`crate::ingest::origin_file_hash`] of the log; `None` for rows that
    /// did not come from a local log (e.g. archive imports).
    pub file: Option<String>,
}

/// Where a database lives; readers open the same target.
#[derive(Debug, Clone)]
pub(crate) enum Target {
    File(PathBuf),
    /// A named shared-cache in-memory database (`file:…?mode=memory&cache=shared`).
    Memory(String),
}

pub struct Store {
    conn: Connection,
    target: Target,
    /// `setting.machine_id`, created by migration v3.
    machine_id: String,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("target", &self.target)
            .finish()
    }
}

fn to_db(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn from_db(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// Token counts as they will be stored (each field capped at `i64::MAX`).
fn clamp_tokens(t: &TokenBreakdown) -> TokenBreakdown {
    let c = |n: u64| from_db(to_db(n));
    TokenBreakdown {
        input: c(t.input),
        output: c(t.output),
        reasoning: c(t.reasoning),
        cache_read: c(t.cache_read),
        cache_write_5m: c(t.cache_write_5m),
        cache_write_1h: c(t.cache_write_1h),
    }
}

/// Column list matching [`stored_event_from_row`].
const EVENT_COLUMNS: &str = "source_id, dedup_key, ts_utc, model, session_id, cwd, \
     project, input, output, reasoning, cache_read, cache_write_5m, cache_write_1h, cost_usd, \
     price_version, parser_version, origin_machine, origin_file";

fn stored_event_from_row(r: &Row<'_>) -> rusqlite::Result<StoredEvent> {
    let source_id: String = r.get(0)?;
    let source = SourceKind::from_id(&source_id).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unknown source id {source_id:?}").into(),
        )
    })?;
    Ok(StoredEvent {
        source,
        dedup_key: r.get(1)?,
        ts_ms: r.get(2)?,
        model: r.get(3)?,
        session_id: r.get(4)?,
        cwd: r.get(5)?,
        project: r.get(6)?,
        tokens: TokenBreakdown {
            input: from_db(r.get(7)?),
            output: from_db(r.get(8)?),
            reasoning: from_db(r.get(9)?),
            cache_read: from_db(r.get(10)?),
            cache_write_5m: from_db(r.get(11)?),
            cache_write_1h: from_db(r.get(12)?),
        },
        cost_usd: r.get(13)?,
        price_version: r.get(14)?,
        parser_version: u32::try_from(r.get::<_, i64>(15)?).unwrap_or(0),
        origin_machine: r.get(16)?,
        origin_file: r.get(17)?,
    })
}

/// Switch `conn`'s database to WAL. While another connection is switching
/// a fresh database at the same moment, SQLite can report `SQLITE_BUSY`
/// without consulting the busy handler, so that case is retried here until
/// [`BUSY_TIMEOUT`].
fn enable_wal(conn: &Connection) -> Result<()> {
    let deadline = std::time::Instant::now() + BUSY_TIMEOUT;
    loop {
        // journal_mode returns a row, so it can't go through execute_batch.
        match conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0)) {
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            other => return other.map(drop).map_err(Into::into),
        }
    }
}

fn configure(conn: &Connection) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")?;
    Ok(())
}

impl Store {
    /// Open (creating if needed) the database at `path`, creating parent
    /// directories, enabling WAL and running migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Store> {
        let path = path.as_ref();
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|source| StoreError::Io {
                path: dir.to_path_buf(),
                source,
            })?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        enable_wal(&conn)?;
        Self::init(conn, Target::File(path.to_path_buf()))
    }

    /// A private in-memory database (tests, previews). It is a named
    /// shared-cache database so [`Store::reader`] can open it too; it lives
    /// while any connection to it (the store or a reader) is open.
    pub fn open_in_memory() -> Result<Store> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let uri = format!(
            "file:agentbar-mem-{}-{}?mode=memory&cache=shared",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let conn = Connection::open(&uri)?;
        Self::init(conn, Target::Memory(uri))
    }

    fn init(mut conn: Connection, target: Target) -> Result<Store> {
        configure(&conn)?;
        migrations::migrate(&mut conn)?;
        let machine_id = get_kv(&conn, "setting", MACHINE_ID_KEY)?
            .filter(|id| !id.is_empty())
            .ok_or_else(|| StoreError::Corrupt("missing setting machine_id".into()))?;
        let store = Store {
            conn,
            target,
            machine_id,
        };
        store.seed_sources()?;
        Ok(store)
    }

    /// Database file path; `None` for in-memory stores.
    pub fn path(&self) -> Option<&Path> {
        match &self.target {
            Target::File(p) => Some(p),
            Target::Memory(_) => None,
        }
    }

    /// This database's random machine id,
    /// created once when the database is first created. A database restored
    /// from scratch gets a new id.
    pub fn machine_id(&self) -> &str {
        &self.machine_id
    }

    /// The [`Origin`] of rows ingested here from the log hashed as `file`.
    pub fn local_origin(&self, file: Option<String>) -> Origin {
        Origin {
            machine: Some(self.machine_id.clone()),
            file,
        }
    }

    /// A new query handle on the same database (see [`Reader`]).
    pub fn reader(&self) -> Result<Reader> {
        Reader::open_target(self.target.clone())
    }

    pub fn schema_version(&self) -> Result<u32> {
        let v = self.meta("schema_version")?.unwrap_or_default();
        v.parse()
            .map_err(|_| StoreError::Corrupt(format!("bad schema_version {v:?}")))
    }

    fn seed_sources(&self) -> Result<()> {
        let mut stmt = self.conn.prepare(
            "INSERT INTO source (id, kind, display_name) VALUES (?1, ?1, ?2)
             ON CONFLICT(id) DO NOTHING",
        )?;
        for k in SourceKind::ALL {
            stmt.execute(params![k.id(), k.display_name()])?;
        }
        Ok(())
    }

    // ---- sources -------------------------------------------------------

    /// All known sources, in [`SourceKind::ALL`] order.
    pub fn sources(&self) -> Result<Vec<SourceRow>> {
        queries::sources(&self.conn)
    }

    pub fn source(&self, kind: SourceKind) -> Result<SourceRow> {
        self.sources()?
            .into_iter()
            .find(|r| r.kind == kind)
            .ok_or_else(|| StoreError::Corrupt(format!("missing source row {kind}")))
    }

    pub fn enabled_sources(&self) -> Result<Vec<SourceKind>> {
        queries::enabled_sources(&self.conn)
    }

    pub fn is_enabled(&self, kind: SourceKind) -> Result<bool> {
        Ok(self.source(kind)?.enabled)
    }

    pub fn set_source_enabled(&self, kind: SourceKind, enabled: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE source SET enabled = ?2 WHERE id = ?1",
            params![kind.id(), enabled],
        )?;
        Ok(())
    }

    /// Rename a source. An empty name restores the default display name.
    pub fn rename_source(&self, kind: SourceKind, name: &str) -> Result<()> {
        let name = name.trim();
        let name = if name.is_empty() {
            kind.display_name()
        } else {
            name
        };
        self.conn.execute(
            "UPDATE source SET display_name = ?2 WHERE id = ?1",
            params![kind.id(), name],
        )?;
        Ok(())
    }

    /// Record that the source was found on disk. Only the first call sets
    /// `detected_at`; returns `true` if this call did (newly detected).
    pub fn mark_detected(&self, kind: SourceKind, now_ms: i64) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE source SET detected_at = ?2 WHERE id = ?1 AND detected_at IS NULL",
            params![kind.id(), now_ms],
        )?;
        Ok(n > 0)
    }

    /// Delete every stored event and file cursor of `kind`. The source row and its settings are kept; if the
    /// source is re-enabled, its current logs are ingested from scratch.
    /// Returns the number of events deleted.
    ///
    /// Prefer [`crate::Engine::delete_source_data`], which holds the ingest
    /// lock so a concurrent ingest cannot re-add rows mid-delete.
    pub fn delete_source_data(&self, kind: SourceKind) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let n = tx.execute("DELETE FROM usage_event WHERE source_id = ?1", [kind.id()])?;
        tx.execute("DELETE FROM file_cursor WHERE source_id = ?1", [kind.id()])?;
        tx.execute(
            "DELETE FROM remote_rollup WHERE source_id = ?1",
            [kind.id()],
        )?;
        tx.commit()?;
        Ok(n as u64)
    }

    // ---- events --------------------------------------------------------

    /// Insert or merge events in one transaction, leaving new or changed
    /// rows unpriced (`cost_usd`/`price_version` NULL) for [`Store::reprice`].
    /// Returns the number of rows inserted or changed.
    ///
    /// Duplicates of a stored `(source, dedup_key)` combine according to the
    /// parser versions (newer replaces, equal merges, older is ignored); see
    /// [`merge_tokens`] and the `merge` module docs for the exact rules.
    ///
    /// The rows are claimed by this machine with no origin file (see
    /// [`Store::upsert_events_from`]).
    pub fn upsert_events(&self, events: &[EventRecord]) -> Result<u64> {
        self.upsert_events_from(events, &self.local_origin(None))
    }

    /// [`Store::upsert_events`] with an explicit provenance.
    pub fn upsert_events_from(&self, events: &[EventRecord], origin: &Origin) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let changed = upsert_events_in(&tx, events, None, origin)?;
        tx.commit()?;
        Ok(changed)
    }

    /// Delete the events of `source` whose `origin_file` is one of `files`
    /// (hashes from [`crate::ingest::origin_file_hash`]), together with all
    /// of the source's file cursors, in one transaction. Rows from other
    /// files, and rows with no origin file, are kept. Returns the number of
    /// events deleted.
    ///
    /// Used by [`crate::Engine::rebuild_source`], which holds the ingest lock.
    pub fn delete_events_from_files(
        &self,
        source: SourceKind,
        files: &std::collections::HashSet<String>,
    ) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let rowids: Vec<i64> = {
            let mut stmt = tx.prepare(
                "SELECT rowid, origin_file FROM usage_event
                 WHERE source_id = ?1 AND origin_file IS NOT NULL",
            )?;
            let rows = stmt.query_map([source.id()], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (rowid, file) = row?;
                if files.contains(&file) {
                    out.push(rowid);
                }
            }
            out
        };
        {
            let mut delete = tx.prepare("DELETE FROM usage_event WHERE rowid = ?1")?;
            for rowid in &rowids {
                delete.execute([rowid])?;
            }
        }
        tx.execute(
            "DELETE FROM file_cursor WHERE source_id = ?1",
            [source.id()],
        )?;
        tx.commit()?;
        Ok(rowids.len() as u64)
    }

    pub fn get_event(&self, source: SourceKind, dedup_key: &str) -> Result<Option<StoredEvent>> {
        get_event_in(&self.conn, source, dedup_key)
    }

    pub fn event_count(&self, source: Option<SourceKind>) -> Result<u64> {
        queries::event_count(&self.conn, source)
    }

    /// `(min ts, max ts)` of a source's stored events.
    pub fn event_ts_bounds(&self, source: SourceKind) -> Result<Option<(i64, i64)>> {
        queries::ts_bounds(&self.conn, &[source])
    }

    // ---- settings & meta ----------------------------------------------

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        get_kv(&self.conn, "setting", key)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        set_kv(&self.conn, "setting", key, value)
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM setting WHERE key = ?1", [key])?;
        Ok(())
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        get_kv(&self.conn, "meta", key)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        set_kv(&self.conn, "meta", key, value)
    }

    /// Distinct non-empty cwds of rows this machine owns.
    pub(crate) fn local_cwds(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT DISTINCT cwd FROM usage_event \
             WHERE origin_machine = ?1 AND cwd IS NOT NULL AND cwd != ''",
        )?;
        let rows = st.query_map(params![self.machine_id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Distinct cwds of rows this machine owns whose project is the cwd
    /// itself (it resolved to no repository).
    pub(crate) fn local_self_project_cwds(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT DISTINCT cwd FROM usage_event \
             WHERE origin_machine = ?1 AND cwd IS NOT NULL AND cwd != '' AND project = cwd",
        )?;
        let rows = st.query_map(params![self.machine_id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Distinct non-empty projects of all rows.
    pub(crate) fn distinct_projects(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT DISTINCT project FROM usage_event WHERE project IS NOT NULL AND project != ''",
        )?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Set the project of every row this machine owns, by cwd, in one
    /// transaction. Rows whose project is already right are left alone.
    pub(crate) fn set_local_projects(&self, projects: &[(String, String)]) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let mut n = 0;
        {
            let mut st = tx.prepare(
                "UPDATE usage_event SET project = ?3 \
                 WHERE origin_machine = ?1 AND cwd = ?2 AND project IS NOT ?3",
            )?;
            for (cwd, project) in projects {
                n += st.execute(params![self.machine_id, cwd, project])? as u64;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    #[cfg(test)]
    pub(crate) fn delete_meta_for_test(&self, key: &str) {
        self.conn
            .execute("DELETE FROM meta WHERE key = ?1", params![key])
            .unwrap();
    }

    /// Run `sql` directly (test fixtures only).
    #[cfg(test)]
    pub(crate) fn exec(&self, sql: &str, p: impl rusqlite::Params) -> Result<usize> {
        Ok(self.conn.execute(sql, p)?)
    }

    #[cfg(test)]
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }
}

fn get_event_in(
    conn: &Connection,
    source: SourceKind,
    dedup_key: &str,
) -> Result<Option<StoredEvent>> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {EVENT_COLUMNS} FROM usage_event WHERE source_id = ?1 AND dedup_key = ?2"
        ))?
        .query_row(params![source.id(), dedup_key], stored_event_from_row)
        .optional()?)
}

/// The `setting` key of [`Store::machine_id`].
pub const MACHINE_ID_KEY: &str = "machine_id";

/// Upsert `events` on `conn` (inside the caller's transaction). With
/// `pricing`, every inserted or changed row is priced in the same statement,
/// so committed rows always carry a cost; without it they are left NULL.
/// `origin` is merged into every row's provenance (see [`Origin`]).
pub(crate) fn upsert_events_in(
    conn: &Connection,
    events: &[EventRecord],
    pricing: Option<&Pricing>,
    origin: &Origin,
) -> Result<u64> {
    let mut insert = conn.prepare_cached(
        "INSERT INTO usage_event (source_id, dedup_key, ts_utc, model, session_id, cwd, project,
            input, output, reasoning, cache_read, cache_write_5m, cache_write_1h,
            cost_usd, price_version, parser_version, origin_machine, origin_file)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
            ?18)",
    )?;
    let mut update = conn.prepare_cached(
        "UPDATE usage_event SET ts_utc = ?3, model = ?4, session_id = ?5, cwd = ?6, project = ?7,
            input = ?8, output = ?9, reasoning = ?10, cache_read = ?11, cache_write_5m = ?12,
            cache_write_1h = ?13, cost_usd = ?14, price_version = ?15, parser_version = ?16,
            origin_machine = ?17, origin_file = ?18
         WHERE source_id = ?1 AND dedup_key = ?2",
    )?;
    let price = |model: &str, tokens: &TokenBreakdown| match pricing {
        Some(p) => (p.cost(model, tokens), Some(p.version())),
        None => (None, None),
    };
    let mut changed = 0u64;
    for rec in events {
        let mut rec = std::borrow::Cow::Borrowed(rec);
        let clamped = clamp_tokens(&rec.event.tokens);
        if clamped != rec.event.tokens {
            rec.to_mut().event.tokens = clamped;
        }
        let stored = get_event_in(conn, rec.event.source, &rec.event.dedup_key)?;
        let row = match merge::decide(stored.as_ref(), &rec) {
            merge::Outcome::Insert => {
                let e = &rec.event;
                let (cost, version) = price(&e.model, &e.tokens);
                let t = &e.tokens;
                insert.execute(params![
                    e.source.id(),
                    e.dedup_key,
                    e.ts_ms,
                    e.model,
                    e.session_id,
                    e.cwd,
                    rec.project,
                    to_db(t.input),
                    to_db(t.output),
                    to_db(t.reasoning),
                    to_db(t.cache_read),
                    to_db(t.cache_write_5m),
                    to_db(t.cache_write_1h),
                    cost,
                    version,
                    i64::from(rec.parser_version),
                    origin.machine,
                    origin.file,
                ])?;
                changed += 1;
                continue;
            }
            merge::Outcome::Update(row) => *row,
            merge::Outcome::Unchanged => match &stored {
                Some(old) => old.clone(),
                None => continue,
            },
        };
        let old = stored.expect("update implies a stored row");
        let mut row = row;
        merge::merge_origin(&mut row, origin);
        if row == old {
            continue;
        }
        let (cost, version) =
            if row.tokens == old.tokens && row.model == old.model && old.price_version.is_some() {
                (old.cost_usd, old.price_version)
            } else {
                price(&row.model, &row.tokens)
            };
        let t = &row.tokens;
        update.execute(params![
            row.source.id(),
            row.dedup_key,
            row.ts_ms,
            row.model,
            row.session_id,
            row.cwd,
            row.project,
            to_db(t.input),
            to_db(t.output),
            to_db(t.reasoning),
            to_db(t.cache_read),
            to_db(t.cache_write_5m),
            to_db(t.cache_write_1h),
            cost,
            version,
            i64::from(row.parser_version),
            row.origin_machine,
            row.origin_file,
        ])?;
        changed += 1;
    }
    Ok(changed)
}

pub(crate) fn get_kv(conn: &Connection, table: &str, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            &format!("SELECT value FROM {table} WHERE key = ?1"),
            [key],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn set_kv(conn: &Connection, table: &str, key: &str, value: &str) -> Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO {table} (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value"
        ),
        params![key, value],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
