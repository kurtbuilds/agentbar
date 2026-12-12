//! Store side of iCloud sync (see [`crate::sync`]): the `rollup_dirty`
//! marks, record names, the download's change token and other machines'
//! rollups.

use super::{Result, Store, from_db, set_kv, to_db};
use crate::model::{SourceKind, TokenBreakdown};
use crate::sync::{
    HOUR_MS, LocalRollup, PendingRollup, RemoteMachine, Rollup, SyncMachine, keys, rollup_name,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, HashSet};

/// A (hour, source, model, project) group; project `""` = no project.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Group {
    hour_ms: i64,
    source_id: String,
    model: String,
    project: String,
}

/// The rows of `group` owned by `machine_id`, summed.
fn group_amount(
    conn: &Connection,
    machine_id: &str,
    g: &Group,
) -> Result<(TokenBreakdown, f64, u64, u64)> {
    let mut stmt = conn.prepare_cached(
        "SELECT TOTAL(input), TOTAL(output), TOTAL(reasoning), TOTAL(cache_read),
                TOTAL(cache_write_5m), TOTAL(cache_write_1h), TOTAL(cost_usd),
                TOTAL(CASE WHEN cost_usd IS NULL THEN input + output + reasoning + cache_read
                    + cache_write_5m + cache_write_1h END),
                COUNT(*)
         FROM usage_event
         WHERE source_id = ?1 AND ts_utc >= ?2 AND ts_utc < ?3 AND model = ?4
           AND ifnull(project, '') = ?5 AND origin_machine = ?6",
    )?;
    Ok(stmt.query_row(
        params![
            g.source_id,
            g.hour_ms,
            g.hour_ms.saturating_add(HOUR_MS),
            g.model,
            g.project,
            machine_id
        ],
        |r| {
            let f = |i: usize| r.get::<_, f64>(i).map(|x| x as u64);
            Ok((
                TokenBreakdown {
                    input: f(0)?,
                    output: f(1)?,
                    reasoning: f(2)?,
                    cache_read: f(3)?,
                    cache_write_5m: f(4)?,
                    cache_write_1h: f(5)?,
                },
                r.get::<_, f64>(6)?,
                f(7)?,
                from_db(r.get(8)?),
            ))
        },
    )?)
}

fn group_of_name(conn: &Connection, name: &str) -> Result<Option<Group>> {
    Ok(conn
        .prepare_cached(
            "SELECT hour_ms, source_id, model, project FROM rollup_key WHERE name = ?1",
        )?
        .query_row([name], |r| {
            Ok(Group {
                hour_ms: r.get(0)?,
                source_id: r.get(1)?,
                model: r.get(2)?,
                project: r.get(3)?,
            })
        })
        .optional()?)
}

fn dirty_seq(conn: &Connection, g: &Group) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached(
            "SELECT seq FROM rollup_dirty
             WHERE hour_ms = ?1 AND source_id = ?2 AND model = ?3 AND project = ?4",
        )?
        .query_row(params![g.hour_ms, g.source_id, g.model, g.project], |r| {
            r.get(0)
        })
        .optional()?)
}

/// Clear `g`'s dirty mark if it is still at `seq` (nothing changed since).
fn clear_dirty(conn: &Connection, g: &Group, seq: i64) -> Result<()> {
    conn.prepare_cached(
        "DELETE FROM rollup_dirty
         WHERE hour_ms = ?1 AND source_id = ?2 AND model = ?3 AND project = ?4 AND seq = ?5",
    )?
    .execute(params![g.hour_ms, g.source_id, g.model, g.project, seq])?;
    Ok(())
}

