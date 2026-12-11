//! The active price table, persisted in the `price` table.
//!
//! Every process (CLI, app) prices events from the table stored here, so two
//! processes holding different in-memory tables (bundled vs refreshed) never
//! fight over `usage_event.price_version`. Only an explicit
//! [`crate::Engine::set_pricing`] replaces it; a fresh database is seeded
//! with the bundled snapshot.

use super::{Result, Store, StoreError, get_kv, set_kv};
use crate::pricing::{ContextTier, ModelPrice, Pricing, Provider, Rates};
use rusqlite::params;
use std::collections::BTreeMap;

/// `meta` key holding the active table's [`Pricing::version`], so a process
/// can tell cheaply whether its in-memory copy is current.
const ACTIVE_PRICE_VERSION: &str = "price_version";

fn tier_json(t: &ContextTier) -> String {
    serde_json::json!({
        "above_tokens": t.above_tokens,
        "input": t.input,
        "output": t.output,
        "cache_read": t.cache_read,
        "cache_write": t.cache_write,
    })
    .to_string()
}

fn tier_from_json(s: &str) -> Option<ContextTier> {
    let v: serde_json::Value = serde_json::from_str(s).ok()?;
    let f = |k: &str| v.get(k).and_then(serde_json::Value::as_f64);
    Some(ContextTier {
        above_tokens: v.get("above_tokens")?.as_u64()?,
        input: f("input"),
        output: f("output"),
        cache_read: f("cache_read"),
        cache_write: f("cache_write"),
    })
}

impl Store {
    /// Version of the active price table, if one is stored.
    pub fn active_price_version(&self) -> Result<Option<i64>> {
        Ok(get_kv(&self.conn, "meta", ACTIVE_PRICE_VERSION)?.and_then(|v| v.parse().ok()))
    }

    /// The active price table, or `None` if none was stored yet.
    pub fn active_pricing(&self) -> Result<Option<Pricing>> {
        let mut stmt = self.conn.prepare(
            "SELECT model, input, output, cache_read, cache_write_5m, tiers, source FROM price",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<f64>>(1)?,
                r.get::<_, Option<f64>>(2)?,
                r.get::<_, Option<f64>>(3)?,
                r.get::<_, Option<f64>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?;
        let mut models = BTreeMap::new();
        for row in rows {
            let (model, input, output, cache_read, cache_write, tiers, source) = row?;
            let (Some(input), Some(output), Some(provider)) =
                (input, output, source.as_deref().and_then(Provider::from_id))
            else {
                continue;
            };
            models.insert(
                model,
                ModelPrice {
                    provider,
                    base: Rates {
                        input,
                        output,
                        cache_read,
                        cache_write,
                    },
                    tier: tiers.as_deref().and_then(tier_from_json),
                },
            );
        }
        Ok((!models.is_empty()).then(|| Pricing::from_models(models)))
    }

    /// Make `pricing` the active table for every process using this database.
    /// Does not reprice; see [`Store::reprice`].
    pub fn set_active_pricing(&self, pricing: &Pricing) -> Result<()> {
        if pricing.is_empty() {
            return Err(StoreError::Corrupt(
                "refusing to store an empty price table".into(),
            ));
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM price", [])?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO price (model, input, output, cache_read, cache_write_5m,
                    cache_write_1h, tiers, source, version)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8)",
            )?;
            for (model, p) in pricing.models() {
                insert.execute(params![
                    model,
                    p.base.input,
                    p.base.output,
                    p.base.cache_read,
                    p.base.cache_write,
                    p.tier.as_ref().map(tier_json),
                    p.provider.id(),
                    pricing.version(),
                ])?;
            }
        }
        set_kv(
            &tx,
            "meta",
            ACTIVE_PRICE_VERSION,
            &pricing.version().to_string(),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The active table, seeding it with `default` if none is stored yet.
    pub fn active_pricing_or_seed(&self, default: impl FnOnce() -> Pricing) -> Result<Pricing> {
        if let Some(p) = self.active_pricing()? {
            return Ok(p);
        }
        let p = default();
        self.set_active_pricing(&p)?;
        Ok(p)
    }
}
