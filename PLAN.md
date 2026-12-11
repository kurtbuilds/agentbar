# AgentBar: Work Breakdown and PR Stacks

How the work in SPEC.md is split into small PRs. Each PR should be reviewable in about 15 minutes, build green on its own (`cargo fmt --check && cargo clippy -D warnings && cargo test`, or `xcodebuild build` for app PRs), and touch one concern.

## Phases and parallelism

```
Phase 0  foundation (me, sequential)          main ← F1 ← F2
                                                         │
Phase 1  three independent stacks, in parallel ─────────┼───────────────┐
         Stack A: core engine (subagent A)    F2 ← A1 ← A2 ← A3 ← A4 ← A5
         Stack B: parsers (subagent B)        F2 ← B1 ← B2 ← B3 ← B4
         Stack C: Swift app UI, mock data (C) F1 ← C1 ← C2 ← C3 ← C4 ← C5 ← C6
                                                         │
Phase 2  integration (me, after A+B+C merge)  main ← I1 ← I2 ← … ← I8
                                                         │
Phase 3  archive (after A merges; S4 can start on mock data any time)
         Stack S: durable history              main ← S1 ← S2 ← S3 ← S4 (← S5 later)
```

The stacks are independent because **F2 freezes the contracts**: the shared Rust types, the `SourceParser` trait, and the query result structs. Stack B only produces `UsageEvent`s, Stack A only consumes them, and Stack C builds against a Swift `UsageProvider` protocol with mock data whose shapes mirror the F2 structs. None of them edit each other's files.

## Phase 0: Foundation (sequential; I do this)

| PR | Branch | Contents |
|---|---|---|
| F1 | `f1-scaffold` | `git init`; Cargo workspace with empty `agentbar-core`, `agentbar-cli`, `agentbar-ffi` crates; `rust-toolchain.toml`; `.gitignore`; SPEC.md and PLAN.md; GitHub Actions CI (fmt, clippy, test on macos-latest); README stub; MIT LICENSE plus `THIRD_PARTY.md` crediting tokscale (MIT). |
| F2 | `f2-contracts` | `agentbar-core` public types: `SourceKind`, `UsageEvent`, `TokenBreakdown`, the `SourceParser` trait (`discover_roots`, `parse_file(path, cursor) -> ParseOutput{events, new_cursor}`), `Filter`, and the query result structs (`DayPoint`, `WeekPoint`, `WeekdayPoint`, `HeatCell`, `ProjectRow`, `Summary`, `Gauge`, `GaugeMode`). Also a `logical_day()` helper with tests. Types and docs only; no logic. |

## Phase 1, Stack A: core engine (subagent A, Rust)

| PR | Contents |
|---|---|
| A1 `a1-store` | SQLite schema and migrations (`rusqlite`, bundled, WAL), `usage_event` upsert with per-field MAX merge, `source`, `setting` and `meta` tables. Tests with an in-memory DB. |
| A2 `a2-ingest` | Ingest engine: walks parser roots, keeps `file_cursor` (size, mtime, inode, offset, parser_version), decides between incremental and full reparse, advisory file lock, keeps events from vanished files, honors `source.enabled`, resolves `cwd` → project (nearest `.git` ancestor, cached). Tested with a fake parser. |
| A3 `a3-pricing` | Bundled models.dev subset (`include_str!`), alias table, cost formula including cache tiers and long-context tiers, `cost_usd = NULL` for unknown models, recompute on `price_version` bump. No network yet. |
| A4 `a4-queries` | Aggregations: summary, daily, weekly, weekday averages over active days, heatmap (5 levels), projects; rollover hour and timezone applied at query time; DST tests. |
| A5 `a5-gauge` | Baseline selection (weekday over 4 weeks → trailing 7 days → time of day), active-day averaging, lap fill, the tokens-mode metric. Calendar-simulation tests. |

## Phase 1, Stack B: source parsers (subagent B, Rust)

| PR | Contents |
|---|---|
| B1 `b1-claude` | Claude Code parser: root discovery (including Claude Desktop paths and `CLAUDE_CONFIG_DIR`), `message.id:requestId` dedup key, field mapping, 5m and 1h cache writes. Emits `cwd`; project resolution is A2's job. Scrubbed fixtures. |
| B2 `b2-codex` | Codex parser: `session_meta`/`turn_context` state carried in the cursor, `last_token_usage` deltas, `session:total` dedup key, ≥98% heuristic for out-of-order totals, reasoning and cached-input split, `.jsonl.zst` support. Fixtures include a session present in both `sessions/` and `archived_sessions/`. |
| B3 `b3-protobuf` | A minimal protobuf wire-format reader (varint, length-delimited, field lookup). Fuzz-ish tests. |
| B4 `b4-antigravity` | Antigravity parser ported from tokscale `antigravity_cli.rs`: read-only SQLite open, the three schema variants, model alias recovery, workspace URIs. Ports tokscale's tests with attribution. |

## Phase 1, Stack C: Swift app UI on mock data (subagent C, Swift)

