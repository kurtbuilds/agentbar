//! Estimated API cost (SPEC.md §5).
//!
//! Prices come from a models.dev snapshot (Anthropic, OpenAI and Google
//! providers) bundled at compile time; `scripts/trim-models-dev.py` produces
//! it. [`Pricing::from_models_dev_json`] also accepts a full models.dev
//! `api.json`, for the refresh in a later PR.
//!
//! The cost formula follows tokscale's `compute_cost` and its request-wide
//! long-context paths (MIT, `crates/tokscale-core/src/pricing/lookup.rs`:
//! `compute_cost`, `compute_anthropic_haiku_55_full_request_100k_cost`,
//! `uses_openai_full_request_272k_pricing`,
//! `compute_google_gemini_full_request_200k_cost`). All three providers price
//! long context per request: when a request's prompt
//! (`input + cache_read + cache_write`) exceeds the tier size, every token of
//! that request is billed at the tier's rates.
//!
//! A model id ending in [`PRIORITY_SUFFIX`] (Codex calls on OpenAI's
//! priority service tier) is priced as the base model times
//! [`PRIORITY_MULTIPLIER`], long-context tier included, like tokscale.

mod refresh;
mod resolve;

/// Appended by parsers to the model id of a call made on the priority
/// service tier, e.g. `gpt-5.5 (priority)`.
pub const PRIORITY_SUFFIX: &str = " (priority)";

/// Priority processing costs twice the standard rate.
pub const PRIORITY_MULTIPLIER: f64 = 2.0;

pub use refresh::{PriceRefresh, PriceRefreshError};

use crate::model::TokenBreakdown;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};

/// The bundled models.dev snapshot.
pub const BUNDLED_MODELS_DEV: &str = include_str!("../../data/models-dev.json");

/// Bump when resolution or the cost formula changes, so stored costs are
/// recomputed even if the price data is unchanged.
const ALGORITHM_VERSION: u64 = 3;

const PROVIDERS: [Provider; 3] = [Provider::Anthropic, Provider::OpenAi, Provider::Google];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Provider {
    Anthropic,
    OpenAi,
    Google,
}

impl Provider {
    /// The models.dev provider id (also stored in `price.source`).
    pub fn id(self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::OpenAi => "openai",
            Provider::Google => "google",
        }
    }

    pub fn from_id(id: &str) -> Option<Provider> {
        PROVIDERS.into_iter().find(|p| p.id() == id)
    }
}

/// USD per **million** tokens (models.dev units).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rates {
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

/// A long-context rate card: applies to a whole request whose prompt exceeds
/// `above_tokens`. Missing rates fall back to the base card.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContextTier {
    pub above_tokens: u64,
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelPrice {
    pub provider: Provider,
    pub base: Rates,
    pub tier: Option<ContextTier>,
}

impl ModelPrice {
    /// Cost in USD of one request (or of a sum of requests too small to hit
    /// a long-context tier).
    pub fn cost(&self, t: &TokenBreakdown) -> f64 {
        let prompt = t.input + t.cache_read + t.cache_write_5m + t.cache_write_1h;
        let mut r = self.base;
        if let Some(tier) = self.tier.filter(|tier| prompt > tier.above_tokens) {
            r.input = tier.input.unwrap_or(r.input);
            r.output = tier.output.unwrap_or(r.output);
            r.cache_read = tier.cache_read.or(r.cache_read);
            r.cache_write = tier.cache_write.or(r.cache_write);
        }
        // Defaults for rates the data does not publish. Anthropic's
        // convention: read = 0.1×, 5m write = 1.25×, 1h write = 2× input.
        // Other providers bill cache writes as ordinary input.
        let anthropic = self.provider == Provider::Anthropic;
        let cache_read = r.cache_read.unwrap_or(r.input * 0.1);
        let write_5m = r
            .cache_write
            .unwrap_or(if anthropic { r.input * 1.25 } else { r.input });
        let write_1h = if anthropic { r.input * 2.0 } else { write_5m };
        (t.input as f64 * r.input
            + (t.output + t.reasoning) as f64 * r.output
            + t.cache_read as f64 * cache_read
            + t.cache_write_5m as f64 * write_5m
            + t.cache_write_1h as f64 * write_1h)
            / 1_000_000.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PricingError {
    #[error("invalid models.dev json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("models.dev data has no usable prices")]
    Empty,
}

// ---- models.dev wire format ---------------------------------------------

#[derive(Deserialize)]
struct MdProvider {
    #[serde(default)]
    models: HashMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct MdModel {
    id: Option<String>,
    cost: Option<MdCost>,
}

#[derive(Deserialize)]
struct MdRates {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

#[derive(Deserialize)]
struct MdCost {
    #[serde(flatten)]
    rates: MdRates,
    /// Kept raw so one malformed/unknown tier entry can't reject the dataset.
    #[serde(default)]
    tiers: Vec<serde_json::Value>,
    context_over_200k: Option<MdRates>,
}

#[derive(Deserialize)]
struct MdTier {
    #[serde(flatten)]
    rates: MdRates,
    tier: MdTierHeader,
}

#[derive(Deserialize)]
struct MdTierHeader {
    #[serde(rename = "type")]
    kind: String,
    size: u64,
}

fn valid(v: Option<f64>) -> Option<f64> {
    v.filter(|v| v.is_finite() && *v >= 0.0)
}

fn to_price(provider: Provider, cost: MdCost) -> Option<ModelPrice> {
    let base = Rates {
        input: valid(cost.rates.input)?,
        output: valid(cost.rates.output)?,
        cache_read: valid(cost.rates.cache_read),
        cache_write: valid(cost.rates.cache_write),
    };
    let tier_of = |above_tokens: u64, r: &MdRates| ContextTier {
        above_tokens,
        input: valid(r.input),
        output: valid(r.output),
        cache_read: valid(r.cache_read),
        cache_write: valid(r.cache_write),
    };
    let tier = cost
        .tiers
        .into_iter()
        .filter_map(|v| serde_json::from_value::<MdTier>(v).ok())
        .filter(|t| t.tier.kind == "context")
        .min_by_key(|t| t.tier.size)
        .map(|t| tier_of(t.tier.size, &t.rates))
        .or_else(|| cost.context_over_200k.as_ref().map(|r| tier_of(200_000, r)));
    Some(ModelPrice {
        provider,
        base,
        tier,
    })
}

// ---- price table ----------------------------------------------------------

/// A price table plus model-id resolution.
pub struct Pricing {
    models: BTreeMap<String, ModelPrice>,
    version: i64,
    resolved: Mutex<HashMap<String, Option<String>>>,
}

impl std::fmt::Debug for Pricing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pricing")
            .field("models", &self.models.len())
            .field("version", &self.version)
            .finish()
    }
}

impl Clone for Pricing {
    fn clone(&self) -> Pricing {
        Pricing {
            models: self.models.clone(),
            version: self.version,
            resolved: Mutex::default(),
        }
    }
}

fn fnv1a(hash: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *hash ^= u64::from(*b);
        *hash = hash.wrapping_mul(0x100_0000_01b3);
    }
}

impl Pricing {
    /// The compiled-in snapshot (parsed once per process).
    pub fn bundled() -> Pricing {
        static BUNDLED: OnceLock<Pricing> = OnceLock::new();
        BUNDLED
            .get_or_init(|| {
                Pricing::from_models_dev_json(BUNDLED_MODELS_DEV).expect("bundled pricing parses")
            })
            .clone()
    }

