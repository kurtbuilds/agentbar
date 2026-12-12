<img src="app/AgentBar/Assets.xcassets/AppIcon.appiconset/icon-128@2x.png" width="96" alt="AgentBar logo">

# AgentBar

A native macOS menu bar app that tracks token usage and estimated API cost for
Claude Code, Codex and Antigravity, by reading their local logs. No API keys,
no OAuth.

- `crates/agentbar-core` — log discovery, parsing, SQLite archive, pricing, aggregation
- `crates/agentbar-cli` — `agentbar`, a tokei-style CLI over the same core
- `crates/agentbar-ffi` — UniFFI bindings for the Swift app
- `app/` — SwiftUI/AppKit menu bar app

See [SPEC.md](SPEC.md) for the design and [PLAN.md](PLAN.md) for the PR breakdown.

## Install

Requires macOS 26 on Apple silicon.

```sh
brew tap kurtbuilds/agentbar https://github.com/kurtbuilds/agentbar
brew install --cask agentbar
```

This installs `AgentBar.app` and the `agentbar` CLI. Or download the zip from the
[latest release](https://github.com/kurtbuilds/agentbar/releases/latest). AgentBar updates
itself in the background.

Maintainers: see [docs/RELEASING.md](docs/RELEASING.md).

## Development

```sh
cargo test --workspace
cargo run -p agentbar-cli
```
