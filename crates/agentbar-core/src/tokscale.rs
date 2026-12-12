//! The JSON body of tokscale's `POST /api/submit` (https://tokscale.ai), built
//! from this machine's own usage.
//!
//! The shape follows tokscale's server-side validator
//! (`packages/frontend/src/lib/validation/submission.ts` in
//! https://github.com/junhoyeo/tokscale) and the summary rules of its CLI
//! (`crates/tokscale-core/src/aggregator.rs`):
//! - one [`Contribution`] per calendar day (midnight to midnight in the given
//!   timezone, as tokscale buckets days), each with one [`ClientRow`] per
//!   source and model;
//! - day totals, the per-day token breakdown, [`Summary`] and [`Year`]s are
//!   sums of those rows, so the server's consistency checks hold by
//!   construction;
//! - `intensity` is cost-relative (0-4), as tokscale computes it;
//! - Codex's priority tier is not part of the model id, as in tokscale.
//!
//! Optional protocol fields that only make sense for tokscale's own parsers
//! (`scanScope`, `timeMetrics`, `provenance`) are left out; without
//! `scanScope` the server overwrites each submitted (day, client) cell.
//!
//! Only this machine's events are included (see
//! [`crate::Queries::local_model_buckets`]): each machine submits its own
//! usage, so usage synced from other Macs is never counted twice.
//!
//! Sending is the app's job (it owns networking); this module also reads the
//! sign-in `tokscale login` saved and keeps the outcome of the last attempt
//! in the `setting` table ([`SubmitStatus`]).

use crate::aggregate::{add_amount, logical_day};
use crate::model::SourceKind;
use crate::pricing::PRIORITY_SUFFIX;
use crate::query::Amount;
use crate::store::{ModelBucket, Queries, Result, Store};
use crate::time::DayBoundary;
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Model id sent for events whose model is empty (the server requires one).
pub const UNKNOWN_MODEL: &str = "unknown";

/// Top-level submission body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Payload {
    pub meta: Meta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<Device>,
    pub summary: Summary,
    pub years: Vec<Year>,
    pub contributions: Vec<Contribution>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    /// RFC 3339 UTC time the payload was built.
    pub generated_at: String,
    /// Client version label, at most 20 characters (stored as `cli_version`).
    pub version: String,
    pub date_range: DayRange,
}

/// Inclusive range of `YYYY-MM-DD` days.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DayRange {
    pub start: String,
    pub end: String,
}

/// The submitting device. tokscale stores and replaces usage per device, so
/// reusing the id `tokscale submit` uses on this machine makes the two
/// replace each other's cells instead of adding up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Device {
    /// 1-96 characters of `[A-Za-z0-9._:-]`.
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Device {
    /// Whether `id` passes the server's device id rule.
    pub fn is_valid_id(id: &str) -> bool {
        (1..=96).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub total_tokens: u64,
    pub total_cost: f64,
    /// Days in `contributions`.
    pub total_days: u64,
    /// Days with any tokens, cost or messages.
    pub active_days: u64,
    /// `total_cost / active_days`.
    pub average_per_day: f64,
    pub max_cost_in_single_day: f64,
    /// Sorted, distinct client ids.
    pub clients: Vec<String>,
    /// Sorted, distinct model ids.
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Year {
    /// `YYYY`.
    pub year: String,
    pub total_tokens: u64,
    pub total_cost: f64,
    pub range: DayRange,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contribution {
    /// `YYYY-MM-DD`; unique across the payload.
    pub date: String,
    pub totals: DayTotals,
    /// 0-4, from this day's cost relative to the costliest day.
    pub intensity: u8,
    pub token_breakdown: Tokens,
    pub clients: Vec<ClientRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DayTotals {
    pub tokens: u64,
    pub cost: f64,
    pub messages: u64,
    /// `Some(false)` when some of the day's tokens have no known price, so
    /// `cost` is a lower bound and the server will not let it lower a stored
    /// cost. Absent means complete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_is_complete: Option<bool>,
}

/// tokscale's five token kinds. AgentBar's two cache-write tiers are summed
/// into `cache_write`; the other fields share AgentBar's conventions
/// (non-cached input, output excluding reasoning).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        [
            self.input,
            self.output,
            self.cache_read,
            self.cache_write,
            self.reasoning,
        ]
        .into_iter()
        .fold(0u64, u64::saturating_add)
    }

    fn add(&mut self, o: &Tokens) {
        self.input = self.input.saturating_add(o.input);
        self.output = self.output.saturating_add(o.output);
        self.cache_read = self.cache_read.saturating_add(o.cache_read);
        self.cache_write = self.cache_write.saturating_add(o.cache_write);
        self.reasoning = self.reasoning.saturating_add(o.reasoning);
    }
}

/// One client (source) and model on one day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientRow {
    /// tokscale client id; AgentBar's source ids are the same strings.
    pub client: String,
    pub model_id: String,
    pub tokens: Tokens,
    pub cost: f64,
    pub messages: u64,
}

