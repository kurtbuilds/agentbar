//! Versioned schema migrations. `meta.schema_version` records the number of
//! migrations applied; each entry of [`MIGRATIONS`] runs exactly once, in
//! order, inside one write transaction (see [`migrate`]). Never edit a shipped migration — append a new one.

use super::StoreError;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

/// Migration `i` (0-based) upgrades the schema from version `i` to `i + 1`.
pub(super) const MIGRATIONS: &[&str] = &[
    // v1 — the base schema, plus two additive columns:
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
    // v2 — review fixes (A6):
    // - usage_event.parser_version: the version of the parser that produced
    //   the stored values. A newer parser replaces a row instead of merging
    //   into it (see `store::merge`). Rows from v1 databases are version 0.
    // - (source_id, ts_utc) index: every query filters on source, then time.
    //   It supersedes the ts-only index.
    // - partial index of unpriced rows, so the per-ingest pricing pass does
    //   not scan the whole table.
    // - file_cursor.prefix_hash: fingerprint of the bytes before
    //   `byte_offset`, checked before resuming an AppendOnly file.
    r#"
    ALTER TABLE usage_event ADD COLUMN parser_version INTEGER NOT NULL DEFAULT 0;
    DROP INDEX IF EXISTS usage_event_ts;
    CREATE INDEX usage_event_source_ts ON usage_event(source_id, ts_utc, input, output,
        reasoning, cache_read, cache_write_5m, cache_write_1h, cost_usd);
    CREATE INDEX usage_event_unpriced ON usage_event(source_id) WHERE price_version IS NULL;
    ALTER TABLE file_cursor ADD COLUMN prefix_hash INTEGER;
    "#,
    // v3 — provenance for the archive:
    // - setting `machine_id`: a random UUID v4, created once, here, so every
    //   database has one before any row needs it.
    // - usage_event.origin_machine: the machine that owns (exports) the row.
    //   Rows that already exist were ingested on this machine.
    // - usage_event.origin_file: hash of the canonical path of the log the
    //   row was last ingested from (`ingest::origin_file_hash`); NULL for
    //   rows that did not come from a local log (archive imports, legacy
    //   rows until their file is re-parsed).
    r#"
    INSERT INTO setting (key, value)
    SELECT 'machine_id',
        lower(hex(randomblob(4))) || '-' || lower(hex(randomblob(2))) || '-4' ||
        substr(lower(hex(randomblob(2))), 2) || '-' ||
        substr('89ab', 1 + (abs(random()) % 4), 1) || substr(lower(hex(randomblob(2))), 2) ||
        '-' || lower(hex(randomblob(6)))
    WHERE NOT EXISTS (SELECT 1 FROM setting WHERE key = 'machine_id');
    ALTER TABLE usage_event ADD COLUMN origin_machine TEXT;
    ALTER TABLE usage_event ADD COLUMN origin_file TEXT;
    UPDATE usage_event SET origin_machine = (SELECT value FROM setting WHERE key = 'machine_id');
    "#,
    // v4 — archive push: `archive_dirty_month` lists the
    // UTC months ('YYYY-MM') whose snapshot of this machine's rows is stale.
    // Triggers mark a month whenever a row this machine owns (before or
    // after the change) is inserted, deleted, or has an archived column
    // changed. Cost columns and origin_file are not archived, so repricing
    // does not dirty anything. Existing owned rows are marked once here, so
    // the first push exports all of them. The month expression must match
    // `store::archive::MONTH_OF_TS`.
    r#"
    CREATE TABLE archive_dirty_month (month TEXT PRIMARY KEY);

    CREATE TRIGGER usage_event_archive_insert AFTER INSERT ON usage_event
    WHEN NEW.origin_machine = (SELECT value FROM setting WHERE key = 'machine_id')
    BEGIN
        INSERT OR IGNORE INTO archive_dirty_month (month)
        VALUES (strftime('%Y-%m', NEW.ts_utc / 1000, 'unixepoch'));
    END;

    CREATE TRIGGER usage_event_archive_update AFTER UPDATE OF ts_utc, model, session_id, cwd,
        project, input, output, reasoning, cache_read, cache_write_5m, cache_write_1h,
        parser_version, origin_machine ON usage_event
    WHEN OLD.origin_machine = (SELECT value FROM setting WHERE key = 'machine_id')
        OR NEW.origin_machine = (SELECT value FROM setting WHERE key = 'machine_id')
    BEGIN
        INSERT OR IGNORE INTO archive_dirty_month (month)
        VALUES (strftime('%Y-%m', OLD.ts_utc / 1000, 'unixepoch')),
               (strftime('%Y-%m', NEW.ts_utc / 1000, 'unixepoch'));
    END;

    CREATE TRIGGER usage_event_archive_delete AFTER DELETE ON usage_event
    WHEN OLD.origin_machine = (SELECT value FROM setting WHERE key = 'machine_id')
    BEGIN
        INSERT OR IGNORE INTO archive_dirty_month (month)
        VALUES (strftime('%Y-%m', OLD.ts_utc / 1000, 'unixepoch'));
    END;

    INSERT OR IGNORE INTO archive_dirty_month (month)
    SELECT DISTINCT strftime('%Y-%m', ts_utc / 1000, 'unixepoch') FROM usage_event
    WHERE origin_machine = (SELECT value FROM setting WHERE key = 'machine_id');
    "#,
    // v5 — archive pull: `archive_file` remembers each
    // snapshot as last seen (size, modified time) so a pull only imports
    // files that changed. `error` (additive): why the file could not be
    // imported; it is not retried until it changes.
    r#"
    CREATE TABLE archive_file (
        key TEXT PRIMARY KEY,
        machine_id TEXT NOT NULL,
        month TEXT NOT NULL,
        size INTEGER,
        modified_ms INTEGER,
        imported_at INTEGER,
        error TEXT
    );
    "#,
    // v6 — iCloud sync with hourly rollups replaces the snapshot
    // archive of v4/v5, whose triggers and tables are dropped.
    // - rollup_dirty: (UTC hour, source, model, project) groups of rows this
    //   machine owns that changed since their rollup record was last sent.
    //   `seq` grows on every change, so a send only clears the mark if
    //   nothing changed while it was in flight. project '' = no project.
    //   Every column a rollup carries (tokens, cost, the grouping columns,
    //   ownership) dirties the old and the new group. Every owned group is
    //   marked once here, so the first sync uploads all history.
    // - rollup_key: the record name of each group this machine has sent or
    //   is sending (names hash the group, so they can't be derived in SQL).
    // - remote_rollup: other machines' rollups, merged into every query.
    //   `ts_utc` is the hour start.
    // - remote_machine: other machines' names, for Settings.
    r#"
    DROP TRIGGER IF EXISTS usage_event_archive_insert;
    DROP TRIGGER IF EXISTS usage_event_archive_update;
    DROP TRIGGER IF EXISTS usage_event_archive_delete;
    DROP TABLE IF EXISTS archive_dirty_month;
    DROP TABLE IF EXISTS archive_file;
    DELETE FROM setting WHERE key LIKE 'archive.%';

    CREATE TABLE rollup_dirty (
        hour_ms INTEGER NOT NULL,
        source_id TEXT NOT NULL,
        model TEXT NOT NULL,
        project TEXT NOT NULL,
        seq INTEGER NOT NULL DEFAULT 1,
        PRIMARY KEY (hour_ms, source_id, model, project)
    ) WITHOUT ROWID;

    CREATE TABLE rollup_key (
        name TEXT PRIMARY KEY,
        hour_ms INTEGER NOT NULL,
        source_id TEXT NOT NULL,
        model TEXT NOT NULL,
        project TEXT NOT NULL,
        UNIQUE (hour_ms, source_id, model, project)
    );

    CREATE TABLE remote_rollup (
        name TEXT PRIMARY KEY,
        machine_id TEXT NOT NULL,
        source_id TEXT NOT NULL,
        ts_utc INTEGER NOT NULL,
        model TEXT NOT NULL,
        project TEXT,
        input INTEGER NOT NULL,
        output INTEGER NOT NULL,
        reasoning INTEGER NOT NULL,
        cache_read INTEGER NOT NULL,
        cache_write_5m INTEGER NOT NULL,
        cache_write_1h INTEGER NOT NULL,
        cost_usd REAL NOT NULL,
        unpriced_tokens INTEGER NOT NULL,
        events INTEGER NOT NULL
    );
    CREATE INDEX remote_rollup_source_ts ON remote_rollup(source_id, ts_utc);
    CREATE INDEX remote_rollup_machine ON remote_rollup(machine_id);

    CREATE TABLE remote_machine (
        machine_id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        hardware_model TEXT NOT NULL,
        app_version TEXT NOT NULL,
        updated_ms INTEGER NOT NULL
    );

    CREATE TRIGGER usage_event_rollup_insert AFTER INSERT ON usage_event
    WHEN NEW.origin_machine = (SELECT value FROM setting WHERE key = 'machine_id')
    BEGIN
        INSERT INTO rollup_dirty (hour_ms, source_id, model, project)
        VALUES ((NEW.ts_utc / 3600000) * 3600000, NEW.source_id, NEW.model, ifnull(NEW.project, ''))
        ON CONFLICT DO UPDATE SET seq = seq + 1;
    END;

    CREATE TRIGGER usage_event_rollup_update AFTER UPDATE OF source_id, ts_utc, model, project,
        input, output, reasoning, cache_read, cache_write_5m, cache_write_1h, cost_usd,
        origin_machine ON usage_event
    WHEN OLD.origin_machine = (SELECT value FROM setting WHERE key = 'machine_id')
        OR NEW.origin_machine = (SELECT value FROM setting WHERE key = 'machine_id')
    BEGIN
        INSERT INTO rollup_dirty (hour_ms, source_id, model, project)
        VALUES ((OLD.ts_utc / 3600000) * 3600000, OLD.source_id, OLD.model, ifnull(OLD.project, ''))
        ON CONFLICT DO UPDATE SET seq = seq + 1;
        INSERT INTO rollup_dirty (hour_ms, source_id, model, project)
        VALUES ((NEW.ts_utc / 3600000) * 3600000, NEW.source_id, NEW.model, ifnull(NEW.project, ''))
        ON CONFLICT DO UPDATE SET seq = seq + 1;
    END;

    CREATE TRIGGER usage_event_rollup_delete AFTER DELETE ON usage_event
    WHEN OLD.origin_machine = (SELECT value FROM setting WHERE key = 'machine_id')
    BEGIN
        INSERT INTO rollup_dirty (hour_ms, source_id, model, project)
        VALUES ((OLD.ts_utc / 3600000) * 3600000, OLD.source_id, OLD.model, ifnull(OLD.project, ''))
        ON CONFLICT DO UPDATE SET seq = seq + 1;
    END;

    INSERT OR IGNORE INTO rollup_dirty (hour_ms, source_id, model, project)
    SELECT DISTINCT (ts_utc / 3600000) * 3600000, source_id, model, ifnull(project, '')
    FROM usage_event
    WHERE origin_machine = (SELECT value FROM setting WHERE key = 'machine_id');
    "#,
];

pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// Bring the schema up to [`SCHEMA_VERSION`].
///
/// The version is read and every pending migration applied inside a single
/// `BEGIN IMMEDIATE` transaction, which takes SQLite's write lock up front.
/// When the app and the CLI open a fresh database at the same moment, the
/// second one waits (busy timeout), then reads the first one's version
/// instead of migrating a second time.
pub(super) fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);")?;
    let current: u32 = match tx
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
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [(i as u32 + 1).to_string()],
        )?;
    }
    tx.commit()?;
    Ok(())
}
