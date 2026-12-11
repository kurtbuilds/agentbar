//! Applying a fresh models.dev table (SPEC §5 "Refresh").
//!
//! The caller downloads `https://models.dev/api.json` (the app at most once a
//! day) and hands the JSON to [`Engine::apply_models_dev`]. The new table is
//! merged over the active one and the bundled snapshot, so a model that
//! models.dev drops keeps its last known price and old events stay priced.

use super::{Pricing, PricingError};
use crate::ingest::{Engine, IngestError, now_ms};
use crate::settings::keys::LAST_PRICE_REFRESH_MS;

#[derive(Debug, thiserror::Error)]
pub enum PriceRefreshError {
    #[error("invalid models.dev data: {0}")]
    Parse(#[from] PricingError),
    #[error(transparent)]
    Ingest(#[from] IngestError),
}

/// Outcome of [`Engine::apply_models_dev`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PriceRefresh {
    /// The active table changed (and stored costs were recomputed).
    pub changed: bool,
    /// Models in the active table afterwards.
    pub models: usize,
    /// Events whose cost was recomputed.
    pub repriced: u64,
}

impl Pricing {
    /// `self` with every model of `older` that `self` lacks: the union, with
    /// `self`'s prices winning.
    pub fn merged_over(&self, older: &Pricing) -> Pricing {
        let mut models = older.models().clone();
        models.extend(self.models().iter().map(|(k, v)| (k.clone(), v.clone())));
        Pricing::from_models(models)
    }
}

impl Engine {
    /// Make a freshly downloaded models.dev `api.json` the active price
    /// table, merged over the current table and the bundled snapshot (newest
    /// prices win; models that disappeared keep their last price). Records
    /// the refresh time in `setting` even when nothing changed. Invalid JSON
    /// changes nothing.
    pub fn apply_models_dev(&self, json: &str) -> Result<PriceRefresh, PriceRefreshError> {
        let fresh = Pricing::from_models_dev_json(json)?;
        let current = self.sync_pricing().map_err(IngestError::from)?;
        let merged = fresh.merged_over(&current.merged_over(&Pricing::bundled()));
        let changed = merged.version() != current.version();
        let models = merged.len();
        let repriced = if changed {
            self.set_pricing(merged)?
        } else {
            0
        };
        self.store()
            .set_setting(LAST_PRICE_REFRESH_MS, &now_ms().to_string())
            .map_err(IngestError::from)?;
        Ok(PriceRefresh {
            changed,
            models,
            repriced,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{SourceKind, TokenBreakdown, UsageEvent};
    use crate::parser::Env;
    use crate::store::{EventRecord, Store};

    fn engine() -> (tempfile::TempDir, Engine) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agentbar.sqlite")).unwrap();
        (dir, Engine::new(store, vec![], Env::default()).unwrap())
    }

    fn json(models: &[(&str, f64)]) -> String {
        let models: Vec<String> = models
            .iter()
            .map(|(id, input)| format!(r#""{id}": {{"cost": {{"input": {input}, "output": 1}}}}"#))
            .collect();
        format!(r#"{{"anthropic": {{"models": {{{}}}}}}}"#, models.join(","))
    }

    fn event(model: &str) -> EventRecord {
        EventRecord {
            event: UsageEvent {
                source: SourceKind::Claude,
                dedup_key: model.into(),
                ts_ms: 1_700_000_000_000,
                model: model.into(),
                session_id: None,
                cwd: None,
                tokens: TokenBreakdown {
                    input: 1_000_000,
                    ..Default::default()
                },
            },
            project: None,
            parser_version: 1,
        }
    }

    fn cost(e: &Engine, model: &str) -> Option<f64> {
        e.store()
            .get_event(SourceKind::Claude, model)
            .unwrap()
            .unwrap()
            .cost_usd
    }

    #[test]
    fn refresh_adds_and_reprices_and_keeps_removed_models() {
        let (_d, e) = engine();
        let bundled = Pricing::bundled().len();
        e.store()
            .upsert_events(&[event("claude-zeta-1"), event("claude-eta-1")])
            .unwrap();
        e.reprice().unwrap();
        assert_eq!(cost(&e, "claude-zeta-1"), None, "unknown before refresh");

        let r = e
            .apply_models_dev(&json(&[("claude-zeta-1", 2.0), ("claude-eta-1", 4.0)]))
            .unwrap();
        assert!(r.changed);
        assert_eq!(r.models, bundled + 2, "bundled models are kept");
        assert_eq!(r.repriced, 2);
        assert_eq!(cost(&e, "claude-zeta-1"), Some(2.0));
        assert!(
            e.store()
                .settings()
                .unwrap()
                .last_price_refresh_ms
                .is_some()
        );

        // models.dev drops eta and changes zeta: eta keeps its last price.
        let r = e
            .apply_models_dev(&json(&[("claude-zeta-1", 3.0)]))
            .unwrap();
        assert!(r.changed);
        assert_eq!(cost(&e, "claude-zeta-1"), Some(3.0));
        assert_eq!(cost(&e, "claude-eta-1"), Some(4.0));

        // The same data again changes nothing.
        let r = e
            .apply_models_dev(&json(&[("claude-zeta-1", 3.0)]))
            .unwrap();
        assert!(!r.changed);
        assert_eq!(r.repriced, 0);
    }

    #[test]
    fn invalid_json_changes_nothing() {
        let (_d, e) = engine();
        let before = e.pricing().version();
        assert!(matches!(
            e.apply_models_dev("not json"),
            Err(PriceRefreshError::Parse(_))
        ));
        assert!(e.apply_models_dev("{}").is_err());
        assert_eq!(e.pricing().version(), before);
        assert_eq!(e.store().settings().unwrap().last_price_refresh_ms, None);
    }
}
