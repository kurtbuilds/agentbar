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

use super::{EventRecord, Origin, Result, Store, StoreError, from_db, to_db, upsert_events_in};
use crate::ingest::valid_event_ts;
use crate::model::{SourceKind, TokenBreakdown, UsageEvent};
use crate::pricing::Pricing;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::collections::HashSet;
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

    /// Mark every month with rows this machine owns dirty, so the next push
    /// rewrites all of this machine's snapshots (e.g. at a new destination).
    pub fn mark_owned_months_dirty(&self) -> Result<u64> {
        let n = self.conn.execute(
            &format!(
                "INSERT OR IGNORE INTO archive_dirty_month (month)
                 SELECT DISTINCT {MONTH_OF_TS} FROM usage_event WHERE origin_machine = ?1"
            ),
            [&self.machine_id],
        )?;
        Ok(n as u64)
    }

    /// Months with at least one row this machine owns, oldest first: the
    /// months that should have a snapshot in this machine's folder.
    pub fn owned_months(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT DISTINCT {MONTH_OF_TS} AS month FROM usage_event
             WHERE origin_machine = ?1 ORDER BY month"
        ))?;
        let rows = stmt.query_map([&self.machine_id], |r| r.get(0))?;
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

/// A snapshot file as last seen in the archive (`archive_file`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveFile {
    /// Archive key, e.g. `machines/<id>/events-2026-11.sqlite`.
    pub key: String,
    pub machine_id: String,
    /// `'YYYY-MM'`.
    pub month: String,
    pub size: u64,
    pub modified_ms: i64,
    /// Why it could not be imported; `None` = imported.
    pub error: Option<String>,
}

/// The rows of a snapshot file, read and validated by [`read_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub machine_id: String,
    pub month: String,
    pub events: Vec<EventRecord>,
    /// Rows not imported: unknown source (written by a newer AgentBar) or an
    /// implausible timestamp.
    pub skipped: u64,
    /// `(source_id, dedup_key)` of the skipped rows. They are still in the
    /// snapshot, so a row with one of these keys is not reclaimed.
    pub skipped_keys: Vec<(String, String)>,
}

/// Outcome of [`Store::import_snapshot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapshotImport {
    /// Rows inserted or changed by the merge.
    pub upserted: u64,
    /// Rows this machine had handed to the snapshot's machine and took back
    /// because the snapshot no longer holds them (see
    /// [`Store::import_snapshot`]).
    pub reclaimed: u64,
}

fn corrupt(msg: impl Into<String>) -> StoreError {
    StoreError::Corrupt(msg.into())
}

