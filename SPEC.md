# AgentBar — Spec v0.1

A native macOS menu bar app that tracks AI coding-agent token usage and estimated API cost for **Claude Code**, **Codex** and **Antigravity**. It is backed by a Rust core library and a tokei-style CLI.

Status: draft for review · 2026-12-09

---

## 1. Decisions (from interview)

| Topic | Decision |
|---|---|
| Data source | **Local logs only.** No OAuth, no Keychain, no network calls to providers. This avoids CodexBar's "Claude OAuth token expired" class of bugs entirely. |
| History | Our SQLite DB is the **permanent archive**. Claude Code deletes transcripts after `cleanupPeriodDays` (default 30), so we ingest early and never delete. Codex `.jsonl.zst` archives are read so history goes back to the first Codex session (May 2026 on this machine). |
| Core | Our own lean Rust crates. Parsing, dedupe and pricing rules are **ported from tokscale** (MIT, with attribution) rather than depending on `tokscale-core`. |
| FFI | **UniFFI** (a C ABI underneath, with generated Swift bindings), shipped as an XCFramework. |
| Accounts | One per tool, auto-detected. Sidebar = Overall + one row per provider. No custom paths. |
| Opt-in/out | The user controls which sources are tracked (see §9.5). A disabled source is **not scanned at all**, is excluded from Overall and the gauge, and its stored data can optionally be deleted. |
| Primary metric | **Estimated API cost ($).** A global toolbar toggle switches the whole app to tokens. |
| Gauge | One overall ring. It laps past 100% like Apple Watch Activity. |
| Baseline | Average over **active** days (zero days excluded). |
| Day boundary | Configurable rollover hour, **default 4:00am** local time. |
| Pricing | Bundled table, refreshed from models.dev about once a day. Unknown models are shown as "unpriced". |
| Window | Normal resizable window. Dock icon while the window is open, menu-bar-only when it's closed. |
| Platform | macOS 26+, Apple Silicon, personal/local build (no sandbox, no notarization). |
| Gemini.app | Out of scope. It stores no local token data and its container is sandboxed. |

---

## 2. Architecture

```
agentbar/
├── Cargo.toml                    # workspace
├── crates/
│   ├── agentbar-core/            # sources, parsers, store, pricing, aggregation, gauge
│   ├── agentbar-ffi/             # UniFFI facade (staticlib) over core
│   └── agentbar-cli/             # `agentbar` binary (clap)
├── app/
│   ├── project.yml               # XcodeGen spec (no hand-edited .xcodeproj)
│   └── AgentBar/                 # SwiftUI + AppKit sources
├── scripts/
│   └── build-xcframework.sh      # cargo build → uniffi-bindgen swift → AgentBarCore.xcframework
└── fixtures/                     # scrubbed sample logs per source + golden outputs
```

- The **core** is synchronous Rust (no tokio) with `rusqlite` (bundled), `serde_json`, `zstd`, `walkdir`, `chrono`/`chrono-tz`, and a small hand-written protobuf varint reader. It uses `ureq` only for the price refresh.
- The **app and CLI share one DB** at `~/Library/Application Support/AgentBar/agentbar.sqlite`, in WAL mode with `busy_timeout`. Only one ingest runs at a time, enforced with an advisory file lock.
- The **app runs ingest in-process** on a background queue, triggered by an FSEvents watcher on the source roots (debounced 2s), plus a 5-minute fallback timer and a manual Refresh.
- **Privacy:** we store numbers, model ids, timestamps and the working directory. We never store prompts, responses or tool output.

---

## 3. Sources and parser rules

Every parser emits `UsageEvent { source, dedup_key, ts_utc, model, session_id, cwd, input, output, reasoning, cache_read, cache_write_5m, cache_write_1h }`.

The token fields follow tokscale's conventions:
- `input` is non-cached input.
- `output` excludes reasoning.
- `reasoning` is billed at the output rate.

