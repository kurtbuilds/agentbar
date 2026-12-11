//! Fill `usage_event.cost_usd` from a [`Pricing`] table.

use super::{Result, Store, from_db, get_kv, set_kv};
use crate::model::TokenBreakdown;
use crate::pricing::Pricing;
use rusqlite::params;

/// `meta` key: the price version every priced row was computed with.
const COSTS_PRICED_WITH: &str = "costs_price_version";

impl Store {
    /// Price every event that is not priced with `pricing.version()`.
    ///
    /// Normally only rows left unpriced (`price_version IS NULL`, e.g. written
    /// by [`Store::upsert_events`]) need work; they are found through a
    /// partial index, so this is cheap on every ingest. Only when the table
    /// changed since the last pass (`meta.costs_price_version` differs) are
    /// all rows checked. Unknown models get `cost_usd = NULL` with the current
    /// version, so they are not retried until the table changes.
    /// Returns the number of rows updated.
    pub fn reprice(&self, pricing: &Pricing) -> Result<u64> {
        let version = pricing.version();
        let tx = self.conn.unchecked_transaction()?;
        let priced_with = get_kv(&tx, "meta", COSTS_PRICED_WITH)?;
        let all = priced_with.as_deref() != Some(version.to_string().as_str());
        // The cheap form matches the partial index `usage_event_unpriced`.
        let (filter, args): (&str, Vec<i64>) = if all {
            (
                "price_version IS NULL OR price_version != ?1",
                vec![version],
            )
        } else {
            ("price_version IS NULL", vec![])
        };
        let rows: Vec<(i64, String, TokenBreakdown)> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT rowid, model, input, output, reasoning, cache_read, cache_write_5m,
                        cache_write_1h
                 FROM usage_event WHERE {filter}"
            ))?;
            stmt.query_map(rusqlite::params_from_iter(args), |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    TokenBreakdown {
                        input: from_db(r.get(2)?),
                        output: from_db(r.get(3)?),
                        reasoning: from_db(r.get(4)?),
                        cache_read: from_db(r.get(5)?),
                        cache_write_5m: from_db(r.get(6)?),
                        cache_write_1h: from_db(r.get(7)?),
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        {
            let mut update = tx.prepare(
                "UPDATE usage_event SET cost_usd = ?2, price_version = ?3 WHERE rowid = ?1",
            )?;
            for (rowid, model, tokens) in &rows {
                update.execute(params![rowid, pricing.cost(model, tokens), version])?;
            }
        }
        if all {
            set_kv(&tx, "meta", COSTS_PRICED_WITH, &version.to_string())?;
        }
        tx.commit()?;
        Ok(rows.len() as u64)
    }
}
