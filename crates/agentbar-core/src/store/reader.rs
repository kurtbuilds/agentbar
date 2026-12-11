//! [`Reader`]: the query handle, independent of the writer.

use super::queries::{Queries, sealed::WithConn};
use super::{BUSY_TIMEOUT, Result, Target};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::query::{
    DayPoint, Filter, Gauge, HeatCell, Metric, ProjectRow, Summary, WeekPoint, WeekdayPoint,
};
use crate::time::DayBoundary;
use crate::{aggregate, gauge};

/// Idle connections kept per reader (more may be open while queries run
/// concurrently; extras are closed when returned).
const MAX_IDLE: usize = 4;

/// A cheap-to-clone, `Send + Sync` handle for read queries.
///
/// It owns a small pool of **its own** connections to the database (never
/// the writer's), opened with `PRAGMA query_only`. Under WAL, readers see the
/// last committed state and never wait for the writer, so a UI query returns
/// immediately even while a long ingest is running in another thread or
/// process. Each query checks a connection out of the pool (opening a new one
/// if all are busy), so concurrent queries from several threads run in
/// parallel. Clones share the pool.
///
/// Every query and aggregation is available through [`Queries`] and the
/// convenience methods in [`crate::aggregate`] / [`crate::gauge`], which take
/// any `Queries` implementation.
#[derive(Clone)]
pub struct Reader {
    inner: Arc<Inner>,
}

struct Inner {
    target: Target,
    idle: Mutex<Vec<Connection>>,
}

impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reader")
            .field("target", &self.inner.target)
            .finish()
    }
}

impl Reader {
    /// Open a reader on an existing database file. The schema must already
    /// exist (open a [`crate::Store`] on it first, e.g. via the engine).
    pub fn open(path: impl AsRef<Path>) -> Result<Reader> {
        Reader::open_target(Target::File(path.as_ref().to_path_buf()))
    }

    pub(crate) fn open_target(target: Target) -> Result<Reader> {
        let reader = Reader {
            inner: Arc::new(Inner {
                target,
                idle: Mutex::new(Vec::new()),
            }),
        };
        // Open one connection eagerly: fails fast on a bad path and keeps an
        // in-memory database alive for as long as the reader exists.
        let conn = reader.connect()?;
        reader.release(conn);
        Ok(reader)
    }

    fn connect(&self) -> Result<Connection> {
        // Read-write flags (no CREATE) plus `query_only`: a SQLITE_OPEN_READ_ONLY
        // connection cannot always open a WAL database whose -shm is missing.
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = match &self.inner.target {
            Target::File(p) => Connection::open_with_flags(p, flags)?,
            Target::Memory(uri) => Connection::open_with_flags(uri, flags)?,
        };
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA query_only = ON;")?;
        Ok(conn)
    }

    fn checkout(&self) -> Result<Connection> {
        let pooled = self
            .inner
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop();
        match pooled {
            Some(c) => Ok(c),
            None => self.connect(),
        }
    }

    fn release(&self, conn: Connection) {
        let mut idle = self.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < MAX_IDLE {
            idle.push(conn);
        }
    }

    /// Database file path; `None` for in-memory databases.
    pub fn path(&self) -> Option<&Path> {
        match &self.inner.target {
            Target::File(p) => Some(p),
            Target::Memory(_) => None,
        }
    }
}

impl WithConn for Reader {
    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.checkout()?;
        let out = f(&conn);
        // A connection that hit an error is still usable (no open
        // transaction survives `f`), so it goes back to the pool.
        self.release(conn);
        out
    }
}

impl Queries for Reader {}

/// The query surface the CLI and the FFI layer call, as plain methods.
/// Each delegates to [`crate::aggregate`] / [`crate::gauge`]; `now_ms` and
/// the day boundary (timezone, rollover hour) are always passed in.
impl Reader {
    pub fn sources(&self) -> Result<Vec<super::SourceRow>> {
        Queries::sources(self)
    }

    /// A `setting` value as last committed.
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        self.with_conn(|c| super::get_kv(c, "setting", key))
    }

    pub fn summary(&self, filter: &Filter, b: &DayBoundary, now_ms: i64) -> Result<Summary> {
        aggregate::summary(self, filter, b, now_ms)
    }

    pub fn daily(&self, filter: &Filter, b: &DayBoundary, now_ms: i64) -> Result<Vec<DayPoint>> {
        aggregate::daily(self, filter, b, now_ms)
    }

    pub fn weekly(&self, filter: &Filter, b: &DayBoundary, now_ms: i64) -> Result<Vec<WeekPoint>> {
        aggregate::weekly(self, filter, b, now_ms)
    }

    pub fn weekday_avg(
        &self,
        filter: &Filter,
        b: &DayBoundary,
        now_ms: i64,
        metric: Metric,
    ) -> Result<Vec<WeekdayPoint>> {
        aggregate::weekday_avg(self, filter, b, now_ms, metric)
    }

    pub fn heatmap(
        &self,
        filter: &Filter,
        b: &DayBoundary,
        now_ms: i64,
        metric: Metric,
    ) -> Result<Vec<HeatCell>> {
        aggregate::heatmap(self, filter, b, now_ms, metric)
    }

    pub fn projects(
        &self,
        filter: &Filter,
        b: &DayBoundary,
        metric: Metric,
    ) -> Result<Vec<ProjectRow>> {
        aggregate::projects(self, filter, b, metric)
    }

    pub fn by_model(&self, filter: &Filter, b: &DayBoundary) -> Result<Vec<aggregate::ModelRow>> {
        aggregate::by_model(self, filter, b)
    }

    pub fn gauge(
        &self,
        filter: &Filter,
        b: &DayBoundary,
        now_ms: i64,
        metric: Metric,
    ) -> Result<Gauge> {
        gauge::gauge(self, filter, b, now_ms, metric)
    }
}

// Compile-time guarantee relied on by the FFI layer.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync + Clone>() {}
    assert_send_sync::<Reader>();
};
