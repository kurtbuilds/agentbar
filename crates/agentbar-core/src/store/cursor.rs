//! `file_cursor` rows: per-file incremental ingest bookkeeping.

use super::{EventRecord, Result, Store, upsert_events_in};
use crate::model::SourceKind;
use crate::pricing::Pricing;
use rusqlite::{OptionalExtension, Row, params};

/// What the engine remembers about a parsed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCursor {
    pub path: String,
    pub source: SourceKind,
    pub size: u64,
    pub mtime_ns: i64,
    pub inode: u64,
    /// Resume offset for `AppendOnly` files (0 otherwise).
    pub byte_offset: u64,
    pub parser_version: u32,
    /// Parser-owned carry state (see [`crate::Resume::state`]).
    pub state: Vec<u8>,
    /// Max mtime of the file's companion paths, if any existed.
    pub companion_mtime_ns: Option<i64>,
    /// Fingerprint of the bytes before `byte_offset` (AppendOnly files),
    /// checked before resuming so a file truncated and regrown in place is
    /// re-parsed in full. `None` = unknown (never resume).
    pub prefix_hash: Option<i64>,
}

const COLUMNS: &str = "path, source_id, size, mtime_ns, inode, byte_offset, parser_version, state, companion_mtime_ns, prefix_hash";

fn from_row(r: &Row<'_>) -> rusqlite::Result<Option<FileCursor>> {
    let source_id: String = r.get(1)?;
    let Some(source) = SourceKind::from_id(&source_id) else {
        return Ok(None);
    };
    Ok(Some(FileCursor {
        path: r.get(0)?,
        source,
        size: r.get::<_, Option<i64>>(2)?.unwrap_or(0) as u64,
        mtime_ns: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
        inode: r.get::<_, Option<i64>>(4)?.unwrap_or(0) as u64,
        byte_offset: r.get::<_, Option<i64>>(5)?.unwrap_or(0) as u64,
        parser_version: r.get::<_, i64>(6)? as u32,
        state: r.get::<_, Option<Vec<u8>>>(7)?.unwrap_or_default(),
        companion_mtime_ns: r.get(8)?,
        prefix_hash: r.get(9)?,
    }))
}

impl Store {
    pub fn cursor(&self, path: &str) -> Result<Option<FileCursor>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM file_cursor WHERE path = ?1"),
                [path],
                from_row,
            )
            .optional()?
            .flatten())
    }

    pub fn cursors_for(&self, source: SourceKind) -> Result<Vec<FileCursor>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM file_cursor WHERE source_id = ?1"
        ))?;
        let rows = stmt.query_map([source.id()], from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.extend(r?);
        }
        Ok(out)
    }

    pub fn delete_cursor(&self, path: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM file_cursor WHERE path = ?1", [path])?;
        Ok(())
    }

    /// Forget every cursor of `source` (forces a full re-parse; events stay).
    pub fn clear_cursors(&self, source: SourceKind) -> Result<()> {
        self.conn.execute(
            "DELETE FROM file_cursor WHERE source_id = ?1",
            [source.id()],
        )?;
        Ok(())
    }

    /// Store a file's events and its new cursor atomically, so a crash can
    /// never advance the cursor past events that were not saved. New and
    /// changed rows are priced with `pricing` in the same transaction, so
    /// costs are visible as soon as the rows are (no $0 window during a long
    /// first ingest). The events are claimed by this machine and tagged with
    /// `origin_file` (see [`super::Origin`]). Returns the number of event rows
    /// inserted or changed.
    pub fn commit_file(
        &self,
        events: &[EventRecord],
        cursor: &FileCursor,
        origin_file: Option<String>,
        pricing: &Pricing,
    ) -> Result<u64> {
        let origin = self.local_origin(origin_file);
        let tx = self.conn.unchecked_transaction()?;
        let changed = upsert_events_in(&tx, events, Some(pricing), &origin)?;
        tx.execute(
            &format!(
                "INSERT OR REPLACE INTO file_cursor ({COLUMNS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"
            ),
            params![
                cursor.path,
                cursor.source.id(),
                cursor.size as i64,
                cursor.mtime_ns,
                cursor.inode as i64,
                cursor.byte_offset as i64,
                i64::from(cursor.parser_version),
                cursor.state,
                cursor.companion_mtime_ns,
                cursor.prefix_hash,
            ],
        )?;
        tx.commit()?;
        Ok(changed)
    }
}