/// Open the local copy of a snapshot at `path` and read its rows, checking
/// that it is an intact snapshot of `machine_id`'s `month` in a supported
/// format. Any problem (not SQLite, truncated, wrong owner, newer format, row
/// count mismatch) is an error: a snapshot is imported whole or not at all.
pub fn read_snapshot(path: &Path, machine_id: &str, month: &str, now_ms: i64) -> Result<Snapshot> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if check != "ok" {
        return Err(corrupt(format!("integrity check failed: {check}")));
    }
    let meta = |key: &str| -> Result<String> {
        conn.query_row(
            "SELECT value FROM snapshot_meta WHERE key = ?1",
            [key],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| corrupt(format!("snapshot_meta has no {key}")))
    };
    let format: u32 = meta("format")?
        .parse()
        .map_err(|_| corrupt("bad snapshot format"))?;
    if format > SNAPSHOT_FORMAT {
        return Err(corrupt(format!(
            "snapshot format {format} is newer than supported format {SNAPSHOT_FORMAT}"
        )));
    }
    if meta("machine_id")? != machine_id || meta("month")? != month {
        return Err(corrupt(format!("snapshot is not {machine_id}'s {month}")));
    }
    let expected: u64 = meta("rows")?
        .parse()
        .map_err(|_| corrupt("bad snapshot row count"))?;
    let mut snap = Snapshot {
        machine_id: machine_id.to_string(),
        month: month.to_string(),
        events: Vec::new(),
        skipped: 0,
        skipped_keys: Vec::new(),
    };
    let mut stmt = conn.prepare(&format!("SELECT {SNAPSHOT_COLUMNS} FROM usage_event"))?;
    let mut rows = stmt.query([])?;
    let mut seen = 0u64;
    while let Some(r) = rows.next()? {
        seen += 1;
        let source_id: String = r.get(0)?;
        let source = SourceKind::from_id(&source_id);
        let ts_ms: i64 = r.get(2)?;
        let Some(source) = source.filter(|_| valid_event_ts(ts_ms, now_ms)) else {
            snap.skipped += 1;
            snap.skipped_keys.push((source_id, r.get(1)?));
            continue;
        };
        snap.events.push(EventRecord {
            event: UsageEvent {
                source,
                dedup_key: r.get(1)?,
                ts_ms,
                model: r.get(3)?,
                session_id: r.get(4)?,
                cwd: r.get(5)?,
                tokens: TokenBreakdown {
                    input: from_db(r.get(7)?),
                    output: from_db(r.get(8)?),
                    reasoning: from_db(r.get(9)?),
                    cache_read: from_db(r.get(10)?),
                    cache_write_5m: from_db(r.get(11)?),
                    cache_write_1h: from_db(r.get(12)?),
                },
            },
            project: r.get(6)?,
            parser_version: u32::try_from(r.get::<_, i64>(13)?).unwrap_or(0),
        });
    }
    if seen != expected {
        return Err(corrupt(format!(
            "snapshot holds {seen} rows, its meta says {expected}"
        )));
    }
    Ok(snap)
}

/// The row count a snapshot file declares (`snapshot_meta.rows`), without
/// validating the file. For estimates such as the restore offer.
pub fn snapshot_rows(path: &Path) -> Result<u64> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let rows: Option<String> = conn
        .query_row(
            "SELECT value FROM snapshot_meta WHERE key = 'rows'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    rows.and_then(|r| r.parse().ok())
        .ok_or_else(|| corrupt("snapshot_meta has no rows"))
}

impl Store {
    /// What the last pull recorded for archive key `key`.
    pub fn archive_file(&self, key: &str) -> Result<Option<ArchiveFile>> {
        Ok(self
            .conn
            .query_row(
                "SELECT key, machine_id, month, size, modified_ms, error
                 FROM archive_file WHERE key = ?1",
                [key],
                archive_file_from_row,
            )
            .optional()?)
    }