/// Read this machine's usage of `sources` up to `now_ms` and build the
/// payload. Days run midnight to midnight in `tz`.
pub fn payload(
    q: &impl Queries,
    sources: &[SourceKind],
    tz: Tz,
    now_ms: i64,
    version: &str,
    device: Option<Device>,
) -> Result<Payload> {
    // Events stamped after `now` (clock skew, bad logs) would read as future
    // days, which the server rejects.
    let buckets = q.local_model_buckets(sources, i64::MIN, now_ms.saturating_add(1))?;
    Ok(build(&buckets, tz, now_ms, version, device))
}

/// Build the payload from per-model buckets (pure; see [`payload`]).
pub fn build(
    buckets: &[ModelBucket],
    tz: Tz,
    now_ms: i64,
    version: &str,
    device: Option<Device>,
) -> Payload {
    let boundary = DayBoundary::new(tz, 0);

    // day -> (source, model) -> amount
    let mut days: BTreeMap<NaiveDate, BTreeMap<(SourceKind, String), Amount>> = BTreeMap::new();
    for b in buckets {
        let Some(day) = logical_day(&boundary, b.start_ms) else {
            continue;
        };
        let model = model_id(&b.model);
        add_amount(
            days.entry(day)
                .or_default()
                .entry((b.source, model))
                .or_default(),
            &b.amount,
        );
    }

    let mut contributions: Vec<Contribution> = days
        .into_iter()
        .map(|(day, cells)| contribution(day, cells))
        .collect();
    set_intensities(&mut contributions);

    let today = logical_day(&boundary, now_ms)
        .map(fmt_day)
        .unwrap_or_else(|| "1970-01-01".into());
    let date_range = DayRange {
        start: contributions
            .first()
            .map_or_else(|| today.clone(), |c| c.date.clone()),
        end: contributions
            .last()
            .map_or_else(|| today.clone(), |c| c.date.clone()),
    };
    let generated_at = DateTime::<Utc>::from_timestamp_millis(now_ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true);

    Payload {
        meta: Meta {
            generated_at,
            version: version.chars().take(20).collect(),
            date_range,
        },
        device,
        summary: summary(&contributions),
        years: years(&contributions),
        contributions,
    }
}

/// tokscale's model id for a stored model: the priority-tier marker AgentBar
/// adds to Codex models is dropped (tokscale keeps the tier out of the model
/// id), so those calls merge into the base model's row. Their cost keeps
/// the priority price.
fn model_id(model: &str) -> String {
    let base = model.strip_suffix(PRIORITY_SUFFIX).unwrap_or(model).trim();
    if base.is_empty() {
        UNKNOWN_MODEL.to_string()
    } else {
        base.to_string()
    }
}

fn fmt_day(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

fn tokens_of(a: &Amount) -> Tokens {
    let t = &a.tokens;
    Tokens {
        input: t.input,
        output: t.output,
        cache_read: t.cache_read,
        cache_write: t.cache_write_5m.saturating_add(t.cache_write_1h),
        reasoning: t.reasoning,
    }
}

fn contribution(day: NaiveDate, cells: BTreeMap<(SourceKind, String), Amount>) -> Contribution {
    let mut breakdown = Tokens::default();
    let mut cost = 0.0;
    let mut messages = 0u64;
    let mut complete = true;
    let clients = cells
        .into_iter()
        .map(|((source, model), a)| {
            let tokens = tokens_of(&a);
            breakdown.add(&tokens);
            cost += a.cost_usd;
            messages = messages.saturating_add(a.events);
            complete &= a.unpriced_tokens == 0;
            ClientRow {
                client: source.id().to_string(),
                model_id: model,
                tokens,
                cost: a.cost_usd,
                messages: a.events,
            }
        })
        .collect();
    Contribution {
        date: fmt_day(day),
        totals: DayTotals {
            tokens: breakdown.total(),
            cost,
            messages,
            cost_is_complete: (!complete).then_some(false),
        },
        intensity: 0,
        token_breakdown: breakdown,
        clients,
    }
}

/// tokscale's `calculate_intensities_v2`: buckets of cost / max cost.
fn set_intensities(contributions: &mut [Contribution]) {
    let max = contributions
        .iter()
        .map(|c| c.totals.cost)
        .fold(0.0, f64::max);
    if max <= 0.0 {
        return;
    }
    for c in contributions {
        let ratio = c.totals.cost / max;
        c.intensity = if ratio >= 0.75 {
            4
        } else if ratio >= 0.5 {
            3
        } else if ratio >= 0.25 {
            2
        } else if ratio > 0.0 {
            1
        } else {
            0
        };
    }
}

/// tokscale's `calculate_summary_v2`.
fn summary(contributions: &[Contribution]) -> Summary {
    let total_tokens = contributions
        .iter()
        .map(|c| c.totals.tokens)
        .fold(0u64, u64::saturating_add);
    let total_cost: f64 = contributions.iter().map(|c| c.totals.cost).sum::<f64>() + 0.0;
    let active_days = contributions
        .iter()
        .filter(|c| c.totals.tokens > 0 || c.totals.cost > 0.0 || c.totals.messages > 0)
        .count() as u64;
    let mut clients = BTreeSet::new();
    let mut models = BTreeSet::new();
    for c in contributions {
        for r in &c.clients {
            clients.insert(r.client.clone());
            models.insert(r.model_id.clone());
        }
    }
    Summary {
        total_tokens,
        total_cost,
        total_days: contributions.len() as u64,
        active_days,
        average_per_day: if active_days > 0 {
            total_cost / active_days as f64
        } else {
            0.0
        },
        max_cost_in_single_day: contributions
            .iter()
            .map(|c| c.totals.cost)
            .fold(0.0, f64::max),
        clients: clients.into_iter().collect(),
        models: models.into_iter().collect(),
    }
}

/// tokscale's `calculate_years_v2`. `contributions` is sorted by date.
fn years(contributions: &[Contribution]) -> Vec<Year> {
    let mut out: Vec<Year> = Vec::new();
    for c in contributions {
        let year = c.date[..4].to_string();
        match out.last_mut() {
            Some(y) if y.year == year => {
                y.total_tokens = y.total_tokens.saturating_add(c.totals.tokens);
                y.total_cost += c.totals.cost;
                y.range.end = c.date.clone();
            }
            _ => out.push(Year {
                year,
                total_tokens: c.totals.tokens,
                total_cost: c.totals.cost,
                range: DayRange {
                    start: c.date.clone(),
                    end: c.date.clone(),
                },
            }),
        }
    }
    out
}

/// `agentbar-<version>` from a crate version, within the 20-character limit.
pub fn version_label(crate_version: &str) -> String {
    format!("agentbar-{crate_version}")
        .chars()
        .take(20)
        .collect()
}

/// tokscale's API origin (the CLI's default; `TOKSCALE_API_URL` overrides
/// it there).
pub const DEFAULT_API_URL: &str = "https://tokscale.ai";

/// The submit endpoint under `api_url`.
pub fn submit_url(api_url: &str) -> String {
    format!("{}/api/submit", api_url.trim_end_matches('/'))
}

/// tokscale's config folder, where `tokscale login` keeps its files.
fn config_dir(home: &Path) -> std::path::PathBuf {
    home.join(".config/tokscale")
}

/// The API token `tokscale login` saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    pub token: String,
    pub username: Option<String>,
}

