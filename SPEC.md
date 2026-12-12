# AgentBar — Spec v0.1

A native macOS menu bar app that tracks AI coding-agent token usage and estimated API cost for **Claude Code**, **Codex** and **Antigravity**. It is backed by a Rust core library and a tokei-style CLI.

Status: draft for review · 2026-12-09

---

## 1. Decisions (from interview)

| Topic | Decision |
|---|---|
| Data source | **Local logs only** for usage. No OAuth, no network calls to providers. The one exception is the opt-in subscription-quota ring (§9.7), which borrows Claude Code's Keychain token read-only and never refreshes it, so it can't cause CodexBar's "Claude OAuth token expired" class of bugs. |
| History | Events are kept **forever**, even after the tool deletes its logs (Claude Code deletes transcripts after `cleanupPeriodDays`, default 30). We never ask the user to change that setting. Codex `.jsonl.zst` archives are read so history goes back to the first Codex session (May 2026 on this machine). |
| Archive | History must survive losing the Mac. The local DB is a **working copy**; the durable copy is the **archive** (§4.1), written to a user-chosen destination. Default and preferred: **iCloud Drive**. Also: any folder; later: a web service. Each Mac writes only its own files, and a chat moved between Macs counts once. |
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
- **Archive semantics:** when a source file disappears, its events stay. Nothing except the explicit "Delete stored data" (§9.5) removes rows; `rebuild_source` only replaces rows whose origin file is still on disk (§4.1).
- **Price updates:** when prices change, recompute `cost_usd` where `price_version` is older. This is cheap at the expected scale (~10⁵ events per year).
- **Time bucketing:** done at query time using the current timezone and rollover hour. Timestamps are stored in UTC.

### 4.1 Archive (durable history)

The local DB is a cache that can be rebuilt; the archive is what makes history survive a lost, wiped or replaced Mac. It is also how several Macs see one combined history.

**Destinations.** One `ArchiveSink` is active at a time:

| Destination | Location | Notes |
|---|---|---|
| **iCloud Drive** (default) | `~/Library/Mobile Documents/com~apple~CloudDocs/AgentBar/` | A plain folder in the user's iCloud Drive. Works for a non-sandboxed personal build without an iCloud entitlement or provisioning profile. Unavailable if iCloud Drive is off. |
| **Folder** | any folder the user picks | External disk, NAS, Dropbox, Syncthing… Same layout as iCloud. |
| **Web service** (later) | HTTPS object store | Same files as objects; client-side encrypted before upload. Not in v1, but the sink interface is shaped for it. |
| **This Mac only** | none | Allowed, with a persistent warning that history is lost with the Mac. |

The sink is a small blob interface so all four look the same to the core:

```rust
trait ArchiveSink: Send + Sync {
    fn describe(&self) -> String;                                 // path or URL, for status
    fn available(&self) -> bool;                                  // iCloud on, volume mounted…
    fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>>;     // key, size, modified, etag, local
    fn get(&self, key: &str, dest: &Path) -> Result<GetOutcome>;  // Downloaded | NotLocal (iCloud placeholder); missing = NotFound
    fn put_atomic(&self, key: &str, src: &Path) -> Result<()>;    // readers never see a partial file
    fn delete(&self, key: &str) -> Result<()>;                    // missing is fine; only ever in the machine's own folder
}
```

`FolderSink` covers iCloud Drive and any folder. Its root is the `AgentBar` folder itself, which it creates on first write. The root's **parent** must exist, otherwise the destination is unavailable (iCloud Drive off, disk not mounted). `list` reports an evicted `.<name>.icloud` placeholder under its real key with `local: false`.

**Layout.** Snapshot files, never a live database (SQLite in a synced folder corrupts):

```
AgentBar/
  archive.json                        {"format": 1}
  machines/<machine_id>/
    machine.json                      name, hardware model, first/last push, app version
    events-2026-11.sqlite             closed month: written once, then never changes
    events-2026-12.sqlite             current month: replaced on each push
```

- Each snapshot is a small SQLite file (rollback journal, not WAL) holding that machine's `usage_event` rows for the month (tokens, model, timestamp, session, cwd, project, dedup key, parser version), plus a `snapshot_meta` table (`format`, `machine_id`, `month`, `exported_ms`, `rows`). No costs (recomputed from prices), no cursors, no provenance (every row in a machine's folder is owned by that machine).
- Exported by `ATTACH`ing a new file in a local scratch directory and `INSERT … SELECT`ing the month's rows into it. `put_atomic` then copies the file to a temp name (`.tmp-…`) in the destination folder, fsyncs it and renames it into place. Imports copy the file to a temp path before opening it.
- **Monthly** keeps files small (≈1–5 MB) and means closed months stop generating sync traffic.
- **Per-machine folders** mean each file has exactly one writer, so iCloud never has a conflict to resolve.

