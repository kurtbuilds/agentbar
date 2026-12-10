# AgentBar

A native macOS menu bar app that tracks token usage and estimated API cost for
Claude Code, Codex and Antigravity, by reading their local logs. No API keys,
no OAuth.

- `crates/agentbar-core` — log discovery, parsing, SQLite archive, pricing, aggregation
- `crates/agentbar-cli` — `agentbar`, a tokei-style CLI over the same core
- `crates/agentbar-ffi` — UniFFI bindings for the Swift app
- `app/` — SwiftUI/AppKit menu bar app

See [SPEC.md](SPEC.md) for the design and [PLAN.md](PLAN.md) for the PR breakdown.

## Development

```sh
cargo test --workspace
cargo run -p agentbar-cli
```
