//! Read-side SQL. Everything the aggregation layer needs comes back already
//! summed by SQL, never as individual events:
//! - [`Queries::buckets`]: per-source totals per 15-minute UTC bucket. Every
//!   timezone offset in use (and every DST shift) is a multiple of 15 minutes
//!   and the rollover is on the hour, so a bucket never straddles a logical
//!   day; Rust folds buckets into days with the caller's timezone.
//! - [`Queries::totals`], [`Queries::project_totals`], [`Queries::model_totals`]:
//!   plain `GROUP BY`s over a UTC range.
//!
//! Every query adds other machines' hourly rollups (`remote_rollup`, see
//! [`crate::sync`]) to the local events. An hour is a multiple of a bucket,
//! so rollups fold into buckets exactly.
//!
//! Sums use `TOTAL()` (floating point), which cannot overflow, so no stored
//! value can make a query fail.

use super::{Result, SourceRow, from_db};
use crate::aggregate::add_amount;
use crate::model::{SourceKind, TokenBreakdown};
use crate::query::Amount;
use rusqlite::types::Value;
use rusqlite::{Connection, Row, params_from_iter};

/// Width of a [`Bucket`] in milliseconds (15 minutes).
pub const BUCKET_MS: i64 = 900_000;

/// Usage of one source in one 15-minute UTC bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct Bucket {
    pub source: SourceKind,
    /// UTC ms of the bucket start (a multiple of [`BUCKET_MS`]).
    pub start_ms: i64,
    pub amount: Amount,
}