### 3.1 Claude Code
- **Roots:** `$CLAUDE_CONFIG_DIR/projects`, `~/.claude/projects`, `~/.config/claude/projects`, plus Claude Desktop's `~/Library/Application Support/Claude/{local-agent-mode-sessions,claude-code-sessions}/**/.claude/projects`.
- **Files:** `**/*.jsonl`, including subagent and sidechain files.
- **Records:** `type == "assistant"` with `message.usage`.
- **Dedupe:** the key is **`message.id + ":" + requestId`**, and it is **global across files**, because resumed sessions copy history into new files.
  - On a duplicate, **merge by taking the max of each token field**. Streaming writes partial counts first (tokscale `merge_claude_duplicate`).
- **Token mapping:**
  - `input_tokens` → `input`
  - `cache_read_input_tokens` → `cache_read`
  - `cache_creation.ephemeral_5m_input_tokens` and `ephemeral_1h_input_tokens` → `cache_write_5m` and `cache_write_1h`. If only the `cache_creation_input_tokens` total is present, treat it as 5m.
  - `output_tokens` → `output`
  - `output_tokens_details.thinking_tokens` is informational and already inside `output_tokens`, so don't double-count it.
- **Other fields:** `cwd` is on every line. Model comes from `message.model`; skip `<synthetic>`.

### 3.2 Codex
- **Roots:** `$CODEX_HOME` or `~/.codex`, reading `sessions/**/*.jsonl` and `archived_sessions/*.jsonl{,.zst}`.
- **Session identity:** the `session_meta` line gives the session id and `cwd`. `turn_context` lines carry the current model.
- **Records:** `event_msg` with `payload.type == "token_count"`, using `info.last_token_usage` as the per-call increment.
  - `info.total_token_usage` is used **only** for dedupe and ordering, with the key `session_id + ":" + total_tokens`. A session present in both `sessions/` and `archived_sessions/` therefore counts once.
  - A cumulative total that drops slightly (≥98% of the previous value) is treated as an out-of-order snapshot, not a reset (tokscale heuristic).
- **Token mapping:**
  - `input = input_tokens - cached_input_tokens`
  - `cache_read = cached_input_tokens`
  - `cache_write_5m = cache_write_input_tokens`
  - `reasoning = reasoning_output_tokens`
  - `output = output_tokens - reasoning_output_tokens` (reasoning is a subset of output)

### 3.3 Antigravity (CLI, plus the IDE extension DB if present)
- **Roots:** `~/.gemini/antigravity-cli/conversations/*.db` and `~/.gemini/antigravity/conversations/*.db`.
- **Opening:** open with SQLite **read-only and immutable-safe**, so the agent's live WAL is never blocked or modified.
- **Usage rows:** each row of `gen_metadata.data` is a `GeneratorMetadata` protobuf:
  - `#1` → chatModel, `#1.#4` → usage
  - usage fields:
    - `#2` → input
    - `#3` → total output (`= #9 + #10`)
    - `#4` → cache write
    - `#5` → cache read
    - `#9` → thinking
    - `#10` → response output
    - `#11` → response id (the dedup key)
  - model: `#1.#19` (machine id), falling back to the `#1.#21` display label resolved within the same file
  - timestamp: `#1.#9`, which has two layouts depending on the agy version
- **Other fields:** session created-at and workspace URI come from `trajectory_metadata_blob`.
- **Port note:** port tokscale `sessions/antigravity_cli.rs` closely. It handles three schema variants and model aliases such as `gemini-4-neon` orchestrator/worker ids. Keep its unit tests as fixtures.

### 3.4 Project attribution
`project` = the nearest ancestor of `cwd` containing `.git`, resolved at ingest and cached per cwd. If there isn't one, use `cwd`. Display it as the folder name, with the full path in a tooltip. Antigravity `file://` URIs are normalized to paths.

---

## 4. Storage (SQLite)

