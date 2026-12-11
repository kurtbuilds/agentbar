//! Fill `usage_event.cost_usd` from a [`Pricing`] table.

use super::{Result, Store, from_db};
use crate::model::TokenBreakdown;
use crate::pricing::Pricing;
use rusqlite::params;

impl Store {
    /// (Re)compute `cost_usd` for every event not yet priced with
    /// `pricing.version()` — new or merged rows (NULL version) and rows priced
    /// by an older table. Unknown models get `cost_usd = NULL` with the current
    /// version, so they are not retried until the table changes.
    /// Returns the number of rows updated.
    pub fn reprice(&self, pricing: &Pricing) -> Result<u64> {
        let version = pricing.version();
        let tx = self.conn.unchecked_transaction()?;
        let rows: Vec<(i64, String, TokenBreakdown)> = {
            let mut stmt = tx.prepare(
                "SELECT rowid, model, input, output, reasoning, cache_read, cache_write_5m,
                        cache_write_1h
                 FROM usage_event WHERE price_version IS NULL OR price_version != ?1",
            )?;
            stmt.query_map([version], |r| {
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
        tx.commit()?;
        Ok(rows.len() as u64)
    }
}