/// Usage of one source and model in one 15-minute UTC bucket, from this
/// machine's own events only (see [`Queries::local_model_buckets`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelBucket {
    pub source: SourceKind,
    pub model: String,
    /// UTC ms of the bucket start (a multiple of [`BUCKET_MS`]).
    pub start_ms: i64,
    pub amount: Amount,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectTotal {
    /// `None` = events without a working directory.
    pub project: Option<String>,
    pub amount: Amount,
    /// Distinct `(source, session_id)` pairs.
    pub sessions: u64,
    pub last_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelTotal {
    pub source: SourceKind,
    pub model: String,
    pub amount: Amount,
}

/// Aggregate columns read by [`amount_at`], in order.
const AMOUNT_COLUMNS: &str = "TOTAL(input), TOTAL(output), TOTAL(reasoning), TOTAL(cache_read), \
     TOTAL(cache_write_5m), TOTAL(cache_write_1h), TOTAL(cost_usd), \
     TOTAL(CASE WHEN cost_usd IS NULL THEN input + output + reasoning + cache_read \
        + cache_write_5m + cache_write_1h END), COUNT(*)";

/// [`AMOUNT_COLUMNS`] for `remote_rollup`, whose rows are already sums.
const REMOTE_AMOUNT_COLUMNS: &str = "TOTAL(input), TOTAL(output), TOTAL(reasoning), \
     TOTAL(cache_read), TOTAL(cache_write_5m), TOTAL(cache_write_1h), TOTAL(cost_usd), \
     TOTAL(unpriced_tokens), CAST(TOTAL(events) AS INTEGER)";

/// The tables every query reads: local events, then other machines' rollups.
const TABLES: [(&str, &str); 2] = [
    ("usage_event", AMOUNT_COLUMNS),
    ("remote_rollup", REMOTE_AMOUNT_COLUMNS),
];

fn count(x: f64) -> u64 {
    // `as` saturates (and maps NaN to 0).
    x as u64
}

fn amount_at(r: &Row<'_>, at: usize) -> rusqlite::Result<Amount> {
    let f = |i: usize| r.get::<_, f64>(at + i);
    Ok(Amount {
        tokens: TokenBreakdown {
            input: count(f(0)?),
            output: count(f(1)?),
            reasoning: count(f(2)?),
            cache_read: count(f(3)?),
            cache_write_5m: count(f(4)?),
            cache_write_1h: count(f(5)?),
        },
        cost_usd: f(6)?,
        unpriced_tokens: count(f(7)?),
        events: from_db(r.get(at + 8)?),
    })
}

/// `source_id IN (?, …)` placeholders and their values.
fn source_params(sources: &[SourceKind]) -> (String, Vec<Value>) {
    (
        vec!["?"; sources.len()].join(","),
        sources
            .iter()
            .map(|k| Value::Text(k.id().to_string()))
            .collect(),
    )
}

fn source_of(r: &Row<'_>, i: usize) -> rusqlite::Result<Option<SourceKind>> {
    Ok(SourceKind::from_id(&r.get::<_, String>(i)?))
}

pub(super) fn sources(conn: &Connection) -> Result<Vec<SourceRow>> {
    let mut stmt =
        conn.prepare_cached("SELECT id, display_name, enabled, detected_at FROM source")?;
    let mut rows = Vec::new();
    for r in stmt.query_map([], |r| {
        Ok((
            source_of(r, 0)?,
            r.get::<_, String>(1)?,
            r.get::<_, bool>(2)?,
            r.get::<_, Option<i64>>(3)?,
        ))
    })? {
        let (kind, display_name, enabled, detected_at) = r?;
        if let Some(kind) = kind {
            rows.push(SourceRow {
                kind,
                display_name,
                enabled,
                detected_at,
            });
        }
    }
    rows.sort_by_key(|r| r.kind);
    Ok(rows)
}

pub(super) fn enabled_sources(conn: &Connection) -> Result<Vec<SourceKind>> {
    Ok(sources(conn)?
        .into_iter()
        .filter(|r| r.enabled)
        .map(|r| r.kind)
        .collect())
}

pub(super) fn event_count(conn: &Connection, source: Option<SourceKind>) -> Result<u64> {
    let n: i64 = match source {
        Some(k) => conn.query_row(
            "SELECT COUNT(*) FROM usage_event WHERE source_id = ?1",
            [k.id()],
            |r| r.get(0),
        )?,
        None => conn.query_row("SELECT COUNT(*) FROM usage_event", [], |r| r.get(0))?,
    };
    Ok(from_db(n))
}

pub(super) fn ts_bounds(conn: &Connection, sources: &[SourceKind]) -> Result<Option<(i64, i64)>> {
    // One indexed MIN/MAX lookup per source (an IN list defeats the
    // min/max optimization).
    let mut out: Option<(i64, i64)> = None;
    for (table, _) in TABLES {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT (SELECT MIN(ts_utc) FROM {table} WHERE source_id = ?1),
                    (SELECT MAX(ts_utc) FROM {table} WHERE source_id = ?1)"
        ))?;
        for k in sources {
            let (lo, hi): (Option<i64>, Option<i64>) =
                stmt.query_row([k.id()], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if let Some((lo, hi)) = lo.zip(hi) {
                out = Some(out.map_or((lo, hi), |(a, b)| (a.min(lo), b.max(hi))));
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn range_query<T>(
    conn: &Connection,
    table: &str,
    sources: &[SourceKind],
    start_ms: i64,
    end_ms: i64,
    select: &str,
    group_by: &str,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<Option<T>>,
) -> Result<Vec<T>> {
    if sources.is_empty() || start_ms >= end_ms {
        return Ok(Vec::new());
    }
    let (ph, mut values) = source_params(sources);
    let sql = format!(
        "SELECT {select} FROM {table}
         WHERE source_id IN ({ph}) AND ts_utc >= ? AND ts_utc < ? {group_by}"
    );
    values.push(Value::Integer(start_ms));
    values.push(Value::Integer(end_ms));
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params_from_iter(values), map)?;
    let mut out = Vec::new();
    for r in rows {
        out.extend(r?);
    }
    Ok(out)
}

pub(super) fn buckets(
    conn: &Connection,
    sources: &[SourceKind],
    start_ms: i64,
    end_ms: i64,
) -> Result<Vec<Bucket>> {
    // One query per source: grouping on the bucket alone is markedly cheaper
    // than on (source, bucket), and each query is a single index range scan
    // (`usage_event_source_ts` covers every column read here).
    // Other machines' rollups come as extra buckets: the aggregation layer
    // sums buckets by day, so a bucket may appear more than once.
    let mut out = Vec::new();
    for (table, amount) in TABLES {
        for &source in sources {
            out.extend(range_query(
                conn,
                table,
                &[source],
                start_ms,
                end_ms,
                &format!("ts_utc / {BUCKET_MS} AS b, {amount}"),
                "GROUP BY b",
                |r| {
                    Ok(Some(Bucket {
                        source,
                        start_ms: r.get::<_, i64>(0)? * BUCKET_MS,
                        amount: amount_at(r, 1)?,
                    }))
                },
            )?);
        }
    }
    Ok(out)
}

pub(super) fn totals(
    conn: &Connection,
    sources: &[SourceKind],
    start_ms: i64,
    end_ms: i64,
) -> Result<Amount> {
    let mut total = Amount::default();
    for (table, amount) in TABLES {
        if let Some(a) = range_query(conn, table, sources, start_ms, end_ms, amount, "", |r| {
            amount_at(r, 0).map(Some)
        })?
        .pop()
        {
            add_amount(&mut total, &a);
        }
    }
    Ok(total)
}

pub(super) fn project_totals(
    conn: &Connection,
    sources: &[SourceKind],
    start_ms: i64,
    end_ms: i64,
) -> Result<Vec<ProjectTotal>> {
    // Per source (session ids are only unique within a source, and a plain
    // `COUNT(DISTINCT session_id)` is much cheaper than distinct pairs), then
    // combined per project.
    // Rollups have no sessions: only local events count them.
    let mut by: std::collections::BTreeMap<Option<String>, ProjectTotal> = Default::default();
    let selects = [
        (
            "usage_event",
            format!("project, COUNT(DISTINCT session_id), MAX(ts_utc), {AMOUNT_COLUMNS}"),
        ),
        (
            "remote_rollup",
            format!("project, 0, MAX(ts_utc), {REMOTE_AMOUNT_COLUMNS}"),
        ),
    ];
    for (table, select) in &selects {
        for &source in sources {
            let rows = range_query(
                conn,
                table,
                &[source],
                start_ms,
                end_ms,
                select,
                "GROUP BY project",
                |r| {
                    Ok(Some(ProjectTotal {
                        project: r.get(0)?,
                        sessions: from_db(r.get(1)?),
                        last_ms: r.get(2)?,
                        amount: amount_at(r, 3)?,
                    }))
                },
            )?;
            for t in rows {
                match by.get_mut(&t.project) {
                    None => {
                        by.insert(t.project.clone(), t);
                    }
                    Some(acc) => {
                        acc.sessions = acc.sessions.saturating_add(t.sessions);
                        acc.last_ms = acc.last_ms.max(t.last_ms);
                        add_amount(&mut acc.amount, &t.amount);
                    }
                }
            }
        }
    }
    Ok(by.into_values().collect())
}

pub(super) fn model_totals(
    conn: &Connection,
    sources: &[SourceKind],
    start_ms: i64,
    end_ms: i64,
) -> Result<Vec<ModelTotal>> {
    let mut by: std::collections::BTreeMap<(SourceKind, String), Amount> = Default::default();
    for (table, amount) in TABLES {
        let rows = range_query(
            conn,
            table,
            sources,
            start_ms,
            end_ms,
            &format!("source_id, model, {amount}"),
            "GROUP BY source_id, model",
            |r| {
                let Some(source) = source_of(r, 0)? else {
                    return Ok(None);
                };
                Ok(Some(ModelTotal {
                    source,
                    model: r.get(1)?,
                    amount: amount_at(r, 2)?,
                }))
            },
        )?;
        for t in rows {
            add_amount(by.entry((t.source, t.model)).or_default(), &t.amount);
        }
    }
    Ok(by
        .into_iter()
        .map(|((source, model), amount)| ModelTotal {
            source,
            model,
            amount,
        })
        .collect())
}

/// This machine's own events per source, model and 15-minute bucket. Other
/// machines' rollups (`remote_rollup`) and synced rows owned by another
/// machine are left out: each machine reports only its own usage.
pub(super) fn local_model_buckets(
    conn: &Connection,
    sources: &[SourceKind],
    start_ms: i64,
    end_ms: i64,
) -> Result<Vec<ModelBucket>> {
    range_query(
        conn,
        "usage_event",
        sources,
        start_ms,
        end_ms,
        &format!("source_id, model, ts_utc / {BUCKET_MS} AS b, {AMOUNT_COLUMNS}"),
        // `range_query` appends this after its WHERE clause.
        "AND origin_machine = (SELECT value FROM setting WHERE key = 'machine_id') \
         GROUP BY source_id, model, b ORDER BY b, source_id, model",
        |r| {
            let Some(source) = source_of(r, 0)? else {
                return Ok(None);
            };
            Ok(Some(ModelBucket {
                source,
                model: r.get(1)?,
                start_ms: r.get::<_, i64>(2)? * BUCKET_MS,
                amount: amount_at(r, 3)?,
            }))
        },
    )
}

pub mod sealed {
    /// Gives [`super::Queries`] a connection. Not nameable outside the crate,
    /// so only [`crate::Store`] and [`crate::Reader`] implement `Queries`.
    pub trait WithConn {
        fn with_conn<T>(
            &self,
            f: impl FnOnce(&rusqlite::Connection) -> super::Result<T>,
        ) -> super::Result<T>;
    }
}

/// The read queries behind every aggregation. Implemented by [`crate::Store`]
/// (the writer's own connection) and [`crate::Reader`] (separate read-only
/// connections). `[start_ms, end_ms)` is a half-open UTC range.
pub trait Queries: sealed::WithConn {
    fn enabled_sources(&self) -> Result<Vec<SourceKind>> {
        self.with_conn(enabled_sources)
    }

    fn sources(&self) -> Result<Vec<SourceRow>> {
        self.with_conn(sources)
    }

    /// Earliest and latest event timestamp of `sources`.
    fn ts_bounds(&self, sources: &[SourceKind]) -> Result<Option<(i64, i64)>> {
        self.with_conn(|c| ts_bounds(c, sources))
    }

    fn buckets(&self, sources: &[SourceKind], start_ms: i64, end_ms: i64) -> Result<Vec<Bucket>> {
        self.with_conn(|c| buckets(c, sources, start_ms, end_ms))
    }

    fn totals(&self, sources: &[SourceKind], start_ms: i64, end_ms: i64) -> Result<Amount> {
        self.with_conn(|c| totals(c, sources, start_ms, end_ms))
    }

    fn project_totals(
        &self,
        sources: &[SourceKind],
        start_ms: i64,
        end_ms: i64,
    ) -> Result<Vec<ProjectTotal>> {
        self.with_conn(|c| project_totals(c, sources, start_ms, end_ms))
    }

    fn model_totals(
        &self,
        sources: &[SourceKind],
        start_ms: i64,
        end_ms: i64,
    ) -> Result<Vec<ModelTotal>> {
        self.with_conn(|c| model_totals(c, sources, start_ms, end_ms))
    }

    /// This machine's own events per source, model and 15-minute bucket,
    /// without other machines' usage.
    fn local_model_buckets(
        &self,
        sources: &[SourceKind],
        start_ms: i64,
        end_ms: i64,
    ) -> Result<Vec<ModelBucket>> {
        self.with_conn(|c| local_model_buckets(c, sources, start_ms, end_ms))
    }
}

impl sealed::WithConn for super::Store {
    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        f(&self.conn)
    }
}

impl Queries for super::Store {}