**Machine identity.** A random `machine_id` (UUID v4) is created when the database is created (schema migration v3) and stored in `setting`. A restored or replacement Mac gets a new id; the old machine's folder stays and is imported read-only.

**Push.** After an ingest that changed rows (debounced to at most every 15 minutes), on quit, and on "Back up now". Only months with changes are rewritten (`archive_dirty_month` table). A machine exports only the rows it owns (`origin_machine = self`), never rows owned by another machine.
- Months are UTC (`strftime('%Y-%m', ts_utc / 1000, 'unixepoch')`). SQLite triggers on `usage_event` mark a month dirty whenever a row this machine owns (before or after the change) is inserted, deleted, or has an archived column changed. Repricing and `origin_file` changes don't dirty anything. Migration v4 marks every month that has owned rows, so the first push exports all history.
- A push holds the ingest lock from the first export to the last upload, so no row changes between a month's export and clearing its mark. A month stays dirty if its upload fails.
- A machine's folder holds a snapshot exactly for the months it owns rows in. A dirty month with no owned rows gets no file, and its old snapshot, if any, is deleted (every row was handed to another machine, which already has it in its own snapshot). Snapshots of months without owned rows that an earlier version left empty are deleted on the next push. A machine only ever deletes files in its own folder.
- Each push also writes `archive.json` if it is missing (and refuses a newer `format`) and rewrites `machine.json`, but only once the machine has a snapshot: a Mac without history of its own (nothing ingested yet, restore-only, or every row owned by a machine with a smaller id) writes nothing and has no folder. A machine whose last snapshot goes deletes its `machine.json` too. The push still counts as a successful backup.
- Readers (status, probe, the restore offer, Settings' list of Macs, `agentbar archive status`) only count machine folders with at least one snapshot, so a folder that only has a `machine.json` (written by earlier versions) is ignored. The probe, which reads every snapshot's row count anyway, also leaves out another machine whose snapshots are all local and all empty.

**Pull.** At launch, hourly, and when the destination changes on disk: for every other machine's folder, import snapshot files whose size or modified time differ from `archive_file`. Rows go through the normal store merge (§4 upsert rules) with the snapshot's machine as the claimed owner, so re-importing is harmless.
- This machine's own current folder is skipped, because its rows originate here.
- Each file is copied to a local temp path and fully validated before anything is written: `PRAGMA quick_check`, `snapshot_meta` format, machine id and month matching the key, and a row count equal to `snapshot_meta.rows`. A snapshot is imported whole, in one transaction together with its `archive_file` row, or not at all. Rows with an unknown source or an implausible timestamp are skipped and counted.
- A bad file (not SQLite, truncated, misfiled, newer format) is reported and recorded in `archive_file.error`. It is not retried until its size or modified time changes, and it does not fail the pull. A failed download is reported and retried next time. Only an unavailable destination or an unreadable listing fails the pull.
- Downloads and validation run without the ingest lock. The lock is held per snapshot, only while its rows are written.

**Cross-Mac dedupe.** Dedup keys are global, not per machine: Claude `message.id:requestId`, Codex `session_id:total_tokens`, Antigravity response id. A chat that was moved or synced to another Mac produces the same keys there, so it is stored once. `origin_machine` is the row's owner, used for a per-Mac breakdown and for deciding who exports it. A row ingested from a local log is claimed by this machine at ingest; an imported row carries the snapshot's machine. When several machines claim the same row, the **smallest `machine_id` wins**. Every Mac applies that rule to the same claims, so they converge on one owner without coordination. (An earlier draft said "the machine that archived it first"; that order cannot be observed reliably across Macs, so only the tie-break rule is kept.) A Mac hands a row off only after importing the new owner's snapshot that contains it, so the row is always in at least one snapshot.
- **Reclaim.** A machine's snapshot of a month lists every row it owns in that month, so a row it no longer holds has been dropped: deleted there ("Delete stored data") or handed to a smaller id. When a pull imports a snapshot, every row stored locally as owned by that machine in that month that the snapshot does not hold is taken back (`origin_machine` = this machine, which marks the month dirty); when a snapshot imported earlier is gone from the listing, every such row of its month is taken back and its `archive_file` row is forgotten (so it is imported again if it reappears). The next push exports the reclaimed rows. If several Macs reclaim the same row, the smallest-id rule settles it on the next pull and the others drop it again, and a row that had moved to a smaller id comes back to that id when its snapshot is imported. A reclaim can only add a copy to the archive, never remove one; a transiently missing file costs a few extra copies that dedupe absorbs. `PullReport` counts `events_reclaimed` and `files_gone`.

**Restore.** If the local DB is empty and the destination holds an archive, onboarding offers "Restore history (N Macs, since May 2026)" and imports everything before the first scan of local logs. The same applies after the local DB is deleted on an existing Mac. A restore is simply a pull into an empty database. The new database has a new `machine_id`, so the Mac's own old folder is imported like any other machine's. `ArchiveStatus` reports `local_events` and the machines found, which is enough to make the offer.

**iCloud specifics.** With "Optimize Mac Storage", files can be evicted to `.icloud` placeholders. `list` reports them as not local and `get` reports `NotLocal`. The pull lists their keys in `PullReport.not_local` without recording them, the app asks the system to download them (`FileManager.startDownloadingUbiquitousItem`), and the next pull retries. Pushes don't depend on download state. When the user switches away from a destination, the app first asks iCloud to download the other Macs' placeholder files there and waits up to 45 s (showing how many are left). Files still not local are not dropped: their keys are remembered in `setting` (`archive.pending_copy`, per old destination) and each later pull first copies those that have downloaded to the current destination (switching back to the old destination clears them). Settings → Archive shows how many are still waiting. Nothing is ever removed from the old destination.

**Rebuild without loss.** Locally ingested events record `origin_file` (16 hex digits of FNV-1a over the canonical log path). The first log a row was seen in is kept; an imported row gets one when the same call is found in a local log. `rebuild_source` deletes only rows whose origin file is among the source's logs currently on disk, then re-ingests those files. Rows from deleted logs, rows imported from the archive, and rows stored before schema v3 that have not been re-parsed since (`origin_file` NULL) are untouched. A disabled source is not rebuilt.

**Delete stored data** (§9.5) removes the source's rows locally and marks every month dirty so this machine's snapshots drop them on the next push. Other Macs keep their copies in the archive: rows they had handed to this machine are reclaimed when they pull its smaller snapshot (see Reclaim above) and pushed from there; the source is hidden there until the user deletes it on each Mac. The deleting Mac may import those rows again from the other Macs' snapshots; they stay owned by those Macs, are never exported by it, and stay hidden while the source is disabled.

**Health.** `setting` records `archive.last_push_ms`, `archive.last_pull_ms` and the last error. The app warns (§9.6) when the destination is unavailable, when the last successful push is more than 7 days old, or when the last ingest was more than 25 days ago (Claude may have deleted logs AgentBar never saw).

**Privacy.** Snapshots hold token counts, model names, timestamps, session ids and project paths; never prompts or outputs. The web-service sink will encrypt client-side with a key the service never sees.

Schema additions:

```sql
ALTER TABLE usage_event ADD COLUMN origin_machine TEXT;  -- owner; existing rows: this machine
ALTER TABLE usage_event ADD COLUMN origin_file TEXT;     -- hash of the log path; NULL for imported rows
CREATE TABLE archive_file (key TEXT PRIMARY KEY, machine_id TEXT NOT NULL,
  month TEXT NOT NULL, size INTEGER, modified_ms INTEGER, imported_at INTEGER,
  error TEXT);                                               -- why it could not be imported
CREATE TABLE archive_dirty_month (month TEXT PRIMARY KEY);   -- 'YYYY-MM' (UTC)
```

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

Days follow the app's day boundary: the rollover hour stored in the DB settings (the app's Settings, §9.4; 4 when unset) in the system time zone (`$TZ` if set). `--rollover-hour HOUR` and `--tz ZONE` override either for one run without changing the stored setting.