/// `~/.config/tokscale/credentials.json` (`{"token", "username", ...}`), if
/// it holds a token. Read on every use, never copied: signing out with
/// `tokscale logout` stops submission.
pub fn read_credentials(home: &Path) -> Option<Credentials> {
    let text = std::fs::read_to_string(config_dir(home).join("credentials.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let token = v.get("token")?.as_str()?.trim();
    if token.is_empty() {
        return None;
    }
    let username = v
        .get("username")
        .and_then(|u| u.as_str())
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(String::from);
    Some(Credentials {
        token: token.to_string(),
        username,
    })
}

/// The device id in `~/.config/tokscale/device.json`, if present and valid.
pub fn read_device_id(home: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config_dir(home).join("device.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let id = v.get("id")?.as_str()?.trim().to_string();
    Device::is_valid_id(&id).then_some(id)
}

/// The device to submit as: tokscale's own id on this machine, so AgentBar
/// and `tokscale submit` replace each other's cells instead of adding up;
/// else `fallback_id` (AgentBar's machine id).
pub fn device(home: &Path, fallback_id: &str) -> Device {
    Device {
        id: read_device_id(home).unwrap_or_else(|| fallback_id.to_string()),
        name: None,
    }
}

/// `setting` keys of the submission status. Written only by
/// [`record_result`].
pub mod status_keys {
    pub const LAST_ATTEMPT_MS: &str = "tokscale.last_attempt_ms";
    pub const LAST_SUCCESS_MS: &str = "tokscale.last_success_ms";
    pub const LAST_ERROR: &str = "tokscale.last_error";
}

/// Outcome of past submissions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubmitStatus {
    pub last_attempt_ms: Option<i64>,
    pub last_success_ms: Option<i64>,
    /// The last attempt's error; `None` after a success.
    pub last_error: Option<String>,
}

/// Read the [`SubmitStatus`].
pub fn status(store: &Store) -> Result<SubmitStatus> {
    let ms = |k| -> Result<Option<i64>> { Ok(store.setting(k)?.and_then(|v| v.parse().ok())) };
    Ok(SubmitStatus {
        last_attempt_ms: ms(status_keys::LAST_ATTEMPT_MS)?,
        last_success_ms: ms(status_keys::LAST_SUCCESS_MS)?,
        last_error: store
            .setting(status_keys::LAST_ERROR)?
            .filter(|e| !e.is_empty()),
    })
}

/// Record an attempt at `now_ms`: `error == None` is a success.
pub fn record_result(store: &Store, now_ms: i64, error: Option<&str>) -> Result<()> {
    store.set_setting(status_keys::LAST_ATTEMPT_MS, &now_ms.to_string())?;
    match error {
        None => {
            store.set_setting(status_keys::LAST_SUCCESS_MS, &now_ms.to_string())?;
            store.delete_setting(status_keys::LAST_ERROR)
        }
        Some(e) => store.set_setting(status_keys::LAST_ERROR, e),
    }
}

#[cfg(test)]
mod tests;
