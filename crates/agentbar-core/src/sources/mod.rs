//! Source parsers: one [`SourceParser`] per provider (Stack B).
//!
//! Parsers are pure readers: they never write to, lock or otherwise modify the
//! files they read, and they never touch AgentBar's own database.
//!
//! # Model ids
//!
//! [`crate::UsageEvent::model`] is the provider's model id as logged, not a
//! normalized one: Claude emits `message.model` (e.g.
//! `claude-opus-4-5-20251101`) and Codex the `turn_context` / `token_count`
//! model (e.g. `gpt-5-codex`), both verbatim. Antigravity is the exception:
//! its machine ids (`model_placeholder_m26`, `gemini-pro-orchestrator-neon`,
//! ...) mean nothing outside Antigravity, so they are resolved through its
//! alias table to canonical ids (`claude-opus-4-6`, `gemini-4-neon`) before
//! being emitted. Mapping ids to prices (date suffixes, `-thinking` variants,
//! provider prefixes) is pricing's job, not the parsers'.
//!
//! # Token counts
//!
//! A record with any counter above 10^12 (`util::MAX_TOKEN_COUNT`) is counted in
//! [`crate::ParseOutput::skipped`] and not emitted.

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod protobuf;
mod util;

use crate::parser::SourceParser;

/// Every built-in parser, one per [`crate::SourceKind`].
pub fn all_parsers() -> Vec<Box<dyn SourceParser>> {
    vec![
        Box::new(claude::ClaudeParser),
        Box::new(codex::CodexParser),
        Box::new(antigravity::AntigravityParser),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn registry_has_unique_kinds() {
        let parsers = all_parsers();
        let kinds: HashSet<_> = parsers.iter().map(|p| p.kind()).collect();
        assert_eq!(kinds.len(), parsers.len());
    }
}