```sql
CREATE TABLE source (            -- one row per provider (v1: claude, codex, antigravity)
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, display_name TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1, detected_at INTEGER);

CREATE TABLE usage_event (
  source_id TEXT NOT NULL, dedup_key TEXT NOT NULL,
  ts_utc INTEGER NOT NULL,                     -- unix ms
  model TEXT NOT NULL, session_id TEXT, project TEXT,
  input INTEGER NOT NULL, output INTEGER NOT NULL, reasoning INTEGER NOT NULL,
  cache_read INTEGER NOT NULL, cache_write_5m INTEGER NOT NULL, cache_write_1h INTEGER NOT NULL,
  cost_usd REAL,                               -- NULL = unpriced
  price_version INTEGER,
  PRIMARY KEY (source_id, dedup_key));
CREATE INDEX usage_event_ts ON usage_event(ts_utc);

CREATE TABLE file_cursor (       -- incremental ingest
  path TEXT PRIMARY KEY, source_id TEXT NOT NULL,
  size INTEGER, mtime_ns INTEGER, inode INTEGER,
  byte_offset INTEGER,           -- JSONL: resume point after last complete line
  parser_version INTEGER NOT NULL,
  state BLOB);                   -- per-parser carry state (e.g. Codex session id/model/last total)

CREATE TABLE price (model TEXT PRIMARY KEY, input REAL, output REAL, cache_read REAL,
  cache_write_5m REAL, cache_write_1h REAL, tiers TEXT, source TEXT, version INTEGER);
CREATE TABLE setting (key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);   -- schema_version, last_ingest, ...
```

- **Upsert:** `INSERT … ON CONFLICT DO UPDATE` takes the per-field `MAX`, which handles Claude streaming duplicates.
- **Incremental ingest:**
  - **JSONL:** an unchanged size and mtime means skip. If the file grew and the inode is the same, read from `byte_offset`. If it shrank, the inode changed, or `parser_version` was bumped, reparse the whole file; dedupe makes that safe.
  - **`.zst` archives:** immutable, so they're parsed once.
  - **Antigravity `.db`:** reparsed whenever the mtime of the db or its `-wal` changes. Each file is small.
- **Archive semantics:** when a source file disappears, its events stay.
- **Price updates:** when prices change, recompute `cost_usd` where `price_version` is older. This is cheap at the expected scale (~10⁵ events per year).
- **Time bucketing:** done at query time using the current timezone and rollover hour. Timestamps are stored in UTC.

---

## 5. Pricing

- **Bundled snapshot:** a trimmed subset of models.dev (Anthropic, OpenAI and Google models), compiled in with `include_str!`.
- **Refresh:** fetch `https://models.dev/api.json` at most once every 24 hours and cache it at `~/Library/Caches/AgentBar/models-dev.json`. If the fetch fails, silently keep the last cache or the bundled snapshot.
- **Model aliases:** a table maps provider and agent model ids to pricing keys, for example dated Claude ids, `gpt-5-codex`, and Antigravity's `gemini-4-neon` internal ids. It is ported from tokscale's alias rules.
- **Cost formula** (from tokscale `compute_cost`):
  ```
  cost = input·p_in + (output+reasoning)·p_out + cache_read·p_cr
       + cache_write_5m·p_cw5m + cache_write_1h·p_cw1h
  ```
  - Per-request long-context tiers apply where models.dev defines them (e.g. >200k).
  - Missing cache-write prices default to the Anthropic convention: 5m = 1.25×input, 1h = 2×input, read = 0.1×input.
- **Unknown models:** `cost_usd = NULL`. The UI shows "includes N unpriced tokens".

---

## 6. Aggregation and gauge

`logical_day(ts) = local_date(ts − rollover_hours)`, with `rollover_hours` defaulting to 4.

**Gauge:** `fill = today_cost / baseline`. The ring laps when the value is over 1.

Baseline selection uses the first mode that qualifies. The current day is always excluded, and zero-usage days are always excluded.

1. **Weekday mode.** Requires history spanning ≥ 28 days and ≥ 2 active days of today's weekday in the trailing 28 days. Baseline = the mean cost of those days.
2. **Trailing-7 mode.** Requires ≥ 1 active day in the trailing 7 days. Baseline = the mean of those active days.
3. **Time-of-day mode** (no usable history, e.g. the first day). `fill = elapsed fraction of the logical day`, so the ring is full at the rollover time.

The CLI's `gauge` command and the app tooltip report the chosen mode. When the toolbar toggle is set to tokens, the gauge uses `input + output + reasoning + cache_write` (excluding cache reads) so the ring isn't dominated by cache reads. In tokens mode, cards show cache reads separately.

