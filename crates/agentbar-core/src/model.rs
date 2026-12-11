//! Core data model shared by parsers (producers) and the store/queries (consumers).

use serde::{Deserialize, Serialize};
use std::fmt;

/// A tracked provider. v1 has exactly one source per kind, so the kind's
/// [`SourceKind::id`] doubles as the source id in the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Claude,
    Codex,
    Antigravity,
}

impl SourceKind {
    pub const ALL: [SourceKind; 3] = [
        SourceKind::Claude,
        SourceKind::Codex,
        SourceKind::Antigravity,
    ];

    /// Stable id used in the database, CLI flags and FFI.
    pub fn id(self) -> &'static str {
        match self {
            SourceKind::Claude => "claude",
            SourceKind::Codex => "codex",
            SourceKind::Antigravity => "antigravity",
        }
    }

    pub fn from_id(id: &str) -> Option<SourceKind> {
        Self::ALL.into_iter().find(|k| k.id() == id)
    }

    /// Default human-readable name (user may rename in settings).
    pub fn display_name(self) -> &'static str {
        match self {
            SourceKind::Claude => "Claude Code",
            SourceKind::Codex => "Codex",
            SourceKind::Antigravity => "Antigravity",
        }
    }
}

impl fmt::Display for SourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// Token counts for one model call (or a sum of calls).
///
/// Conventions (normalized by every parser, following tokscale):
/// - `input` is **non-cached** input.
/// - `output` **excludes** reasoning; `reasoning` is billed at the output rate.
/// - `cache_read` / `cache_write_*` are prompt-cache tokens. A provider that only
///   reports a single cache-write number puts it in `cache_write_5m`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenBreakdown {
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
}

impl TokenBreakdown {
    /// Every token, including cache reads. Saturates at `u64::MAX` instead of
    /// overflowing (parsers reject absurd counts, but sums of many events must
    /// never panic or wrap to zero).
    pub fn total(&self) -> u64 {
        self.metric_tokens().saturating_add(self.cache_read)
    }

    /// The "tokens" metric used by the gauge and by charts in Tokens mode:
    /// everything except cache reads, which would otherwise dominate (10–50x).
    /// Saturating, like [`TokenBreakdown::total`].
    pub fn metric_tokens(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.reasoning)
            .saturating_add(self.cache_write_5m)
            .saturating_add(self.cache_write_1h)
    }

    /// Field-wise max. Used to merge duplicate records of the same call
    /// (e.g. Claude streaming writes partial counts before the final ones).
    pub fn merge_max(&self, other: &TokenBreakdown) -> TokenBreakdown {
        TokenBreakdown {
            input: self.input.max(other.input),
            output: self.output.max(other.output),
            reasoning: self.reasoning.max(other.reasoning),
            cache_read: self.cache_read.max(other.cache_read),
            cache_write_5m: self.cache_write_5m.max(other.cache_write_5m),
            cache_write_1h: self.cache_write_1h.max(other.cache_write_1h),
        }
    }

    pub fn is_zero(&self) -> bool {
        self.total() == 0
    }
}

/// Field-wise saturating addition.
impl std::ops::Add for TokenBreakdown {
    type Output = TokenBreakdown;
    fn add(self, o: TokenBreakdown) -> TokenBreakdown {
        TokenBreakdown {
            input: self.input.saturating_add(o.input),
            output: self.output.saturating_add(o.output),
            reasoning: self.reasoning.saturating_add(o.reasoning),
            cache_read: self.cache_read.saturating_add(o.cache_read),
            cache_write_5m: self.cache_write_5m.saturating_add(o.cache_write_5m),
            cache_write_1h: self.cache_write_1h.saturating_add(o.cache_write_1h),
        }
    }
}

impl std::ops::AddAssign for TokenBreakdown {
    fn add_assign(&mut self, o: TokenBreakdown) {
        *self = *self + o;
    }
}

/// One billable model call, as emitted by a [`crate::SourceParser`].
///
/// Identity is `(source, dedup_key)`. The same key may be emitted many times
/// (re-parses, resumed sessions copying history, archived copies), so emitting
/// duplicates is always safe. The store combines them by parser version: a
/// newer version replaces the row, an older one is ignored, and the same
/// version merges field-wise (max per field, with cache writes split-aware)
/// keeping the earliest timestamp. See [`crate::store::merge_tokens`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageEvent {
    pub source: SourceKind,
    /// Provider-specific stable id for this call. See SPEC.md §3 per source.
    pub dedup_key: String,
    /// Unix epoch milliseconds, UTC.
    pub ts_ms: i64,
    /// Provider model id as logged (e.g. `claude-opus-4-5-20251101`,
    /// `gpt-5-codex`, `gemini-4-neon`). Pricing aliases are resolved later.
    /// One exception: calls on the priority service tier carry
    /// [`crate::pricing::PRIORITY_SUFFIX`] (e.g. `gpt-5.5 (priority)`).
    pub model: String,
    pub session_id: Option<String>,
    /// Working directory of the session, if known. Project attribution
    /// (git root lookup) is done by the ingest engine, not the parser.
    pub cwd: Option<String>,
    pub tokens: TokenBreakdown,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tb(i: u64, o: u64, r: u64, cr: u64, w5: u64, w1: u64) -> TokenBreakdown {
        TokenBreakdown {
            input: i,
            output: o,
            reasoning: r,
            cache_read: cr,
            cache_write_5m: w5,
            cache_write_1h: w1,
        }
    }

    #[test]
    fn totals_and_metric() {
        let t = tb(1, 2, 3, 100, 4, 5);
        assert_eq!(t.total(), 115);
        assert_eq!(t.metric_tokens(), 15);
    }

    #[test]
    fn arithmetic_saturates_instead_of_overflowing() {
        let t = tb(u64::MAX, 1, 0, u64::MAX, u64::MAX, 0);
        assert_eq!(t.total(), u64::MAX);
        assert_eq!(t.metric_tokens(), u64::MAX);
        assert!(!t.is_zero());
        let mut sum = t;
        sum += t;
        assert_eq!(sum, tb(u64::MAX, 2, 0, u64::MAX, u64::MAX, 0));
    }

    #[test]
    fn merge_max_is_fieldwise() {
        let a = tb(10, 0, 5, 1, 0, 7);
        let b = tb(3, 9, 5, 2, 1, 0);
        assert_eq!(a.merge_max(&b), tb(10, 9, 5, 2, 1, 7));
        assert_eq!(a.merge_max(&b), b.merge_max(&a));
    }

    #[test]
    fn source_ids_roundtrip() {
        for k in SourceKind::ALL {
            assert_eq!(SourceKind::from_id(k.id()), Some(k));
        }
        assert_eq!(SourceKind::from_id("gemini"), None);
    }
}