    /// Parse models.dev `api.json` (full or trimmed). Only the Anthropic,
    /// OpenAI and Google providers are used.
    pub fn from_models_dev_json(json: &str) -> Result<Pricing, PricingError> {
        let mut providers: HashMap<String, serde_json::Value> = serde_json::from_str(json)?;
        let mut models = BTreeMap::new();
        for provider in PROVIDERS {
            let Some(p) = providers.remove(provider.id()) else {
                continue;
            };
            let Ok(p) = serde_json::from_value::<MdProvider>(p) else {
                continue;
            };
            for (key, m) in p.models {
                // Decode each model on its own: one odd entry must not reject the rest.
                let Ok(m) = serde_json::from_value::<MdModel>(m) else {
                    continue;
                };
                let id = m.id.unwrap_or(key).to_ascii_lowercase();
                if let Some(price) = m.cost.and_then(|c| to_price(provider, c)) {
                    models.insert(id, price);
                }
            }
        }
        if models.is_empty() {
            return Err(PricingError::Empty);
        }
        Ok(Pricing::from_models(models))
    }

    pub fn from_models(models: BTreeMap<String, ModelPrice>) -> Pricing {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        fnv1a(&mut h, &ALGORITHM_VERSION.to_le_bytes());
        for (k, p) in &models {
            fnv1a(&mut h, k.as_bytes());
            fnv1a(&mut h, format!("{p:?}").as_bytes());
        }
        Pricing {
            models,
            // Positive, fits SQLite INTEGER.
            version: (h >> 1) as i64,
            resolved: Mutex::default(),
        }
    }

    /// Identifies the table *and* algorithm; stored as `usage_event.price_version`.
    pub fn version(&self) -> i64 {
        self.version
    }

    pub fn len(&self) -> usize {
        self.models.len()
    }

    /// Every priced model, by pricing key.
    pub fn models(&self) -> &BTreeMap<String, ModelPrice> {
        &self.models
    }

    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    /// The pricing key `model` resolves to, or `None` if unknown. A
    /// [`PRIORITY_SUFFIX`] is ignored: the key is the base model's.
    pub fn resolve(&self, model: &str) -> Option<String> {
        let model = model.strip_suffix(PRIORITY_SUFFIX).unwrap_or(model);
        let mut cache = self.resolved.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .entry(model.to_string())
            .or_insert_with(|| resolve::resolve(model, &|k| self.models.contains_key(k)))
            .clone()
    }

    /// The base model's rates; see [`Pricing::cost`] for the priority tier.
    pub fn price(&self, model: &str) -> Option<&ModelPrice> {
        self.models.get(&self.resolve(model)?)
    }

    /// Estimated USD cost of one request; `None` for unknown models.
    pub fn cost(&self, model: &str, tokens: &TokenBreakdown) -> Option<f64> {
        let multiplier = if model.ends_with(PRIORITY_SUFFIX) {
            PRIORITY_MULTIPLIER
        } else {
            1.0
        };
        Some(self.price(model)?.cost(tokens) * multiplier)
    }
}

#[cfg(test)]
mod tests;