| Command | Output |
|---|---|
| `agentbar` / `agentbar summary [--since --until --source]` | tokei-style table: source → model rows with input/output/reasoning/cache-read/cache-write/total tokens and $, plus totals |
| `agentbar daily` / `agentbar weekly` | one row per day or week. `--json` for machine output |
| `agentbar gauge [--at TIMESTAMP]` | today's value, baseline mode, baseline value, contributing days, fill % |
| `agentbar heatmap [--year YYYY]` | GitHub-style contribution grid with Unicode blocks and ANSI colors |
| `agentbar sources` | detected roots, file counts, oldest and newest event per source |
| `agentbar ingest --full` | rebuild from scratch, keeping archived events from vanished files |
| `agentbar archive status\|push\|pull [--dest PATH]` | destination, machines found, last push/pull, dirty months; push or pull now |

Crates: `clap`, `comfy-table`, `owo-colors`.

---

## 9. macOS app

### 9.1 Menu bar
- **Icon:** an `NSStatusItem` with a monochrome template ring about 16pt across, tinted by the system like other menu bar icons. Settings › Menu bar › "Ring shows" picks what it measures: **Today's activity** (default, below) or **Subscription usage** (§9.7).
  - A faint track and a solid arc from 12 o'clock showing today's fill from 0 to 100%. At 100% the ring is closed.
  - Over 100%, the ring stays closed and a solid dot appears in the center. The menu bar ring doesn't lap; the in-app rings keep the colored, lapping style.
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
- **Archive notices** (replace the earlier Claude retention tip): see §9.6.