impl Store {
    /// Turn every dirty group into a record to save (it has rows) or delete
    /// (it has none, and its record was sent before). A group that is empty
    /// and was never sent just loses its mark. Safe to call repeatedly: the
    /// marks stay until [`Store::rollup_sent`] / [`Store::rollup_deleted`].
    pub fn rollup_pending(&self) -> Result<Vec<PendingRollup>> {
        let tx = self.conn.unchecked_transaction()?;
        let groups: Vec<(Group, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT hour_ms, source_id, model, project, seq FROM rollup_dirty
                 ORDER BY hour_ms, source_id, model, project",
            )?;
            stmt.query_map([], |r| {
                Ok((
                    Group {
                        hour_ms: r.get(0)?,
                        source_id: r.get(1)?,
                        model: r.get(2)?,
                        project: r.get(3)?,
                    },
                    r.get(4)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut out = Vec::with_capacity(groups.len());
        for (g, seq) in groups {
            let existing: Option<String> = tx
                .prepare_cached(
                    "SELECT name FROM rollup_key
                     WHERE hour_ms = ?1 AND source_id = ?2 AND model = ?3 AND project = ?4",
                )?
                .query_row(params![g.hour_ms, g.source_id, g.model, g.project], |r| {
                    r.get(0)
                })
                .optional()?;
            // A group named before may have been sent: its emptying is sent as a
            // delete (a delete of a record the server never got is harmless).
            let named_before = existing.is_some();
            let name = match existing {
                Some(n) => n,
                None => {
                    let n = rollup_name(
                        &self.machine_id,
                        g.hour_ms,
                        &g.source_id,
                        &g.model,
                        &g.project,
                    );
                    tx.prepare_cached(
                        "INSERT OR REPLACE INTO rollup_key (name, hour_ms, source_id, model, project)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                    )?
                    .execute(params![n, g.hour_ms, g.source_id, g.model, g.project])?;
                    n
                }
            };
            let (_, _, _, events) = group_amount(&tx, &self.machine_id, &g)?;
            if events > 0 {
                out.push(PendingRollup {
                    name,
                    delete: false,
                    seq,
                });
            } else if named_before {
                out.push(PendingRollup {
                    name,
                    delete: true,
                    seq,
                });
            } else {
                clear_dirty(&tx, &g, seq)?;
                tx.execute("DELETE FROM rollup_key WHERE name = ?1", [&name])?;
            }
        }
        tx.commit()?;
        Ok(out)
    }

    /// The current rollups of this machine's records `names`, with the
    /// change counter each was built at. Names whose group has no rows (or
    /// is unknown) are left out.
    pub fn local_rollups(&self, names: &[String]) -> Result<Vec<LocalRollup>> {
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let Some(g) = group_of_name(&self.conn, name)? else {
                continue;
            };
            let Some(source) = SourceKind::from_id(&g.source_id) else {
                continue;
            };
            let (tokens, cost_usd, unpriced_tokens, events) =
                group_amount(&self.conn, &self.machine_id, &g)?;
            if events == 0 {
                continue;
            }
            out.push(LocalRollup {
                seq: dirty_seq(&self.conn, &g)?.unwrap_or(0),
                rollup: Rollup {
                    name: name.clone(),
                    machine_id: self.machine_id.clone(),
                    hour_ms: g.hour_ms,
                    source,
                    model: g.model,
                    project: (!g.project.is_empty()).then_some(g.project),
                    tokens,
                    cost_usd,
                    unpriced_tokens,
                    events,
                },
            });
        }
        Ok(out)
    }

    /// The server saved record `name`, built at change counter `seq`.
    /// Clears its dirty mark unless the group changed meanwhile.
    pub fn rollup_sent(&self, name: &str, seq: i64) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        if let Some(g) = group_of_name(&tx, name)? {
            clear_dirty(&tx, &g, seq)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The server deleted record `name` (or never had it). Clears its dirty
    /// mark unless the group changed meanwhile, and forgets the name once
    /// nothing is pending for it.
    pub fn rollup_deleted(&self, name: &str, seq: i64) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        if let Some(g) = group_of_name(&tx, name)? {
            clear_dirty(&tx, &g, seq)?;
            if dirty_seq(&tx, &g)?.is_none() {
                tx.execute("DELETE FROM rollup_key WHERE name = ?1", [name])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Groups changed since they were last sent.
    pub fn pending_rollup_count(&self) -> Result<u64> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM rollup_dirty", [], |r| r.get(0))?;
        Ok(from_db(n))
    }

    /// The opaque CloudKit change token of the last download (what the
    /// next download continues from). Goes with the downloaded data:
    /// [`Store::clear_remote`] forgets it.
    pub fn sync_change_token(&self) -> Result<Option<Vec<u8>>> {
        Ok(self
            .setting(keys::CHANGE_TOKEN)?
            .and_then(|hex| decode_hex(&hex)))
    }

    /// Start over with an empty (or different) iCloud account or zone:
    /// mark every group this machine owns dirty, so the next sync uploads
    /// all of it again.
    pub fn reset_sync(&self) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM rollup_key", [])?;
        let n = tx.execute(
            "INSERT INTO rollup_dirty (hour_ms, source_id, model, project)
             SELECT DISTINCT (ts_utc / 3600000) * 3600000, source_id, model, ifnull(project, '')
             FROM usage_event WHERE origin_machine = ?1 AND true
             ON CONFLICT DO UPDATE SET seq = seq + 1",
            [&self.machine_id],
        )?;
        tx.commit()?;
        Ok(n as u64)
    }

    /// Store one page of a download in one transaction: other machines'
    /// rollups and descriptions, deleted records (`machine-<id>` names
    /// delete a description), and the change token the page ends at, so a
    /// crash can't skip or half-apply a download. This machine's own
    /// records are ignored. The first rollup from a machine replaces its
    /// legacy rows imported from the file archive, so they don't count
    /// twice. Returns the rollups stored or removed.
    pub fn apply_remote(
        &self,
        upserts: &[Rollup],
        machines: &[RemoteMachine],
        deletes: &[String],
        token: Option<&[u8]>,
    ) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let mut changed = 0u64;
        let mut handed_off: HashSet<&str> = HashSet::new();
        for r in upserts {
            if r.machine_id == self.machine_id || r.machine_id.is_empty() {
                continue;
            }
            if handed_off.insert(&r.machine_id) {
                tx.execute(
                    "DELETE FROM usage_event WHERE origin_machine = ?1",
                    [&r.machine_id],
                )?;
            }
            let t = &r.tokens;
            changed += tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO remote_rollup (name, machine_id, source_id, ts_utc,
                        model, project, input, output, reasoning, cache_read, cache_write_5m,
                        cache_write_1h, cost_usd, unpriced_tokens, events)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                )?
                .execute(params![
                    r.name,
                    r.machine_id,
                    r.source.id(),
                    r.hour_ms,
                    r.model,
                    r.project,
                    to_db(t.input),
                    to_db(t.output),
                    to_db(t.reasoning),
                    to_db(t.cache_read),
                    to_db(t.cache_write_5m),
                    to_db(t.cache_write_1h),
                    if r.cost_usd.is_finite() {
                        r.cost_usd
                    } else {
                        0.0
                    },
                    to_db(r.unpriced_tokens),
                    to_db(r.events),
                ])? as u64;
        }
        for m in machines {
            if m.machine_id == self.machine_id || m.machine_id.is_empty() {
                continue;
            }
            tx.prepare_cached(
                "INSERT OR REPLACE INTO remote_machine
                    (machine_id, name, hardware_model, app_version, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                m.machine_id,
                m.name,
                m.hardware_model,
                m.app_version,
                m.updated_ms
            ])?;
        }
        for name in deletes {
            match name.strip_prefix("machine-") {
                Some(id) => {
                    tx.execute("DELETE FROM remote_machine WHERE machine_id = ?1", [id])?;
                }
                None => {
                    changed +=
                        tx.execute("DELETE FROM remote_rollup WHERE name = ?1", [name])? as u64;
                }
            }
        }
        if let Some(token) = token {
            set_kv(&tx, "setting", keys::CHANGE_TOKEN, &encode_hex(token))?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Forget everything downloaded from iCloud (signed out, account
    /// switched, zone deleted). Returns the rollups removed.
    pub fn clear_remote(&self) -> Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let n = tx.execute("DELETE FROM remote_rollup", [])?;
        tx.execute("DELETE FROM remote_machine", [])?;
        tx.execute("DELETE FROM setting WHERE key = ?1", [keys::CHANGE_TOKEN])?;
        tx.commit()?;
        Ok(n as u64)
    }

    /// Other machines with rollups here, by id.
    pub fn sync_machines(&self) -> Result<Vec<SyncMachine>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.machine_id, COUNT(*), TOTAL(r.events), MIN(r.ts_utc), MAX(r.ts_utc),
                    m.name, m.hardware_model, m.app_version, m.updated_ms
             FROM remote_rollup r LEFT JOIN remote_machine m ON m.machine_id = r.machine_id
             GROUP BY r.machine_id ORDER BY r.machine_id",
        )?;
        let rows = stmt.query_map([], |r| {
            let machine_id: String = r.get(0)?;
            let name: Option<String> = r.get(5)?;
            Ok(SyncMachine {
                info: match name {
                    Some(name) => Some(RemoteMachine {
                        machine_id: machine_id.clone(),
                        name,
                        hardware_model: r.get(6)?,
                        app_version: r.get(7)?,
                        updated_ms: r.get(8)?,
                    }),
                    None => None,
                },
                machine_id,
                rollups: from_db(r.get(1)?),
                events: r.get::<_, f64>(2)? as u64,
                first_hour_ms: r.get(3)?,
                last_hour_ms: r.get(4)?,
            })
        })?;
        let mut out: BTreeMap<String, SyncMachine> = BTreeMap::new();
        for m in rows {
            let m = m?;
            out.insert(m.machine_id.clone(), m);
        }
        Ok(out.into_values().collect())
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}
