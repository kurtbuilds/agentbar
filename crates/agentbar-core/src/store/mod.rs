//! SQLite archive (SPEC.md §4). One database is shared by the CLI and the app;
//! it is opened in WAL mode with a busy timeout so concurrent readers never
//! block. Writers are serialized by the ingest engine's lock file.
//!
//! The store is the permanent archive: events are only removed by an explicit
//! [`Store::delete_source_data`].

mod cursor;
mod migrations;
mod reprice;

use crate::model::{SourceKind, TokenBreakdown, UsageEvent};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use cursor::FileCursor;
pub use migrations::SCHEMA_VERSION;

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
/// the ingest engine resolved from its `cwd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventRecord {
    pub event: UsageEvent,
    pub project: Option<String>,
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
}

pub struct Store {
    pub(crate) conn: Connection,
    path: Option<PathBuf>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("path", &self.path).finish()
    }
}

fn to_db(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn from_db(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// Column list matching [`stored_event_from_row`].
pub(crate) const EVENT_COLUMNS: &str = "source_id, dedup_key, ts_utc, model, session_id, cwd, \
     project, input, output, reasoning, cache_read, cache_write_5m, cache_write_1h, cost_usd, \
     price_version";

pub(crate) fn stored_event_from_row(r: &Row<'_>) -> rusqlite::Result<StoredEvent> {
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
    })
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
        // journal_mode returns a row, so it can't go through execute_batch.
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        Self::init(conn, Some(path.to_path_buf()))
    }

    /// A private in-memory database (tests, previews).
    pub fn open_in_memory() -> Result<Store> {
        Self::init(Connection::open_in_memory()?, None)
    }

    fn init(mut conn: Connection, path: Option<PathBuf>) -> Result<Store> {
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")?;
        migrations::migrate(&mut conn)?;
        let store = Store { conn, path };
        store.seed_sources()?;
        Ok(store)
    }

    /// Database file path; `None` for in-memory stores.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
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
        let mut stmt = self
            .conn
            .prepare("SELECT id, display_name, enabled, detected_at FROM source")?;
        let mut rows: Vec<SourceRow> = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })?
            .filter_map(|row| match row {
                Ok((id, display_name, enabled, detected_at)) => {
                    SourceKind::from_id(&id).map(|kind| {
                        Ok(SourceRow {
                            kind,
                            display_name,
                            enabled,
                            detected_at,
                        })
                    })
                }
                Err(e) => Some(Err(e)),
            })
            .collect::<rusqlite::Result<_>>()?;
        rows.sort_by_key(|r| r.kind);
        Ok(rows)
    }

    pub fn source(&self, kind: SourceKind) -> Result<SourceRow> {
        self.sources()?
            .into_iter()
            .find(|r| r.kind == kind)
            .ok_or_else(|| StoreError::Corrupt(format!("missing source row {kind}")))
    }

    pub fn enabled_sources(&self) -> Result<Vec<SourceKind>> {
        Ok(self
            .sources()?
            .into_iter()
            .filter(|r| r.enabled)
            .map(|r| r.kind)
            .collect())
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

    /// Delete every stored event and file cursor of `kind` (SPEC §9.5
    /// "Delete stored data"). The source row and its settings are kept; if the
    /// source is re-enabled, its current logs are ingested from scratch.
    /// Returns the number of events deleted.
    pub fn delete_source_data(&self, kind: SourceKind) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let n = tx.execute("DELETE FROM usage_event WHERE source_id = ?1", [kind.id()])?;
        tx.execute("DELETE FROM file_cursor WHERE source_id = ?1", [kind.id()])?;
        tx.commit()?;
        Ok(n as u64)
    }

    // ---- events --------------------------------------------------------

    /// Insert or merge events in one transaction. Returns the number of rows
    /// inserted or changed.
    ///
    /// Merge rules for an existing `(source, dedup_key)`:
    /// - token columns: per-field `MAX` (streaming duplicates, re-parses);
    /// - `ts_utc`: `MIN` (the earliest sighting of the call);
    /// - `model`, `session_id`, `cwd`, `project`: existing non-null value is
    ///   kept, otherwise the new one is taken;
    /// - if any token count grew, `cost_usd`/`price_version` are reset to NULL
    ///   so the pricing pass recomputes them.
    pub fn upsert_events(&self, events: &[EventRecord]) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let changed = upsert_events_in(&tx, events)?;
        tx.commit()?;
        Ok(changed)
    }

    pub fn get_event(&self, source: SourceKind, dedup_key: &str) -> Result<Option<StoredEvent>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {EVENT_COLUMNS} FROM usage_event WHERE source_id = ?1 AND dedup_key = ?2"
                ),
                params![source.id(), dedup_key],
                stored_event_from_row,
            )
            .optional()?)
    }

    pub fn event_count(&self, source: Option<SourceKind>) -> Result<u64> {
        let n: i64 = match source {
            Some(k) => self.conn.query_row(
                "SELECT COUNT(*) FROM usage_event WHERE source_id = ?1",
                [k.id()],
                |r| r.get(0),
            )?,
            None => self
                .conn
                .query_row("SELECT COUNT(*) FROM usage_event", [], |r| r.get(0))?,
        };
        Ok(n as u64)
    }

    /// `(min ts, max ts)` of a source's stored events.
    pub fn event_ts_bounds(&self, source: SourceKind) -> Result<Option<(i64, i64)>> {
        let (lo, hi): (Option<i64>, Option<i64>) = self.conn.query_row(
            "SELECT MIN(ts_utc), MAX(ts_utc) FROM usage_event WHERE source_id = ?1",
            [source.id()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(lo.zip(hi))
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
}

pub(crate) fn upsert_events_in(conn: &Connection, events: &[EventRecord]) -> Result<u64> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO usage_event (source_id, dedup_key, ts_utc, model, session_id, cwd, project,
            input, output, reasoning, cache_read, cache_write_5m, cache_write_1h)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(source_id, dedup_key) DO UPDATE SET
            ts_utc = MIN(ts_utc, excluded.ts_utc),
            model = COALESCE(NULLIF(model, ''), excluded.model),
            session_id = COALESCE(session_id, excluded.session_id),
            cwd = COALESCE(cwd, excluded.cwd),
            project = COALESCE(project, excluded.project),
            cost_usd = CASE WHEN excluded.input > input OR excluded.output > output
                OR excluded.reasoning > reasoning OR excluded.cache_read > cache_read
                OR excluded.cache_write_5m > cache_write_5m
                OR excluded.cache_write_1h > cache_write_1h
                THEN NULL ELSE cost_usd END,
            price_version = CASE WHEN excluded.input > input OR excluded.output > output
                OR excluded.reasoning > reasoning OR excluded.cache_read > cache_read
                OR excluded.cache_write_5m > cache_write_5m
                OR excluded.cache_write_1h > cache_write_1h
                THEN NULL ELSE price_version END,
            input = MAX(input, excluded.input),
            output = MAX(output, excluded.output),
            reasoning = MAX(reasoning, excluded.reasoning),
            cache_read = MAX(cache_read, excluded.cache_read),
            cache_write_5m = MAX(cache_write_5m, excluded.cache_write_5m),
            cache_write_1h = MAX(cache_write_1h, excluded.cache_write_1h)
         WHERE excluded.ts_utc < ts_utc
            OR excluded.input > input OR excluded.output > output
            OR excluded.reasoning > reasoning OR excluded.cache_read > cache_read
            OR excluded.cache_write_5m > cache_write_5m
            OR excluded.cache_write_1h > cache_write_1h
            OR (session_id IS NULL AND excluded.session_id IS NOT NULL)
            OR (cwd IS NULL AND excluded.cwd IS NOT NULL)
            OR (project IS NULL AND excluded.project IS NOT NULL)
            OR (model = '' AND excluded.model != '')",
    )?;
    let mut changed = 0u64;
    for rec in events {
        let e = &rec.event;
        let t = &e.tokens;
        changed += stmt.execute(params![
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
        ])? as u64;
    }
    Ok(changed)
}

fn get_kv(conn: &Connection, table: &str, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            &format!("SELECT value FROM {table} WHERE key = ?1"),
            [key],
            |r| r.get(0),
        )
        .optional()?)
}

fn set_kv(conn: &Connection, table: &str, key: &str, value: &str) -> Result<()> {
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
