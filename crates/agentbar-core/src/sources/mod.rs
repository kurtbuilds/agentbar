//! Source parsers: one [`SourceParser`] per provider (Stack B).
//!
//! Parsers are pure readers: they never write to, lock or otherwise modify the
//! files they read, and they never touch AgentBar's own database.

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
