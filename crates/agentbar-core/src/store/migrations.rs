//! Versioned schema migrations. `meta.schema_version` records the number of
//! migrations applied; each entry of [`MIGRATIONS`] runs exactly once, in its
//! own transaction, in order. Never edit a shipped migration — append a new one.

use super::StoreError;
use rusqlite::{Connection, OptionalExtension};

/// Migration `i` (0-based) upgrades the schema from version `i` to `i + 1`.
pub(super) const MIGRATIONS: &[&str] = &[
    // v1 — SPEC.md §4, plus two additive columns:
    // - usage_event.cwd: the raw working directory, kept so project attribution
    //   can be recomputed later without re-reading (possibly deleted) logs.
    // - file_cursor.companion_mtime_ns: max mtime of a Rewritable file's
    //   companion paths (e.g. SQLite `-wal`), for change detection.
    r#"
    CREATE TABLE source (
        id TEXT PRIMARY KEY,
        kind TEXT NOT NULL,
        display_name TEXT NOT NULL,
        enabled INTEGER NOT NULL DEFAULT 1,
        detected_at INTEGER
    );

    CREATE TABLE usage_event (
        source_id TEXT NOT NULL,
        dedup_key TEXT NOT NULL,
        ts_utc INTEGER NOT NULL,
        model TEXT NOT NULL,
        session_id TEXT,
        cwd TEXT,
        project TEXT,
        input INTEGER NOT NULL,
        output INTEGER NOT NULL,
        reasoning INTEGER NOT NULL,
        cache_read INTEGER NOT NULL,
        cache_write_5m INTEGER NOT NULL,
        cache_write_1h INTEGER NOT NULL,
        cost_usd REAL,
        price_version INTEGER,
        PRIMARY KEY (source_id, dedup_key)
    );
    CREATE INDEX usage_event_ts ON usage_event(ts_utc);

    CREATE TABLE file_cursor (
        path TEXT PRIMARY KEY,
        source_id TEXT NOT NULL,
        size INTEGER,
        mtime_ns INTEGER,
        inode INTEGER,
        byte_offset INTEGER,
        parser_version INTEGER NOT NULL,
        state BLOB,
        companion_mtime_ns INTEGER
    );
    CREATE INDEX file_cursor_source ON file_cursor(source_id);

    CREATE TABLE price (
        model TEXT PRIMARY KEY,
        input REAL, output REAL, cache_read REAL,
        cache_write_5m REAL, cache_write_1h REAL,
        tiers TEXT, source TEXT, version INTEGER
    );

    CREATE TABLE setting (key TEXT PRIMARY KEY, value TEXT);
    "#,
];

pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

pub(super) fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);")?;
    let current: u32 = match conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        None => 0,
        Some(v) => v
            .parse()
            .map_err(|_| StoreError::Corrupt(format!("bad schema_version {v:?}")))?,
    };
    if current > SCHEMA_VERSION {
        return Err(StoreError::SchemaTooNew {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [(i as u32 + 1).to_string()],
        )?;
        tx.commit()?;
    }
    Ok(())
}