    /// Snapshots recorded with an import error, by key.
    pub fn archive_file_errors(&self) -> Result<Vec<ArchiveFile>> {
        let mut stmt = self.conn.prepare(
            "SELECT key, machine_id, month, size, modified_ms, error
             FROM archive_file WHERE error IS NOT NULL ORDER BY key",
        )?;
        let rows = stmt.query_map([], archive_file_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Merge a snapshot's rows into the store (the normal merge rules, with
    /// the snapshot's machine as the claimed owner and no origin file) and
    /// record `file` as seen, in one transaction. New and changed rows are
    /// priced with `pricing`.
    ///
    /// A snapshot is the complete list of the rows its machine owns in that
    /// month. A row stored here as owned by that machine in that month that
    /// the snapshot no longer holds was dropped by it ("Delete stored data",
    /// or handed to a machine with a smaller id): this machine takes it back
    /// (`origin_machine = self`, which marks the month dirty), so it is
    /// exported here until some other snapshot claims it again. Without that,
    /// nobody would export the row and it could vanish from the archive.
    pub fn import_snapshot(
        &self,
        snap: &Snapshot,
        file: &ArchiveFile,
        pricing: &Pricing,
        now_ms: i64,
    ) -> Result<SnapshotImport> {
        let origin = Origin {
            machine: Some(snap.machine_id.clone()),
            file: None,
        };
        let tx = self.conn.unchecked_transaction()?;
        let upserted = upsert_events_in(&tx, &snap.events, Some(pricing), &origin)?;
        let present: HashSet<(&str, &str)> = snap
            .events
            .iter()
            .map(|e| (e.event.source.id(), e.event.dedup_key.as_str()))
            .chain(
                snap.skipped_keys
                    .iter()
                    .map(|(s, k)| (s.as_str(), k.as_str())),
            )
            .collect();
        let reclaimed = reclaim_in(
            &tx,
            &self.machine_id,
            &snap.machine_id,
            &snap.month,
            |s, k| present.contains(&(s, k)),
        )?;
        record_archive_file(&tx, file, now_ms)?;
        tx.commit()?;
        Ok(SnapshotImport {
            upserted,
            reclaimed,
        })
    }

    /// Snapshots of other machines recorded by earlier pulls, by key.
    pub fn others_archive_files(&self) -> Result<Vec<ArchiveFile>> {
        let mut stmt = self.conn.prepare(
            "SELECT key, machine_id, month, size, modified_ms, error
             FROM archive_file WHERE machine_id != ?1 ORDER BY key",
        )?;
        let rows = stmt.query_map([&self.machine_id], archive_file_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `file` is gone from the archive: its machine no longer owns any row of
    /// that month. Take back every row stored here as owned by that machine
    /// in that month (as [`Store::import_snapshot`] does for rows missing
    /// from a snapshot) and forget the file, so it is imported again should
    /// it reappear. Returns the number of rows reclaimed.
    pub fn forget_archive_file(&self, file: &ArchiveFile) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let reclaimed = reclaim_in(
            &tx,
            &self.machine_id,
            &file.machine_id,
            &file.month,
            |_, _| false,
        )?;
        tx.execute("DELETE FROM archive_file WHERE key = ?1", [&file.key])?;
        tx.commit()?;
        Ok(reclaimed)
    }

    /// Record `file` (typically with an `error`) without importing anything,
    /// so it is not retried until it changes.
    pub fn record_archive_file(&self, file: &ArchiveFile, now_ms: i64) -> Result<()> {
        record_archive_file(&self.conn, file, now_ms)
    }
}

/// Set `origin_machine = self_id` on the rows of UTC `month` owned by
/// `machine` for which `keep(source_id, dedup_key)` is false. Returns how many
/// rows changed. The archive triggers mark the month dirty.
fn reclaim_in(
    conn: &Connection,
    self_id: &str,
    machine: &str,
    month: &str,
    keep: impl Fn(&str, &str) -> bool,
) -> Result<u64> {
    if machine == self_id {
        return Ok(0);
    }
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT source_id, dedup_key FROM usage_event
         WHERE origin_machine = ?1 AND {MONTH_OF_TS} = ?2"
    ))?;
    let owned: Vec<(String, String)> = stmt
        .query_map(params![machine, month], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut update = conn.prepare_cached(
        "UPDATE usage_event SET origin_machine = ?3 WHERE source_id = ?1 AND dedup_key = ?2",
    )?;
    let mut n = 0u64;
    for (source, key) in owned.iter().filter(|(s, k)| !keep(s, k)) {
        n += update.execute(params![source, key, self_id])? as u64;
    }
    Ok(n)
}

fn archive_file_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ArchiveFile> {
    Ok(ArchiveFile {
        key: r.get(0)?,
        machine_id: r.get(1)?,
        month: r.get(2)?,
        size: from_db(r.get(3)?),
        modified_ms: r.get(4)?,
        error: r.get(5)?,
    })
}

fn record_archive_file(conn: &Connection, f: &ArchiveFile, now_ms: i64) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO archive_file
            (key, machine_id, month, size, modified_ms, imported_at, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            f.key,
            f.machine_id,
            f.month,
            to_db(f.size),
            f.modified_ms,
            now_ms,
            f.error
        ],
    )?;
    Ok(())
}
