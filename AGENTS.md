# Agent instructions

## Don't run the app to develop a feature

AgentBar is a GUI menu bar app. Launching it is slow, and several agents working in parallel
end up with many copies running at once (extra menu bar icons, competing for the same data
folder and iCloud zone). So, by default, **do not launch AgentBar** (no `open …/AgentBar.app`,
no running the built binary, no `-AgentBarMock` runs, no driving the menu bar with
screenshots or computer use) unless the user asks you to.

Verify a change without running it instead:

- **Compile.** A build alone catches most Swift mistakes and launches nothing:
  `xcodebuild -project app/AgentBar.xcodeproj -scheme AgentBar -derivedDataPath app/build/dd build`
- **Put the logic where it can be tested.** Keep formatting, math and state decisions in plain
  types (e.g. `GaugeText`, `QuotaText`, `StatusMenuText`, model methods) and keep AppKit/SwiftUI
  glue thin, then cover the logic with unit tests in `app/AgentBarTests` or Rust tests
  (`cargo test --workspace`). Prefer a focused `-only-testing:AgentBarTests/<Class>` run
  over the whole suite.
- **Rust core first.** Data and query changes belong in `crates/` and are verified with
  `cargo test`, with no app involved.
- **Reason from the code.** For AppKit behavior (menus, status item clicks, windows), read the
  existing code and the API's documented behavior rather than clicking through it.

When you are done, tell the user what you verified (build, which tests) and what only a manual
run would confirm (e.g. "right-click the menu bar icon to see the new menu"), so they can check
it themselves once.