**Queries exposed by core:**
- `summary(range)`
- `daily(range, source?)`
- `weekday_avg(range, source?)`, averaging active days
- `weekly(range, source?)`
- `heatmap(year|trailing365, source?)`, with 5 intensity levels using tokscale's quartile thresholds of the max day
- `projects(range, source?)`
- `gauge(now)`

Every query returns both `cost_usd` and the token breakdown, so the unit toggle is purely a UI concern.

---

## 7. FFI (UniFFI)

`agentbar-ffi` exposes one object:

```rust
#[derive(uniffi::Object)] pub struct AgentBarCore { /* db path, settings */ }
#[uniffi::export] impl AgentBarCore {
  #[uniffi::constructor] fn open(db_path: String) -> Result<Arc<Self>, CoreError>;
  fn ingest(&self) -> Result<IngestReport, CoreError>;          // idempotent, incremental
  fn refresh_prices(&self) -> Result<bool, CoreError>;
  fn sources(&self) -> Vec<SourceInfo>;
  fn set_source_enabled(&self, id: String, enabled: bool);
  fn rename_source(&self, id: String, name: String);
  fn gauge(&self) -> Gauge;                                     // fill, mode, today, baseline
  fn summary(&self, filter: Filter) -> Summary;
  fn daily(&self, filter: Filter) -> Vec<DayPoint>;
  fn weekday_avg(&self, filter: Filter) -> Vec<WeekdayPoint>;
  fn weekly(&self, filter: Filter) -> Vec<WeekPoint>;          // per-source breakdown included
  fn heatmap(&self, filter: Filter) -> Vec<HeatCell>;
  fn projects(&self, filter: Filter) -> Vec<ProjectRow>;
  fn get_settings(&self) -> Settings; fn set_settings(&self, s: Settings);
}
```

- **Thread safety:** the object is `Send + Sync` behind an internal mutex on the connection.
- **Calling from Swift:** calls are made off the main actor through a small `actor CoreService` wrapper.
- **Packaging:** `scripts/build-xcframework.sh` builds `aarch64-apple-darwin` in release mode and writes `AgentBarCore.xcframework` plus the generated `AgentBarCore.swift` into `app/`.

---

## 8. CLI (`agentbar`)

The CLI uses the same core and the same DB by default (`--db PATH`). It runs ingest first unless given `--no-ingest`.

| Command | Output |
|---|---|
| `agentbar` / `agentbar summary [--since --until --source]` | tokei-style table: source → model rows with input/output/reasoning/cache-read/cache-write/total tokens and $, plus totals |
| `agentbar daily` / `agentbar weekly` | one row per day or week. `--json` for machine output |
| `agentbar gauge [--at TIMESTAMP]` | today's value, baseline mode, baseline value, contributing days, fill % |
| `agentbar heatmap [--year YYYY]` | GitHub-style contribution grid with Unicode blocks and ANSI colors |
| `agentbar sources` | detected roots, file counts, oldest and newest event per source |
| `agentbar ingest --full` | rebuild from scratch, keeping archived events from vanished files |

Crates: `clap`, `comfy-table`, `owo-colors`.

---

## 9. macOS app

### 9.1 Menu bar
- **Icon:** an `NSStatusItem` with a custom-drawn ring about 16pt across.
  - Track at 20% opacity, Activity-style gradient arc.
  - The second lap is drawn darker over the first, with an end-cap shadow, like Apple Watch.
- **Redraw triggers:** after each ingest, and once a minute (time-of-day mode and day rollover).
- **Left click:** open or focus the main window.
- **Right click:** menu with Open, Refresh now, Settings…, Quit.
- **Tooltip:** "Today $12.40 · 83% of avg Tuesday (4-wk)".

### 9.2 Window lifecycle
- The app is `LSUIElement`. Opening the window switches to `.regular` activation policy (Dock icon and Cmd-Tab). Closing the last window switches back to `.accessory`.
- **Launch at login:** via `SMAppService.mainApp`, on by default.

### 9.3 Layout
`NavigationSplitView`.

- **Sidebar:**
  - `Overall`, followed by enabled sources (Claude, Codex, Antigravity), each with a provider glyph and a small today-$ badge.
  - Toggled with the standard sidebar toolbar button.