| PR | Contents |
|---|---|
| C1 `c1-app-shell` | XcodeGen `project.yml`, LSUIElement app, `NSStatusItem`, activation-policy switching (Dock icon only while the window is open), right-click menu, `UsageProvider` protocol and `MockUsageProvider`. |
| C2 `c2-ring` | Activity-style ring renderer (Core Graphics → `NSImage`): track, gradient arc, second-lap overlay, end-cap shadow. A preview gallery for 0%, 37%, 100%, 160% and 240%. Tooltip text. |
| C3 `c3-window` | `NavigationSplitView`: sidebar (Overall plus sources with today badges), sidebar toggle, toolbar title and subtitle showing the current selection, global `$ \| Tokens` control, range menu, Refresh. |
| C4 `c4-cards-charts` | Summary cards, day-of-week chart (baseline rule mark, today highlighted), weekly chart (52 weeks or all history; stacked by provider on Overall). |
| C5 `c5-heatmap-projects` | Canvas heatmap with hover and a year picker; sortable projects table with share bars. |
| C6 `c6-settings-onboarding` | Settings window (rollover hour, sources toggle/rename/delete, launch at login, price refresh), first-launch source opt-in sheet, empty states, Claude retention tip (replaced by archive notices in S4). |

## Phase 2: Integration (sequential; I do this after A, B and C are merged)

| PR | Contents |
|---|---|
| I1 `i1-wire-parsers` | Register the B parsers in the A ingest engine; end-to-end fixture test (fixtures → DB → queries). |
| I2 `i2-cli-core` | `agentbar` CLI: `sources` (with `--enable`/`--disable`), `ingest --full`, and a tokei-style `summary` table. |
| I3 `i3-cli-reports` | `daily`, `weekly` and `gauge` commands, `--json`, golden tests. |
| I4 `i4-cli-heatmap` | Terminal heatmap. |
| I5 `i5-validate` | Cross-check against `npx tokscale` on this machine; fix discrepancies above 1%; record results in `docs/validation.md`. |
| I6 `i6-ffi` | UniFFI `AgentBarCore` object, `scripts/build-xcframework.sh`, generated Swift bindings, XcodeGen dependency. |
| I7 `i7-app-wiring` | `RustUsageProvider` replaces the mock; `actor CoreService`; FSEvents watcher with a 2s debounce, a 5-minute timer and the manual Refresh. |
| I8 `i8-polish` | models.dev daily refresh, launch at login enabled by default, final QA pass. |

Total: 2 + 15 + 8 = 25 PRs for v1, plus the review-fix PRs A6/B5/C7, plus Stack S (S1–S4, I9).

## Phase 3, Stack S: archive / durable history (SPEC §4.1, §9.6)

S1–S3 are Rust and need Stack A's store, so they start once A is merged. S4 is Swift on mock data (like Stack C) and can run in parallel; I9 wires it up.

| PR | Contents |
|---|---|
| S1 `s1-provenance` | `machine_id` setting; `usage_event.origin_machine`/`origin_file` columns and migration; ingest records `origin_file`; `rebuild_source` only deletes rows whose origin file is still on disk (fixes history loss). |
| S2 `s2-archive-push` | `ArchiveSink` trait and `FolderSink` (covers iCloud Drive and any folder); monthly per-machine snapshot export via `VACUUM INTO` + atomic rename; `archive_dirty_month` tracking; `machine.json`; CLI `archive status`/`push`. |
| S3 `s3-archive-pull` | Import other machines' snapshots incrementally (`archive_file`); restore into an empty DB; iCloud placeholder (`NotLocal`) handling; tests: two simulated Macs with a moved chat count once, re-import is a no-op, restore after DB loss matches the original. CLI `archive pull`. |
| S4 `s4-archive-ui` | Onboarding destination step (iCloud default), Settings → Archive, Restore offer, window notices replacing the Claude retention tip; iCloud availability check and placeholder download. Mock provider first. |
| I9 `i9-archive-wiring` | FFI for archive status/push/pull/destination; push after ingest (15 min debounce) and on quit; hourly pull; health warnings. |
| S5 (later) | Web-service sink with client-side encryption. |

## Mechanics
- **Stacking:** plain git plus `gh pr create --base <parent-branch>`. Each PR description links its parent and child and lists the whole stack.
- **Agents:** subagents A, B and C each work in their own git worktree and push only their own branch prefix (`a*`, `b*`, `c*`).
- **Merging:** the user merges; agents never do. Merge bottom-up, squash. **Order matters**, because GitHub closes a PR whose base branch is deleted:
  1. `gh pr edit <child> --base main` (retarget the child first)
  2. merge the parent (squash) and delete its branch
  3. `git rebase --onto origin/main <old-parent-tip> <child>`, then `git push --force-with-lease`
- **CI:** every PR must pass CI before review is requested. App PRs build with `xcodebuild` on the macos runner.
- **Fixtures:** every fixture is scrubbed: no prompts or outputs, synthetic paths, and only the numeric usage fields kept from real samples.
