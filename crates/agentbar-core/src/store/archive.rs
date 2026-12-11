//! Store side of the archive (SPEC §4.1): dirty-month bookkeeping and the
//! monthly snapshot files.
//!
//! A snapshot is a small standalone SQLite file (rollback journal, never
//! WAL) holding one machine's rows for one UTC month:
//!
//! ```text
//! snapshot_meta(key, value)   format, machine_id, month, exported_ms, rows
//! usage_event(...)            the archived columns of `usage_event`
//! ```
//!
//! Costs, cursors and provenance columns are not archived: costs are
//! recomputed from prices, and every row of a machine's snapshot is owned by
//! that machine.

use super::{Result, Store};
use rusqlite::params;
use std::path::Path;

/// Version of the snapshot file layout written by [`Store::export_month`].
pub const SNAPSHOT_FORMAT: u32 = 1;

/// SQL for the UTC month (`'YYYY-MM'`) of a `ts_utc` value. Must match the
/// expression in the archive triggers (migration v4).
pub(crate) const MONTH_OF_TS: &str = "strftime('%Y-%m', ts_utc / 1000, 'unixepoch')";

/// Archived columns, in snapshot order.
const SNAPSHOT_COLUMNS: &str = "source_id, dedup_key, ts_utc, model, session_id, cwd, project, \
     input, output, reasoning, cache_read, cache_write_5m, cache_write_1h, parser_version";

/// Schema of a snapshot file, created in the attached database `snap`.
const SNAPSHOT_SCHEMA: &str = "
    CREATE TABLE snap.snapshot_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE snap.usage_event (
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
        parser_version INTEGER NOT NULL,
        PRIMARY KEY (source_id, dedup_key)
    ) WITHOUT ROWID;
";

/// Detaches `snap` when dropped, so an error mid-export leaves the writer
/// connection clean.
struct Attached<'a>(&'a rusqlite::Connection);

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("DETACH DATABASE snap");
    }
}

impl Store {
    /// Months whose snapshot of this machine's rows is stale, oldest first.
    pub fn dirty_months(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT month FROM archive_dirty_month ORDER BY month")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Forget that `month` is dirty (after its snapshot was written).
    pub fn clear_dirty_month(&self, month: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM archive_dirty_month WHERE month = ?1", [month])?;
        Ok(())
    }

    /// Write this machine's rows of UTC `month` (`'YYYY-MM'`) to a new
    /// snapshot file at `dest`, which must not exist. Returns the number of
    /// rows written (a month with no rows gives an empty snapshot).
    pub fn export_month(&self, month: &str, dest: &Path, now_ms: i64) -> Result<u64> {
        self.conn.execute(
            "ATTACH DATABASE ?1 AS snap",
            [dest.to_string_lossy().as_ref()],
        )?;
        let _attached = Attached(&self.conn);
        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch(SNAPSHOT_SCHEMA)?;
        let rows = tx.execute(
            &format!(
                "INSERT INTO snap.usage_event ({SNAPSHOT_COLUMNS})
                 SELECT {SNAPSHOT_COLUMNS} FROM main.usage_event
                 WHERE origin_machine = ?1 AND {MONTH_OF_TS} = ?2"
            ),
            params![self.machine_id, month],
        )? as u64;
        let mut meta = tx.prepare("INSERT INTO snap.snapshot_meta (key, value) VALUES (?1, ?2)")?;
        for (k, v) in [
            ("format", SNAPSHOT_FORMAT.to_string()),
            ("machine_id", self.machine_id.clone()),
            ("month", month.to_string()),
            ("exported_ms", now_ms.to_string()),
            ("rows", rows.to_string()),
        ] {
            meta.execute(params![k, v])?;
        }
        drop(meta);
        tx.commit()?;
        Ok(rows)
    }
}