- **Toolbar:**
  - Leading: sidebar toggle, then the selected item's name as title and its subtitle (e.g. "Codex · since May 2026").
  - Trailing: `$ | Tokens` segmented control (global, persisted), a range menu where it applies, and Refresh.
- **Detail pane** (scrolling, top to bottom):
  1. **Summary cards:**
     - Today (with a mini ring and "% of baseline")
     - This week
     - This month
     - All time
     - Each shows the primary unit large and the other unit small.
  2. **Day of week:** a Swift Charts bar chart of the average per active day for Mon–Sun.
     - Range picker: 4 weeks / 3 months / 1 year / all.
     - Today's weekday is highlighted, with the baseline as a rule mark.
  3. **Weekly:** bars per ISO week, with a past 52 weeks / all history toggle. On Overall, the bars are stacked by provider.
  4. **Heatmap:** GitHub-style grid of 53×7 cells for the trailing 365 days, with a year picker.
     - Hovering shows the date with $ and tokens.
     - It's a custom SwiftUI `Canvas`.
  5. **Projects:** a sortable table of projects with $, tokens, sessions, last active, and an inline share bar. It uses the range picker.
- **Empty state:** "No usage found yet." It lists detected roots and their status.
- **Retention tip:** if Claude history is shorter than 30 days, show a dismissible note suggesting `"cleanupPeriodDays": 3650` in `~/.claude/settings.json`. Suggest only; never edit it.

### 9.4 Settings
- Day rollover hour (0–23, default 4)
- Sources: enable, disable or rename each (see §9.5)
- Launch at login
- Price refresh on/off, last refreshed
- Show unpriced-token warnings

### 9.5 Source opt-in/out
- **First launch:** a short sheet lists each detected source (Claude Code, Codex, Antigravity).
  - Each row shows the path found, its file count and date range, and a toggle.
  - All toggles start on. Nothing is ingested until the user clicks **Continue**.
  - Sources that weren't found are listed greyed out as "Not detected".
- **Later:** the same list lives in Settings → Sources.
  - **Turning a source off** stops it being scanned and watched, removes it from the sidebar, Overall and the gauge, and keeps its archived data (so turning it back on doesn't lose history).
  - A **"Delete stored data"** button next to a disabled source removes its rows from the DB. It asks for confirmation, because data whose logs have since been deleted can't be recovered.
- **Newly installed tools:** if a source appears later (e.g. the user installs Codex), the app notes "New source detected" in the sidebar footer, and the source is not tracked until the user turns it on.
- **CLI:** honors the same `source.enabled` flags. `agentbar sources --enable/--disable ID` changes them.

---

## 10. Testing and validation

- **Fixtures:** scrubbed real samples per source covering:
  - streaming duplicates
  - resumed-session copies
  - archived `.zst` files
  - a Codex file present in both dirs
  - all three Antigravity schema variants (ported from tokscale tests)
- **Golden tests:** CLI JSON outputs compared against checked-in expected results.
- **Gauge tests:** property and unit tests over a simulated calendar: mode selection, zero-day exclusion, rollover hour, DST transitions.
- **Cross-check:** daily totals on this machine compared with `npx tokscale` for the overlapping range. Target ≤1% difference per source; investigate anything above that.

---

## 11. Milestones

1. **M1 Core + CLI:** Claude and Codex parsers (including `.zst`), store, incremental ingest, bundled pricing, `summary`/`daily`/`weekly`/`gauge`/`sources`.
2. **M2 Antigravity:** protobuf reader and parser port, plus the heatmap CLI.
3. **M3 FFI + app shell:** XCFramework, status item ring, window lifecycle, sidebar and toolbar, FSEvents ingest.
4. **M4 Charts:** cards, weekday, weekly, heatmap, projects.
5. **M5 Polish:** settings, launch at login, models.dev refresh, empty states, retention tip.

## 12. Open items (non-blocking)
- App name: "AgentBar" is a placeholder taken from the folder name.
- Ring color: a single Activity-style gradient is proposed. A per-provider tint option could come later.
- Intel (x86_64) build: skipped for now.
- Live quota (5h/weekly %) is a possible v2. It would read Keychain or auth files read-only and never refresh tokens.