### 9.4 Settings
- Menu bar ring: Today's activity / Subscription usage, with each provider's quota windows and Check Now (§9.7)
- Day rollover hour (0–23, default 4)
- Archive destination and status (see §9.6)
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

### 9.6 Archive destination
- **Onboarding:** after the sources sheet, "Where should AgentBar keep your history?"
  - **iCloud Drive (Recommended)**, preselected. Greyed out with an explanation if iCloud Drive is off.
  - **Choose a folder…**
  - **Web service**: shown disabled as "Coming later".
  - **Only on this Mac**: allowed; explains that history is lost with the Mac.
  - If the chosen destination already holds an archive, offer **Restore history** (§4.1).
- **Settings → Archive:** the same choice, plus last backup time, the Macs found in the archive, "Back up now", and "Show in Finder". Changing the destination copies the existing files to the new one before switching. Files still in iCloud as placeholders are downloaded first (bounded wait); any left are copied later (§4.1 iCloud specifics), and the confirmation and Settings say how many.
- **Notices in the window** (dismissible until the condition changes):
  - destination unavailable (iCloud signed out, folder missing or read-only)
  - no successful backup for 7+ days
  - "Only on this Mac" is selected
  - AgentBar hadn't scanned for 25+ days, so some Claude history may be missing

---

### 9.7 Subscription quota
In **Subscription usage** mode the menu bar ring shows the fullest quota window across subscriptions (0–100%; the center dot means a limit was reached). The tooltip lists every window, fullest first, with its reset time. Nothing is checked in the default mode.

- **Codex:** local files only. Codex writes `payload.rate_limits` (`primary`/`secondary`: `used_percent`, `window_minutes`, `resets_at`) on `token_count` lines; the app reads the newest such line from the most recent `$CODEX_HOME/sessions` rollouts, scanning backwards from the end of each file.
- **Claude:** Claude Code doesn't log quota, so the app calls `GET https://api.anthropic.com/api/oauth/usage` (undocumented; parsed leniently: the `limits` array, else `five_hour`/`seven_day*`) with Claude Code's own OAuth access token. To avoid the expired-token bug:
  - The token is read from the `Claude Code-credentials` Keychain item through `/usr/bin/security` on **every** check, never cached, so Claude Code's own refreshes are picked up. Going through `security` means macOS's access prompt, if any, is answered once rather than per app build.
  - The app **never refreshes** the token (the refresh token is single-use; refreshing would sign Claude Code out).
  - An expired token (by `expiresAt`) is never sent; a 401/403 is treated the same way: "updates after Claude Code next runs", not an error.
  - The last good numbers are kept in `UserDefaults` and shown with their age. Any window whose `resets_at` has passed counts as 0%.
- Checks run every 5 minutes while the mode is on (15 after a failure), on wake, and from Settings › Check Now.
- Known gap: while Claude Code's token is expired (Claude Code hasn't run for a few hours), usage elsewhere (claude.ai, the desktop app) isn't seen until Claude Code runs again.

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
5. **M5 Polish:** settings, launch at login, models.dev refresh, empty states.
6. **M6 Archive:** iCloud Drive and folder destinations, monthly per-machine snapshots, restore, cross-Mac dedupe, onboarding and settings (§4.1, §9.6). Web-service sink later.

## 12. Open items (non-blocking)
- App name: "AgentBar" is a placeholder taken from the folder name.
- Ring color: a single Activity-style gradient is proposed. A per-provider tint option could come later.
- Intel (x86_64) build: skipped for now.
- iCloud: a plain iCloud Drive folder is used because it needs no entitlement. If the app is ever signed and distributed, switch to an app ubiquity container (`iCloud.com.kurtbuilds.AgentBar`).
- Web-service archive: hosting, auth and encryption design.
