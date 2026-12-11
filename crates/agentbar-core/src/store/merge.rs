//! How a stored `usage_event` row and a newly parsed copy of the same call
//! `(source, dedup_key)` combine.
//!
//! Every row records the `parser_version` that produced it:
//! - **newer parser** → the incoming copy **replaces** the row (tokens, model,
//!   timestamp, session, cwd/project; cost is recomputed). A parser fix can
//!   therefore lower an over-counted value or correct a wrong model.
//! - **same parser** → the copies are **merged** (streaming duplicates,
//!   resumed sessions that copy history, re-parses):
//!   - tokens: [`merge_tokens`] (field-wise max with the cache-write split rule);
//!   - `ts`: the earliest;
//!   - `model`, `session_id`, `cwd`, `project`: a non-empty value beats an
//!     empty one; between two non-empty values the copy with the earlier
//!     timestamp wins (ties keep the stored value). `cwd` and `project` are
//!     taken together, since the project is derived from the cwd.
//! - **older parser** → the incoming copy is ignored.
//!
//! Provenance ([`super::Origin`]) combines independently of the parser
//! version, see [`merge_origin`].

use super::{EventRecord, Origin, StoredEvent};
use crate::model::TokenBreakdown;

/// Merge two copies of the same model call produced by the same parser.
///
/// Field-wise max, except cache writes. A record may carry only the
/// cache-write *total* (put in `cache_write_5m`) while another copy of the same
/// call carries the 5m/1h split. Taking a plain max would count the 1h part
/// twice (`5m = 500, 1h = 300` for a 500-token write), so:
///
/// ```text
/// total = max(a.5m + a.1h, b.5m + b.1h)
/// 1h    = max(a.1h, b.1h)
/// 5m    = total - 1h
/// ```
///
/// With no split on either side this is the plain max. Parsers that merge
/// duplicates themselves must use this function too, so a merge gives the
/// same result in the parser and in the store.
pub fn merge_tokens(a: &TokenBreakdown, b: &TokenBreakdown) -> TokenBreakdown {
    let total_a = a.cache_write_5m.saturating_add(a.cache_write_1h);
    let total_b = b.cache_write_5m.saturating_add(b.cache_write_1h);
    let total = total_a.max(total_b);
    let w1h = a.cache_write_1h.max(b.cache_write_1h);
    TokenBreakdown {
        input: a.input.max(b.input),
        output: a.output.max(b.output),
        reasoning: a.reasoning.max(b.reasoning),
        cache_read: a.cache_read.max(b.cache_read),
        cache_write_5m: total.saturating_sub(w1h),
        cache_write_1h: w1h,
    }
}

/// What to do with an incoming record given the stored row (if any).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Outcome {
    /// No stored row: insert `incoming` as is.
    Insert,
    /// Overwrite the stored row with these values.
    Update(Box<StoredEvent>),
    /// Nothing changes.
    Unchanged,
}

fn non_empty(s: &Option<String>) -> bool {
    s.as_deref().is_some_and(|s| !s.is_empty())
}

/// Pick between the stored and incoming value of a metadata field.
fn pick(stored: &Option<String>, incoming: &Option<String>, incoming_earlier: bool) -> bool {
    non_empty(incoming) && (!non_empty(stored) || incoming_earlier)
}

/// Decide how `incoming` combines with `stored` (see the module docs).
pub(crate) fn decide(stored: Option<&StoredEvent>, incoming: &EventRecord) -> Outcome {
    let Some(old) = stored else {
        return Outcome::Insert;
    };
    let e = &incoming.event;
    let replaced = || StoredEvent {
        source: old.source,
        dedup_key: old.dedup_key.clone(),
        ts_ms: e.ts_ms,
        model: e.model.clone(),
        session_id: e.session_id.clone(),
        cwd: e.cwd.clone(),
        project: incoming.project.clone(),
        tokens: e.tokens,
        cost_usd: None,
        price_version: None,
        parser_version: incoming.parser_version,
        origin_machine: old.origin_machine.clone(),
        origin_file: old.origin_file.clone(),
    };
    match incoming.parser_version.cmp(&old.parser_version) {
        std::cmp::Ordering::Less => Outcome::Unchanged,
        std::cmp::Ordering::Greater => Outcome::Update(Box::new(replaced())),
        std::cmp::Ordering::Equal => {
            let earlier = e.ts_ms < old.ts_ms;
            let mut new = old.clone();
            new.ts_ms = old.ts_ms.min(e.ts_ms);
            new.tokens = merge_tokens(&old.tokens, &e.tokens);
            let model = Some(e.model.clone());
            if pick(&Some(old.model.clone()), &model, earlier) {
                new.model = e.model.clone();
            }
            if pick(&old.session_id, &e.session_id, earlier) {
                new.session_id = e.session_id.clone();
            }
            if pick(&old.cwd, &e.cwd, earlier) {
                new.cwd = e.cwd.clone();
                new.project = incoming.project.clone();
            } else if !non_empty(&old.project) && non_empty(&incoming.project) {
                new.project = incoming.project.clone();
            }
            if new == *old {
                Outcome::Unchanged
            } else {
                Outcome::Update(Box::new(new))
            }
        }
    }
}

/// Combine a row's provenance with the [`Origin`] of an incoming copy
/// (SPEC §4.1 "Cross-Mac dedupe"):
/// - `origin_machine`: the **smallest** machine id that claims the row. Every
///   machine applies the same rule to the same set of claims, so they all
///   converge on one owner, which is the only one that exports the row.
/// - `origin_file`: the first local log the row was seen in is kept; an
///   imported row (no file) picks up a file once the row is found locally.
pub(crate) fn merge_origin(row: &mut StoredEvent, origin: &Origin) {
    if let Some(m) = &origin.machine
        && row.origin_machine.as_ref().is_none_or(|old| m < old)
    {
        row.origin_machine = Some(m.clone());
    }
    if row.origin_file.is_none() {
        row.origin_file.clone_from(&origin.file);
    }
}
