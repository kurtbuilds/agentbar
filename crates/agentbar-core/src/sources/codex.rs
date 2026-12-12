//! Codex rollout parser.
//!
//! Ported from tokscale (MIT): `crates/tokscale-core/src/sessions/codex.rs`
//! (token_count accounting, the out-of-order snapshot heuristic, fork-replay
//! skipping, `token_usage_record` settlement, dedup identities) and the Codex
//! root in `clients.rs`. Agent bucketing, OpenClaw ownership, headless
//! `codex exec` JSON and turn/duration bookkeeping are not ported.
//!
//! Service tier: an `event_msg` / `thread_settings_applied` line with
//! `thread_settings.service_tier == "priority"` puts the thread on priority
//! processing until a later one names another tier. Calls made meanwhile are
//! emitted with the model id suffixed by [`crate::pricing::PRIORITY_SUFFIX`],
//! which pricing bills at twice the standard rate (as tokscale does).
//!
//! Layout: `$CODEX_HOME/{sessions/YYYY/MM/DD,archived_sessions}/rollout-*.jsonl`
//! and their `.jsonl.zst` archives. A rollout starts with `session_meta`
//! (thread id, cwd); `turn_context` lines name the model; `event_msg` /
//! `token_count` lines carry `info.last_token_usage` (the per-call increment)
//! and `info.total_token_usage` (cumulative, used only for identity and
//! ordering). The same rollout can exist both live and archived, so keys are
//! derived from the thread id and cumulative totals, never from the path.

use super::util::{
    canonical_roots, contains, counts_plausible, env_dir, file_name_ends_with, for_each_line,
    io_err, json_count, mtime_ms, open_at, parse_rfc3339_ms, walk_files,
};
use crate::model::{SourceKind, TokenBreakdown, UsageEvent};
use crate::parser::{Env, FileKind, ParseError, ParseOutput, Resume, SourceParser};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::io::BufReader;
use std::path::{Path, PathBuf};

pub struct CodexParser;

impl SourceParser for CodexParser {
    fn kind(&self) -> SourceKind {
        SourceKind::Codex
    }

    /// 2: archives count records pending at EOF, record keys for confirmed
    /// records, fork-child scope, absurd counts skipped, versioned state.
    /// 3: priority service tier marked on the model id.
    fn parser_version(&self) -> u32 {
        3
    }

    fn roots(&self, env: &Env) -> Vec<PathBuf> {
        let home = env
            .var("CODEX_HOME")
            .map(|d| env_dir(&env.home, d))
            .unwrap_or_else(|| env.home.join(".codex"));
        canonical_roots(vec![home.join("sessions"), home.join("archived_sessions")])
    }

    fn discover_files(&self, root: &Path) -> Vec<PathBuf> {
        walk_files(root, |p| {
            file_name_ends_with(p, ".jsonl") || file_name_ends_with(p, ".jsonl.zst")
        })
    }

    fn file_kind(&self, path: &Path) -> FileKind {
        if is_zst(path) {
            FileKind::Immutable
        } else {
            FileKind::AppendOnly
        }
    }

    fn parse(&self, path: &Path, resume: Option<&Resume>) -> Result<ParseOutput, ParseError> {
        let mut p = FileParser::new(path);
        if is_zst(path) {
            let file = std::fs::File::open(path).map_err(|e| io_err(path, e))?;
            let decoder =
                zstd::stream::read::Decoder::new(file).map_err(|e| format_err(path, e))?;
            // A truncated or corrupt frame surfaces while reading.
            for_each_line(BufReader::new(decoder), 0, true, |l| p.line(l))
                .map_err(|e| format_err(path, e))?;
            // An archive never grows: a record still waiting for its
            // token_count at EOF will never get one, so count it now (it is
            // parsed exactly once, so this is its only chance).
            p.emit_pending_record();
            return Ok(p.finish(0));
        }
        // A live file may still grow, so (like tokscale) a record pending at
        // EOF stays pending; it travels in `Resume.state` and is settled by
        // whatever the resumed parse reads next.
        let start = match resume.filter(|r| r.byte_offset > 0) {
            Some(r) => match decode_state(&r.state) {
                Some(state) => {
                    p.state = state;
                    r.byte_offset
                }
                // Unreadable or foreign carry state: resuming without it
                // would misattribute the rest of the file, so re-read it
                // from the start. Re-emitted events are duplicates, which
                // the store merges.
                None => 0,
            },
            None => 0,
        };
        let reader = open_at(path, start)?;
        let end =
            for_each_line(reader, start, false, |l| p.line(l)).map_err(|e| io_err(path, e))?;
        Ok(p.finish(end))
    }
}

/// Version of the [`State`] JSON in `Resume.state`. Bump on any change to
/// `State` or `PendingRecord` that an older encoding can't be read as.
const STATE_VERSION: u32 = 2;

#[derive(Serialize)]
struct StateOut<'a> {
    v: u32,
    state: &'a State,
}

#[derive(Deserialize)]
struct StateIn {
    v: u32,
    state: State,
}

fn encode_state(state: &State) -> Vec<u8> {
    serde_json::to_vec(&StateOut {
        v: STATE_VERSION,
        state,
    })
    .unwrap_or_default()
}

/// `None` for an empty, undecodable or other-version state.
fn decode_state(raw: &[u8]) -> Option<State> {
    serde_json::from_slice::<StateIn>(raw)
        .ok()
        .filter(|s| s.v == STATE_VERSION)
        .map(|s| s.state)
}

fn is_zst(path: &Path) -> bool {
    file_name_ends_with(path, ".zst")
}

fn format_err(path: &Path, e: std::io::Error) -> ParseError {
    ParseError::Format {
        path: path.to_path_buf(),
        message: format!("zstd: {e}"),
    }
}

/// Thread id from `rollout-<YYYY-MM-DDTHH-MM-SS>-<uuid>.jsonl[.zst]`, else the
/// file stem. Only used when a rollout has no `session_meta`.
fn session_id_from_path(path: &Path) -> String {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let stem = name
        .strip_suffix(".zst")
        .unwrap_or(name)
        .strip_suffix(".jsonl")
        .unwrap_or(name);
    stem.strip_prefix("rollout-")
        .and_then(|s| s.get(20..))
        .filter(|id| id.len() == 36)
        .unwrap_or(stem)
        .to_string()
}

// ---------------------------------------------------------------------------
// Wire format
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "type")]
    ty: String,
    timestamp: Option<String>,
    payload: Option<Payload>,
}

#[derive(Deserialize, Default)]
struct Payload {
    id: Option<String>,
    forked_from_id: Option<String>,
    #[serde(rename = "type")]
    ty: Option<String>,
    model: Option<String>,
    model_name: Option<String>,
    model_info: Option<ModelInfo>,
    info: Option<Info>,
    /// `token_usage_record` only.
    usage: Option<RawUsage>,
    response_id: Option<String>,
    thread_id: Option<String>,
    turn_id: Option<String>,
    started_at: Option<Value>,
    source: Option<Value>,
    thread_source: Option<String>,
    cwd: Option<String>,
    /// `world_state` snapshot.
    state: Option<Value>,
    /// `thread_settings_applied`.
    thread_settings: Option<ThreadSettings>,
}

#[derive(Deserialize)]
struct ThreadSettings {
    service_tier: Option<Value>,
}

#[derive(Deserialize)]
struct ModelInfo {
    slug: Option<String>,
}

#[derive(Deserialize)]
struct Info {
    model: Option<String>,
    model_name: Option<String>,
    last_token_usage: Option<RawUsage>,
    total_token_usage: Option<RawUsage>,
}

#[derive(Deserialize)]
struct RawUsage {
    input_tokens: Option<Value>,
    output_tokens: Option<Value>,
    cached_input_tokens: Option<Value>,
    cache_read_input_tokens: Option<Value>,
    cache_write_input_tokens: Option<Value>,
    reasoning_output_tokens: Option<Value>,
    total_tokens: Option<Value>,
}

impl RawUsage {
    fn has_counters(&self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cached_input_tokens.is_some()
            || self.cache_read_input_tokens.is_some()
            || self.reasoning_output_tokens.is_some()
    }

    fn reported_total(&self) -> Option<u64> {
        json_count(self.total_tokens.as_ref())
    }
}

fn extract_model(p: &Payload) -> Option<String> {
    let non_empty = |s: &Option<String>| s.clone().filter(|s| !s.is_empty());
    p.model_info
        .as_ref()
        .and_then(|mi| non_empty(&mi.slug))
        .or_else(|| non_empty(&p.model))
        .or_else(|| non_empty(&p.model_name))
        .or_else(|| p.info.as_ref().and_then(info_model))
}

fn info_model(info: &Info) -> Option<String> {
    info.model
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| info.model_name.clone().filter(|s| !s.is_empty()))
}

// ---------------------------------------------------------------------------
// Counters
// ---------------------------------------------------------------------------

/// tokscale `CodexTotals`: Codex's four counters, plus the cache-write count
/// newer builds report (carried along, never compared).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Totals {
    input: u64,
    output: u64,
    cached: u64,
    reasoning: u64,
    #[serde(default)]
    cache_write: u64,
}

impl Totals {
    fn from_raw(u: &RawUsage) -> Totals {
        let n = |v: &Option<Value>| json_count(v.as_ref()).unwrap_or(0);
        Totals {
            input: n(&u.input_tokens),
            output: n(&u.output_tokens),
            cached: n(&u.cached_input_tokens).max(n(&u.cache_read_input_tokens)),
            reasoning: n(&u.reasoning_output_tokens),
            cache_write: n(&u.cache_write_input_tokens),
        }
    }

    /// No counter is beyond [`super::util::MAX_TOKEN_COUNT`].
    fn plausible(self) -> bool {
        counts_plausible(&[
            self.input,
            self.output,
            self.cached,
            self.reasoning,
            self.cache_write,
        ])
    }

    fn same_counts(self, o: Totals) -> bool {
        self.input == o.input
            && self.output == o.output
            && self.cached == o.cached
            && self.reasoning == o.reasoning
    }

    fn delta_from(self, prev: Totals) -> Option<Totals> {
        Some(Totals {
            input: self.input.checked_sub(prev.input)?,
            output: self.output.checked_sub(prev.output)?,
            cached: self.cached.checked_sub(prev.cached)?,
            reasoning: self.reasoning.checked_sub(prev.reasoning)?,
            cache_write: self.cache_write.saturating_sub(prev.cache_write),
        })
    }

    /// Input and output each match: the same response, whatever the split.
    fn reports_same_response(self, o: Totals) -> bool {
        self.input == o.input && self.output == o.output
    }

    fn saturating_add(self, o: Totals) -> Totals {
        Totals {
            input: self.input.saturating_add(o.input),
            output: self.output.saturating_add(o.output),
            cached: self.cached.saturating_add(o.cached),
            reasoning: self.reasoning.saturating_add(o.reasoning),
            cache_write: self.cache_write.saturating_add(o.cache_write),
        }
    }

    fn total(self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cached)
            .saturating_add(self.reasoning)
    }

    fn is_within(self, b: Totals) -> bool {
        self.input <= b.input
            && self.output <= b.output
            && self.cached <= b.cached
            && self.reasoning <= b.reasoning
    }

    /// tokscale `looks_like_stale_regression`: a cumulative total that drops
    /// only slightly (≥98% of the previous, or by at most ~2 recent
    /// increments) is an out-of-order snapshot, not a reset.
    fn looks_like_stale_regression(self, prev: Totals, last: Totals) -> bool {
        let (p, c, l) = (prev.total(), self.total(), last.total());
        if p == 0 || c == 0 || l == 0 {
            return false;
        }
        c.saturating_mul(100) >= p.saturating_mul(98) || c.saturating_add(l.saturating_mul(2)) >= p
    }

    /// `input` excludes cached input; reasoning is a subset of
    /// output and is split out of it.
    ///
    /// `cache_write_input_tokens` maps to `cache_write_5m` and is *not*
    /// subtracted from `input`. Whether Codex counts cache writes inside
    /// `input_tokens` (as it does cached reads) is unknown: every real log
    /// seen so far reports 0. If it does, `input` over-counts by the write.
    /// Every subtraction saturates, so no combination of counters (e.g. a
    /// cache write larger than `input - cached`) can underflow.
    fn tokens(self) -> TokenBreakdown {
        let cached = self.cached.min(self.input);
        let reasoning = self.reasoning.min(self.output);
        TokenBreakdown {
            input: self.input.saturating_sub(cached),
            output: self.output.saturating_sub(reasoning),
            reasoning,
            cache_read: cached,
            cache_write_5m: self.cache_write,
            cache_write_1h: 0,
        }
    }

    fn fingerprint(self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.input, self.output, self.cached, self.reasoning
        )
    }
}

// ---------------------------------------------------------------------------
// Carry state (persisted in `Resume.state` as JSON)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    session_id: Option<String>,
    forked_from_id: Option<String>,
    cwd: Option<String>,
    model: Option<String>,
    previous_totals: Option<Totals>,
    usage_ordinal: u64,
    current_turn_id: Option<String>,
    turn_id_announced_by_task_started: bool,

    // Fork replay gate (tokscale `forked_child_*`).
    fork_waiting: bool,
    fork_child_id: Option<String>,
    fork_replay_session_id: Option<String>,
    fork_task_started_turn_ids: HashSet<String>,
    fork_is_user_fork: bool,
    fork_inherited_baseline: Option<Totals>,
    fork_inherited_reported_total: Option<u64>,
    /// A forked child's totals have moved past the inherited baseline: what
    /// follows is the child's own activity, keyed under the child's id.
    fork_past_baseline: bool,

    // `token_usage_record` settlement.
    pending_record: Option<PendingRecord>,
    settled_records: VecDeque<Totals>,

    /// The thread is on the priority service tier.
    #[serde(default)]
    priority: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PendingRecord {
    usage: Totals,
    ts_ms: Option<i64>,
    turn_id: Option<String>,
    response_id: Option<String>,
    model: Option<String>,
    after_compacted: bool,
    /// The priority tier was on when the record was written.
    #[serde(default)]
    priority: bool,
}

const SETTLED_RECORD_LIMIT: usize = 16;

impl State {
    /// Key prefix for this thread's events.
    ///
    /// A forked child copies its parent's history, so until the child's
    /// totals move past the inherited baseline its keys use the parent's id
    /// (copied history dedupes against the parent and sibling forks). After
    /// that the child's own calls are scoped `{parent}:fork:{child}`, so a
    /// parent call and a child call with identical totals can't collapse.
    /// Without a known baseline the boundary is unknowable and the parent
    /// scope is kept (tokscale's behavior).
    fn dedup_scope(&self, fallback: &str) -> String {
        match (&self.forked_from_id, &self.fork_child_id) {
            (Some(parent), Some(child)) if self.fork_past_baseline => {
                format!("{parent}:fork:{child}")
            }
            (Some(parent), _) => parent.clone(),
            _ => self
                .session_id
                .clone()
                .unwrap_or_else(|| fallback.to_string()),
        }
    }

    fn take_settled(&mut self, emitted: Totals) -> bool {
        match self
            .settled_records
            .iter()
            .position(|u| u.reports_same_response(emitted))
        {
            Some(i) => {
                self.settled_records.remove(i);
                true
            }
            None => false,
        }
    }

    fn remember_settled(&mut self, usage: Totals) {
        if self.settled_records.len() == SETTLED_RECORD_LIMIT {
            self.settled_records.pop_front();
        }
        self.settled_records.push_back(usage);
    }
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

struct Draft {
    key: String,
    ts_ms: i64,
    model: Option<String>,
    tokens: TokenBreakdown,
    priority: bool,
}

struct FileParser {
    path: PathBuf,
    path_session: String,
    fallback_ts: Option<i64>,
    state: State,
    drafts: Vec<Draft>,
    skipped: u64,
}

impl FileParser {
    fn new(path: &Path) -> FileParser {
        FileParser {
            path: path.to_path_buf(),
            path_session: session_id_from_path(path),
            fallback_ts: None,
            state: State::default(),
            drafts: Vec::new(),
            skipped: 0,
        }
    }

    fn fallback_ts(&mut self) -> i64 {
        *self.fallback_ts.get_or_insert_with(|| mtime_ms(&self.path))
    }

    fn line(&mut self, raw: &[u8]) {
        // Bulk of a rollout: conversation items, never usage.
        if raw
            .get(..raw.len().min(96))
            .is_some_and(|head| contains(head, b"\"type\":\"response_item\""))
        {
            return;
        }
        if raw.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let entry = match serde_json::from_slice::<Entry>(raw) {
            Ok(e) => e,
            Err(_) => {
                if contains(raw, b"token_count") || contains(raw, b"token_usage_record") {
                    self.skipped += 1;
                }
                return;
            }
        };
        let Some(payload) = entry.payload else { return };
        self.entry(&entry.ty, entry.timestamp.as_deref(), payload);
    }

    fn entry(&mut self, ty: &str, timestamp: Option<&str>, payload: Payload) {
        let ts = timestamp.and_then(parse_rfc3339_ms);
        let pty = payload.ty.as_deref();
        let is_event = |name: &str| ty == "event_msg" && pty == Some(name);

        if ty == "token_usage_record" {
            let from_other_thread = payload
                .thread_id
                .as_deref()
                .zip(self.state.session_id.as_deref())
                .is_some_and(|(thread, own)| thread != own);
            if !self.state.fork_waiting && !from_other_thread {
                // A record still pending never got its token_count.
                self.emit_pending_record();
                let usage = payload
                    .usage
                    .as_ref()
                    .filter(|u| u.has_counters())
                    .map(Totals::from_raw);
                if usage.is_some_and(|u| !u.plausible()) {
                    self.skipped += 1;
                    return;
                }
                self.state.pending_record = usage.map(|usage| PendingRecord {
                    usage,
                    ts_ms: ts,
                    turn_id: payload
                        .turn_id
                        .clone()
                        .or_else(|| self.state.current_turn_id.clone()),
                    response_id: payload.response_id.clone(),
                    model: extract_model(&payload),
                    after_compacted: false,
                    priority: self.state.priority,
                });
            }
            return;
        }

        // A new turn (or a terminal event of the pending record's turn) means
        // its token_count will not come: count the record on its own.
        if !self.state.fork_waiting {
            if ty == "compacted"
                && let Some(r) = self.state.pending_record.as_mut()
            {
                r.after_compacted = true;
            }
            let starts_other_turn = is_event("task_started")
                || (ty == "turn_context"
                    && self
                        .state
                        .pending_record
                        .as_ref()
                        .is_some_and(|r| r.turn_id != payload.turn_id));
            let ends_pending_turn = (is_event("turn_aborted") || is_event("task_complete"))
                && self
                    .state
                    .pending_record
                    .as_ref()
                    .is_some_and(|r| payload.turn_id.is_none() || r.turn_id == payload.turn_id);
            if starts_other_turn || ends_pending_turn {
                self.emit_pending_record();
            }
        }

        let payload_model = extract_model(&payload);
        let is_token_count = is_event("token_count");
        let usage_ordinal = is_token_count.then(|| {
            let n = self.state.usage_ordinal;
            self.state.usage_ordinal += 1;
            n
        });

        if is_event("task_started") {
            self.state.current_turn_id = payload.turn_id.clone();
            self.state.turn_id_announced_by_task_started = payload.turn_id.is_some();
        } else if ty == "turn_context" {
            if payload.turn_id.is_some() {
                self.state.current_turn_id = payload.turn_id.clone();
            } else if !self.state.turn_id_announced_by_task_started {
                self.state.current_turn_id = None;
            }
            self.state.turn_id_announced_by_task_started = false;
        }

        if self.state.fork_waiting {
            if ty == "turn_context" && self.fork_turn_starts_own_session(payload.turn_id.as_deref())
            {
                let st = &mut self.state;
                st.fork_waiting = false;
                st.fork_replay_session_id = None;
                st.fork_task_started_turn_ids.clear();
                st.fork_is_user_fork = false;
                if let Some(id) = st.fork_child_id.clone() {
                    st.session_id = Some(id);
                }
                // Falls through: this turn_context sets the model below.
            } else {
                if is_event("task_started")
                    && self.fork_task_starts_own_session(&payload)
                    && let Some(id) = payload.turn_id.clone()
                {
                    self.state.fork_task_started_turn_ids.insert(id);
                }
                if ty == "session_meta"
                    && let Some(id) = &payload.id
                    && self
                        .state
                        .fork_child_id
                        .as_deref()
                        .is_some_and(|child| child != id)
                {
                    // Newer fork logs embed the parent's session_meta
                    // before replaying its history.
                    self.state.fork_replay_session_id = Some(id.clone());
                }
                if is_token_count
                    && let Some(total) = payload
                        .info
                        .as_ref()
                        .and_then(|i| i.total_token_usage.as_ref())
                {
                    let t = Totals::from_raw(total);
                    self.state.previous_totals = Some(t);
                    self.state.fork_inherited_baseline = Some(t);
                    self.state.fork_inherited_reported_total = total.reported_total();
                }
                return;
            }
        }

        // After the fork-replay skip: a fork child's replayed parent settings
        // don't carry over (matches tokscale).
        if is_event("thread_settings_applied")
            && let Some(settings) = &payload.thread_settings
        {
            self.state.priority =
                settings.service_tier.as_ref().and_then(Value::as_str) == Some("priority");
        }

        if ty == "world_state"
            && self.state.model.is_none()
            && let Some(m) = payload
                .state
                .as_ref()
                .and_then(|s| s.get("model"))
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
        {
            self.state.model = Some(m.to_string());
        }

        if ty == "session_meta" {
            self.session_meta(&payload);
            return;
        }

        if ty == "turn_context" {
            self.state.model = payload_model.or_else(|| self.state.model.clone());
            return;
        }

        if is_token_count {
            self.token_count(&payload, payload_model, ts, usage_ordinal.unwrap_or(0));
        }
    }

    fn session_meta(&mut self, p: &Payload) {
        let st = &mut self.state;
        if let Some(id) = &p.id {
            st.session_id = Some(id.clone());
        }
        if let Some(cwd) = p.cwd.as_ref().filter(|c| !c.is_empty()) {
            st.cwd = Some(cwd.clone());
        }
        let forked_from = p
            .forked_from_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .or_else(|| {
                p.source
                    .as_ref()?
                    .get("subagent")?
                    .get("thread_spawn")?
                    .get("parent_thread_id")?
                    .as_str()
                    .filter(|id| !id.is_empty())
            });
        if let Some(parent) = forked_from {
            let repeated_active_child_meta = !st.fork_waiting
                && p.id.is_some()
                && st.fork_child_id.as_deref() == p.id.as_deref();
            st.forked_from_id = Some(parent.to_string());
            st.fork_child_id = p.id.clone();
            if !repeated_active_child_meta {
                st.fork_waiting = true;
                st.fork_replay_session_id = None;
                st.fork_inherited_baseline = None;
                st.fork_inherited_reported_total = None;
                st.fork_past_baseline = false;
                st.fork_task_started_turn_ids.clear();
                st.fork_is_user_fork = p.thread_source.as_deref() == Some("user");
            }
        }
    }

    fn token_count(
        &mut self,
        p: &Payload,
        payload_model: Option<String>,
        ts: Option<i64>,
        ordinal: u64,
    ) {
        let Some(info) = p.info.as_ref() else { return };
        let model = payload_model
            .or_else(|| info_model(info))
            .or_else(|| self.state.model.clone());
        if model.is_some() {
            self.state.model = model.clone();
            let m = model.clone();
            for d in self.drafts.iter_mut().filter(|d| d.model.is_none()) {
                d.model = m.clone();
            }
        }

        let total = info.total_token_usage.as_ref().map(Totals::from_raw);
        let last = info.last_token_usage.as_ref().map(Totals::from_raw);
        let reported = info
            .total_token_usage
            .as_ref()
            .and_then(RawUsage::reported_total);
        if total.into_iter().chain(last).any(|t| !t.plausible())
            || reported.is_some_and(|r| !counts_plausible(&[r]))
        {
            self.skipped += 1;
            return;
        }

        // Forked children can replay several parent snapshots after their
        // own first turn_context; skip until totals move past the baseline.
        let st = &mut self.state;
        let skip_inherited = info
            .total_token_usage
            .as_ref()
            .and_then(RawUsage::reported_total)
            .zip(st.fork_inherited_reported_total)
            .is_some_and(|(t, base)| t <= base)
            || total
                .zip(st.fork_inherited_baseline)
                .is_some_and(|(t, base)| t.is_within(base));
        if skip_inherited {
            st.pending_record = None;
            return;
        }
        let had_baseline = st.fork_inherited_baseline.take().is_some();
        let had_reported_baseline = st.fork_inherited_reported_total.take().is_some();
        if had_baseline || had_reported_baseline {
            st.fork_past_baseline = true;
        }

        // tokscale's (total, last, previous) table. `last_token_usage` is the
        // increment; totals only gate duplicates and regressions.
        let emitted = match (total, last, st.previous_totals) {
            (Some(t), Some(l), Some(prev)) => {
                if t.same_counts(prev)
                    || (t.delta_from(prev).is_none() && t.looks_like_stale_regression(prev, l))
                {
                    None
                } else {
                    Some((l, Some(t)))
                }
            }
            // First snapshot: the increment, not the (possibly resumed) total.
            (Some(t), Some(l), None) => Some((l, Some(t))),
            (Some(t), None, Some(prev)) => {
                if t.same_counts(prev) {
                    None
                } else if let Some(d) = t.delta_from(prev) {
                    Some((d, Some(t)))
                } else {
                    st.previous_totals = Some(t);
                    None
                }
            }
            (Some(t), None, None) => Some((t, Some(t))),
            (None, Some(l), Some(prev)) => Some((l, Some(prev.saturating_add(l)))),
            (None, Some(l), None) => Some((l, None)),
            (None, None, _) => None,
        }
        // Zero snapshots (e.g. after compaction) don't move the baseline.
        .filter(|(u, _)| !u.tokens().is_zero());

        let Some((usage, next_totals)) = emitted else {
            if st
                .pending_record
                .as_ref()
                .is_some_and(|r| r.after_compacted)
            {
                self.emit_pending_record();
            }
            return;
        };
        st.previous_totals = next_totals;

        // The pending record this token_count reports, if any.
        let confirmed_response_id = if st
            .pending_record
            .as_ref()
            .is_some_and(|r| r.usage.reports_same_response(usage))
        {
            st.pending_record.take().and_then(|r| r.response_id)
        } else if st.take_settled(usage) {
            // Late report of a record already counted on its own.
            return;
        } else if st
            .pending_record
            .as_ref()
            .is_some_and(|r| r.after_compacted)
        {
            self.emit_pending_record();
            None
        } else {
            // Outside compaction the next report confirms the record by order.
            self.state.pending_record.take().and_then(|r| r.response_id)
        };
        self.state.turn_id_announced_by_task_started = false;

        let scope = self.state.dedup_scope(&self.path_session);
        let key = match (confirmed_response_id, total, ts) {
            // The token_count of a record keeps the record's key, so an
            // archive that counted the record alone at EOF and a live copy
            // that later saw its token_count yield one row, not two.
            (Some(id), _, _) => format!("{scope}:rec:{id}"),
            (None, Some(t), _) => format!("{scope}:{}", t.fingerprint()),
            (None, None, Some(ts)) => format!("{scope}:ts{ts}:{}", usage.fingerprint()),
            (None, None, None) => format!("{scope}:n{ordinal}:{}", usage.fingerprint()),
        };
        let ts_ms = match ts {
            Some(ts) => ts,
            None => self.fallback_ts(),
        };
        self.drafts.push(Draft {
            key,
            ts_ms,
            model,
            tokens: usage.tokens(),
            priority: self.state.priority,
        });
    }

    /// Count the pending `token_usage_record` as its own event.
    fn emit_pending_record(&mut self) {
        let Some(r) = self.state.pending_record.take() else {
            return;
        };
        let tokens = r.usage.tokens();
        if tokens.is_zero() {
            return;
        }
        let scope = self.state.dedup_scope(&self.path_session);
        let key = match &r.response_id {
            Some(id) => format!("{scope}:rec:{id}"),
            None => format!(
                "{scope}:rec:{}:{}",
                r.ts_ms.unwrap_or(0),
                r.usage.fingerprint()
            ),
        };
        let ts_ms = match r.ts_ms {
            Some(ts) => ts,
            None => self.fallback_ts(),
        };
        self.state.remember_settled(r.usage);
        self.drafts.push(Draft {
            key,
            ts_ms,
            model: r.model.or_else(|| self.state.model.clone()),
            tokens,
            priority: r.priority,
        });
    }

    /// tokscale `forked_child_turn_starts_own_session`.
    fn fork_turn_starts_own_session(&self, turn_id: Option<&str>) -> bool {
        let st = &self.state;
        if st.fork_replay_session_id.is_none() {
            return true;
        }
        let Some(child) = st.fork_child_id.as_deref() else {
            return true;
        };
        match (turn_id, uuid_v7_order_key(child)) {
            (Some(turn), Some(child_key)) => {
                let Some(turn_key) = uuid_v7_order_key(turn) else {
                    return st.fork_is_user_fork || st.fork_task_started_turn_ids.contains(turn);
                };
                // Compare only the 48-bit millisecond prefix.
                match turn_key[..12].cmp(&child_key[..12]) {
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Less => false,
                    std::cmp::Ordering::Equal => {
                        st.fork_is_user_fork || st.fork_task_started_turn_ids.contains(turn)
                    }
                }
            }
            _ => true,
        }
    }

    /// tokscale `forked_child_task_starts_own_session`.
    fn fork_task_starts_own_session(&self, p: &Payload) -> bool {
        let (Some(turn), Some(child)) = (p.turn_id.as_deref(), self.state.fork_child_id.as_deref())
        else {
            return false;
        };
        let Some(child_key) = uuid_v7_order_key(child) else {
            return true;
        };
        if let Some(turn_key) = uuid_v7_order_key(turn) {
            return turn_key[..12] >= child_key[..12];
        }
        let Some(started_at) = p
            .started_at
            .as_ref()
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        else {
            return false;
        };
        let Ok(child_ms) = i64::from_str_radix(&child_key[..12], 16) else {
            return false;
        };
        started_at >= child_ms / 1000
    }

    fn finish(mut self, end: u64) -> ParseOutput {
        let st = &self.state;
        let events = self
            .drafts
            .drain(..)
            .map(|d| UsageEvent {
                source: SourceKind::Codex,
                dedup_key: d.key,
                ts_ms: d.ts_ms,
                model: {
                    let model = d.model.unwrap_or_else(|| "unknown".to_string());
                    if d.priority {
                        model + crate::pricing::PRIORITY_SUFFIX
                    } else {
                        model
                    }
                },
                session_id: st.session_id.clone().or(Some(self.path_session.clone())),
                cwd: st.cwd.clone(),
                tokens: d.tokens,
            })
            .collect();
        ParseOutput {
            events,
            resume: Resume {
                byte_offset: end,
                state: encode_state(&self.state),
            },
            skipped: self.skipped,
        }
    }
}

/// Lowercase 32-hex key of a UUID v7 (whose first 12 hex digits are its
/// millisecond timestamp), or `None` for any other id.
fn uuid_v7_order_key(id: &str) -> Option<String> {
    let parts: Vec<&str> = id.split('-').collect();
    let lens = [8, 4, 4, 4, 12];
    if parts.len() != 5
        || parts.iter().zip(lens).any(|(p, n)| p.len() != n)
        || !parts[2].starts_with('7')
        || !parts
            .iter()
            .all(|p| p.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    Some(parts.concat().to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;

    const SID: &str = "01a00000-0000-7000-8000-000000000001";
    const ROLLOUT: &str = "rollout-2026-11-03T10-00-00-01a00000-0000-7000-8000-000000000001";

    fn fixture_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/codex")
    }

    fn live_fixture() -> PathBuf {
        fixture_root().join(format!("sessions/2026/11/03/{ROLLOUT}.jsonl"))
    }

    fn tb(input: u64, output: u64, reasoning: u64, cache_read: u64) -> TokenBreakdown {
        TokenBreakdown {
            input,
            output,
            reasoning,
            cache_read,
            ..Default::default()
        }
    }

    fn keys(out: &ParseOutput) -> Vec<&str> {
        out.events.iter().map(|e| e.dedup_key.as_str()).collect()
    }

    fn write_lines(path: &Path, lines: &[String]) {
        let mut f = std::fs::File::create(path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    fn usage(i: u64, c: u64, o: u64, r: u64) -> String {
        format!(
            r#"{{"input_tokens":{i},"cached_input_tokens":{c},"output_tokens":{o},"reasoning_output_tokens":{r},"total_tokens":{}}}"#,
            i + o
        )
    }

    fn token_count(sec: u32, total: Option<String>, last: Option<String>) -> String {
        let f = |u: Option<String>| u.unwrap_or_else(|| "null".into());
        format!(
            r#"{{"timestamp":"2026-11-03T11:00:{sec:02}.000Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{},"last_token_usage":{}}}}}}}"#,
            f(total),
            f(last)
        )
    }

    fn meta(id: &str, extra: &str) -> String {
        format!(
            r#"{{"timestamp":"2026-11-03T11:00:00.000Z","type":"session_meta","payload":{{"id":"{id}","cwd":"/synthetic/x"{extra}}}}}"#
        )
    }

    fn turn_context(turn: &str, model: &str) -> String {
        format!(
            r#"{{"timestamp":"2026-11-03T11:00:01.000Z","type":"turn_context","payload":{{"turn_id":"{turn}","model":"{model}"}}}}"#
        )
    }

    #[test]
    fn roots_and_discovery() {
        let env = Env {
            home: PathBuf::from("/h"),
            vars: HashMap::new(),
            ..Default::default()
        };
        assert_eq!(
            CodexParser.roots(&env),
            [
                PathBuf::from("/h/.codex/sessions"),
                PathBuf::from("/h/.codex/archived_sessions")
            ]
        );
        let env = Env {
            home: PathBuf::from("/h"),
            vars: [("CODEX_HOME".to_string(), "/c".to_string())].into(),
            ..Default::default()
        };
        assert_eq!(CodexParser.roots(&env)[0], PathBuf::from("/c/sessions"));

        let root = fixture_root();
        assert_eq!(CodexParser.discover_files(&root.join("sessions")).len(), 1);
        let archived = CodexParser.discover_files(&root.join("archived_sessions"));
        assert_eq!(archived.len(), 1);
        assert_eq!(CodexParser.file_kind(&archived[0]), FileKind::Immutable);
        assert_eq!(CodexParser.file_kind(&live_fixture()), FileKind::AppendOnly);
    }

    #[test]
    fn session_id_from_rollout_name() {
        assert_eq!(
            session_id_from_path(Path::new(&format!("{ROLLOUT}.jsonl.zst"))),
            SID
        );
        assert_eq!(session_id_from_path(Path::new("other.jsonl")), "other");
    }

    #[test]
    fn fixture_maps_tokens_and_skips_duplicates() {
        let out = CodexParser.parse(&live_fixture(), None).unwrap();
        assert_eq!(
            keys(&out),
            [
                format!("{SID}:1000:100:200:40"),
                format!("{SID}:3000:300:1200:100"),
                // The 2950 snapshot is a stale regression and is skipped.
                format!("{SID}:5000:500:2000:150"),
                // A compaction whose token_count never advanced the totals.
                format!("{SID}:rec:resp_compact_1"),
                // resp_2's record is confirmed by its token_count: once,
                // under the record's key.
                format!("{SID}:rec:resp_2"),
            ]
        );
        let t: Vec<_> = out.events.iter().map(|e| e.tokens).collect();
        assert_eq!(t[0], tb(800, 60, 40, 200));
        assert_eq!(t[1], tb(1000, 140, 60, 1000));
        assert_eq!(t[2], tb(1200, 150, 50, 800));
        assert_eq!(t[3], tb(500, 40, 10, 100));
        assert_eq!(t[4], tb(500, 100, 0, 1500));

        let models: Vec<_> = out.events.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(
            models,
            [
                "gpt-5-codex",
                "gpt-5-codex",
                "gpt-5-codex",
                "gpt-5.1-codex-max",
                "gpt-5.1-codex-max"
            ]
        );
        let e = &out.events[0];
        assert_eq!(e.session_id.as_deref(), Some(SID));
        assert_eq!(e.cwd.as_deref(), Some("/synthetic/codex-project"));
        assert_eq!(e.ts_ms, parse_rfc3339_ms("2026-11-03T10:00:04Z").unwrap());
        assert_eq!(
            out.events[3].ts_ms,
            parse_rfc3339_ms("2026-11-03T10:00:11Z").unwrap()
        );
        assert_eq!(out.skipped, 0);
    }

    #[test]
    fn live_and_archived_copies_yield_identical_events() {
        let live = CodexParser.parse(&live_fixture(), None).unwrap();
        let archived = CodexParser
            .parse(
                &fixture_root().join(format!("archived_sessions/{ROLLOUT}.jsonl.zst")),
                None,
            )
            .unwrap();
        assert_eq!(live.events, archived.events);
    }

    #[test]
    fn resume_carries_session_and_model_state() {
        let full = CodexParser.parse(&live_fixture(), None).unwrap();
        let content = std::fs::read(live_fixture()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{ROLLOUT}.jsonl"));

        // Every split point, including mid-line ones.
        for cut in 0..=content.len() {
            std::fs::write(&path, &content[..cut]).unwrap();
            let first = CodexParser.parse(&path, None).unwrap();
            std::fs::write(&path, &content).unwrap();
            let second = CodexParser.parse(&path, Some(&first.resume)).unwrap();
            let mut events = first.events;
            events.extend(second.events);
            assert_eq!(events, full.events, "split at byte {cut}");
            assert_eq!(second.resume.byte_offset, content.len() as u64);
        }
    }

    fn thread_tier(sec: u32, tier: &str) -> String {
        format!(
            r#"{{"timestamp":"2026-11-03T11:00:{sec:02}.000Z","type":"event_msg","payload":{{"type":"thread_settings_applied","thread_settings":{{"model":"gpt-5","service_tier":{tier}}}}}}}"#
        )
    }

    #[test]
    fn priority_service_tier_marks_the_model_until_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-x.jsonl");
        let lines = [
            meta("s1", ""),
            turn_context("t1", "gpt-5"),
            token_count(2, Some(usage(100, 0, 10, 0)), Some(usage(100, 0, 10, 0))),
            thread_tier(3, r#""priority""#),
            token_count(4, Some(usage(300, 0, 30, 0)), Some(usage(200, 0, 20, 0))),
            thread_tier(5, r#""default""#),
            token_count(6, Some(usage(400, 0, 40, 0)), Some(usage(100, 0, 10, 0))),
            thread_tier(7, r#""priority""#),
            thread_tier(8, "null"),
            token_count(9, Some(usage(500, 0, 50, 0)), Some(usage(100, 0, 10, 0))),
            thread_tier(10, r#""priority""#),
        ];
        write_lines(&path, &lines);
        let out = CodexParser.parse(&path, None).unwrap();
        let models: Vec<_> = out.events.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(models, ["gpt-5", "gpt-5 (priority)", "gpt-5", "gpt-5"]);

        // The tier travels in the resume state.
        let more = [
            token_count(11, Some(usage(600, 0, 60, 0)), Some(usage(100, 0, 10, 0))),
            String::new(),
        ];
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(f, "{}", more.join("\n").trim_end()).unwrap();
        let next = CodexParser.parse(&path, Some(&out.resume)).unwrap();
        let models: Vec<_> = next.events.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(models, ["gpt-5 (priority)"]);
    }

    #[test]
    fn missing_last_token_usage_uses_total_deltas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-x.jsonl");
        write_lines(
            &path,
            &[
                meta("s1", ""),
                turn_context("t1", "gpt-5"),
                token_count(2, Some(usage(100, 0, 10, 0)), None),
                token_count(3, Some(usage(300, 50, 30, 5)), None),
                // A regression without `last` resets the baseline silently.
                token_count(4, Some(usage(50, 0, 5, 0)), None),
                token_count(5, Some(usage(80, 0, 9, 0)), None),
                // Only `last`: added to the running baseline.
                token_count(6, None, Some(usage(7, 0, 1, 0))),
            ],
        );
        let out = CodexParser.parse(&path, None).unwrap();
        let t: Vec<_> = out.events.iter().map(|e| e.tokens).collect();
        assert_eq!(
            t,
            [
                tb(100, 10, 0, 0),
                tb(150, 15, 5, 50),
                tb(30, 4, 0, 0),
                tb(7, 1, 0, 0)
            ]
        );
        let ts = parse_rfc3339_ms("2026-11-03T11:00:06Z").unwrap();
        assert_eq!(out.events[3].dedup_key, format!("s1:ts{ts}:7:1:0:0"));
    }

    #[test]
    fn regression_beyond_heuristic_is_a_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-x.jsonl");
        write_lines(
            &path,
            &[
                meta("s1", ""),
                turn_context("t1", "gpt-5"),
                token_count(
                    2,
                    Some(usage(10_000, 0, 100, 0)),
                    Some(usage(10_000, 0, 100, 0)),
                ),
                // Far below 98% and more than two increments back: a reset,
                // so its `last` counts.
                token_count(3, Some(usage(500, 0, 5, 0)), Some(usage(500, 0, 5, 0))),
            ],
        );
        let out = CodexParser.parse(&path, None).unwrap();
        assert_eq!(out.events.len(), 2);
        assert_eq!(out.events[1].tokens, tb(500, 5, 0, 0));
    }

    #[test]
    fn fork_replay_is_skipped_and_child_activity_is_scoped_to_the_child() {
        let parent = "01a00000-0000-7000-8000-0000000000aa";
        let child = "01a00001-0000-7000-8000-0000000000bb";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-child.jsonl");
        write_lines(
            &path,
            &[
                meta(child, &format!(r#","forked_from_id":"{parent}""#)),
                // Replayed parent history: its meta, turn and token counts.
                meta(parent, ""),
                turn_context("01a00000-0000-7000-8000-00000000000c", "gpt-5"),
                token_count(2, Some(usage(1000, 0, 10, 0)), Some(usage(1000, 0, 10, 0))),
                // The child's own turn (UUID v7 later than the child id).
                turn_context("01a00002-0000-7000-8000-00000000000d", "gpt-5.1"),
                // A replayed snapshot within the inherited baseline: skipped.
                token_count(3, Some(usage(1000, 0, 10, 0)), Some(usage(1000, 0, 10, 0))),
                token_count(4, Some(usage(1500, 0, 20, 0)), Some(usage(500, 0, 10, 0))),
            ],
        );
        let out = CodexParser.parse(&path, None).unwrap();
        // Past the inherited baseline: the child's own call, under its own
        // scope, so an identical parent call can't collapse into it.
        assert_eq!(keys(&out), [format!("{parent}:fork:{child}:1500:20:0:0")]);
        assert_eq!(out.events[0].tokens, tb(500, 10, 0, 0));
        assert_eq!(out.events[0].model, "gpt-5.1");
        assert_eq!(out.events[0].session_id.as_deref(), Some(child));
    }

    #[test]
    fn fork_without_a_known_baseline_keeps_the_parent_scope() {
        // Legacy fork: no replayed token_count before the first turn, so
        // copied history is indistinguishable from the child's own and must
        // keep dedupe-compatible parent keys.
        let parent = "01a00000-0000-7000-8000-0000000000aa";
        let child = "01a00001-0000-7000-8000-0000000000bb";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-child.jsonl");
        write_lines(
            &path,
            &[
                meta(child, &format!(r#","forked_from_id":"{parent}""#)),
                turn_context("t1", "gpt-5"),
                token_count(2, Some(usage(1000, 0, 10, 0)), Some(usage(1000, 0, 10, 0))),
            ],
        );
        let out = CodexParser.parse(&path, None).unwrap();
        assert_eq!(keys(&out), [format!("{parent}:1000:10:0:0")]);
    }

    fn record(sec: u32, turn: &str, resp: &str, i: u64, o: u64) -> String {
        format!(
            r#"{{"timestamp":"2026-11-03T11:00:{sec:02}.000Z","type":"token_usage_record","payload":{{"thread_id":"s1","turn_id":"{turn}","response_id":"{resp}","usage":{{"input_tokens":{i},"output_tokens":{o}}}}}}}"#
        )
    }

    fn task_started(sec: u32, turn: &str) -> String {
        format!(
            r#"{{"timestamp":"2026-11-03T11:00:{sec:02}.000Z","type":"event_msg","payload":{{"type":"task_started","turn_id":"{turn}"}}}}"#
        )
    }

    /// Store-side merge of one parse's events into `rows` (MAX per field).
    fn merge_into(rows: &mut HashMap<String, TokenBreakdown>, events: &[UsageEvent]) {
        for e in events {
            let r = rows.entry(e.dedup_key.clone()).or_default();
            *r = r.merge_max(&e.tokens);
        }
    }

    #[test]
    fn archived_record_pending_at_eof_is_counted_once() {
        let head = [
            meta("s1", ""),
            turn_context("t1", "gpt-5"),
            record(2, "t1", "r1", 600, 50),
        ];
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join(format!("{ROLLOUT}.jsonl"));
        let zst = dir.path().join(format!("{ROLLOUT}.jsonl.zst"));
        write_lines(&live, &head);
        let body = std::fs::read(&live).unwrap();
        std::fs::write(&zst, zstd::encode_all(&body[..], 3).unwrap()).unwrap();

        // The archive is parsed once: the record is counted at EOF.
        let archived = CodexParser.parse(&zst, None).unwrap();
        assert_eq!(keys(&archived), ["s1:rec:r1"]);
        assert_eq!(archived.events[0].tokens, tb(600, 50, 0, 0));
        assert_eq!(archived.events[0].model, "gpt-5");

        // The live copy may still grow: nothing yet, the record is carried.
        let first = CodexParser.parse(&live, None).unwrap();
        assert!(first.events.is_empty());

        // Its token_count arrives later, under the record's key: one row.
        let mut lines = head.to_vec();
        lines.push(token_count(
            3,
            Some(usage(600, 0, 50, 0)),
            Some(usage(600, 0, 50, 0)),
        ));
        write_lines(&live, &lines);
        let second = CodexParser.parse(&live, Some(&first.resume)).unwrap();
        assert_eq!(keys(&second), ["s1:rec:r1"]);
        let full = CodexParser.parse(&live, None).unwrap();
        assert_eq!(full.events, second.events);

        let mut rows = HashMap::new();
        merge_into(&mut rows, &archived.events);
        merge_into(&mut rows, &second.events);
        merge_into(&mut rows, &full.events);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows["s1:rec:r1"], tb(600, 50, 0, 0));
    }

    #[test]
    fn live_record_pending_at_eof_survives_resume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{ROLLOUT}.jsonl"));
        let head = vec![
            meta("s1", ""),
            turn_context("t1", "gpt-5"),
            record(2, "t1", "r1", 600, 50),
        ];
        write_lines(&path, &head);
        let first = CodexParser.parse(&path, None).unwrap();
        assert!(first.events.is_empty());

        // A new turn starts without r1's token_count: r1 is counted alone,
        // from the state carried in `Resume.state`.
        let mut lines = head.clone();
        lines.extend([task_started(5, "t2"), turn_context("t2", "gpt-5")]);
        write_lines(&path, &lines);
        let second = CodexParser.parse(&path, Some(&first.resume)).unwrap();
        assert_eq!(keys(&second), ["s1:rec:r1"]);
        assert_eq!(second.events[0].tokens, tb(600, 50, 0, 0));
        assert_eq!(
            second.events[0].ts_ms,
            parse_rfc3339_ms("2026-11-03T11:00:02Z").unwrap()
        );

        // A late token_count for r1 is recognized as already counted.
        lines.push(token_count(
            6,
            Some(usage(600, 0, 50, 0)),
            Some(usage(600, 0, 50, 0)),
        ));
        write_lines(&path, &lines);
        let third = CodexParser.parse(&path, Some(&second.resume)).unwrap();
        assert!(third.events.is_empty());

        // And a single pass agrees.
        let full = CodexParser.parse(&path, None).unwrap();
        assert_eq!(full.events, second.events);
    }

    #[test]
    fn stale_resume_state_reparses_from_the_start() {
        let full = CodexParser.parse(&live_fixture(), None).unwrap();
        let content = std::fs::read(live_fixture()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{ROLLOUT}.jsonl"));
        std::fs::write(&path, &content).unwrap();
        let half = content.len() as u64 / 2;
        let half = content[..half as usize]
            .iter()
            .rposition(|&b| b == b'\n')
            .unwrap() as u64
            + 1;
        let good = CodexParser.parse(&path, None).unwrap().resume.state;
        let unversioned = br#"{"session_id":"x","usage_ordinal":3}"#.to_vec();
        let future = String::from_utf8(good.clone())
            .unwrap()
            .replacen(&format!(r#""v":{STATE_VERSION}"#), r#""v":999"#, 1)
            .into_bytes();
        for state in [Vec::new(), b"not json".to_vec(), unversioned, future] {
            let resume = Resume {
                byte_offset: half,
                state,
            };
            let out = CodexParser.parse(&path, Some(&resume)).unwrap();
            assert_eq!(out.events, full.events);
            assert_eq!(out.resume.byte_offset, content.len() as u64);
        }
        assert!(decode_state(&good).is_some());
    }

    #[test]
    fn cache_write_beyond_uncached_input_does_not_underflow() {
        let t = Totals {
            input: 100,
            output: 10,
            cached: 90,
            reasoning: 20,
            cache_write: 500,
        };
        assert_eq!(
            t.tokens(),
            TokenBreakdown {
                input: 10,
                output: 0,
                reasoning: 10,
                cache_read: 90,
                cache_write_5m: 500,
                cache_write_1h: 0,
            }
        );
    }

    #[test]
    fn records_from_other_threads_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-x.jsonl");
        write_lines(
            &path,
            &[
                meta("s1", ""),
                turn_context("t1", "gpt-5"),
                r#"{"timestamp":"2026-11-03T11:00:02.000Z","type":"token_usage_record","payload":{"thread_id":"other","turn_id":"t1","response_id":"r1","usage":{"input_tokens":5,"output_tokens":5}}}"#.into(),
                r#"{"timestamp":"2026-11-03T11:00:03.000Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"t1"}}"#.into(),
            ],
        );
        assert!(CodexParser.parse(&path, None).unwrap().events.is_empty());
    }

    #[test]
    fn absurd_counts_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-x.jsonl");
        write_lines(
            &path,
            &[
                meta("s1", ""),
                turn_context("t1", "gpt-5"),
                token_count(2, Some(usage(100, 0, 10, 0)), Some(usage(100, 0, 10, 0))),
                // A saturated float in `last`: the whole snapshot is dropped.
                token_count(
                    3,
                    Some(usage(200, 0, 20, 0)),
                    Some(r#"{"input_tokens":1e300,"output_tokens":10}"#.into()),
                ),
                r#"{"timestamp":"2026-11-03T11:00:04.000Z","type":"token_usage_record","payload":{"turn_id":"t1","response_id":"r9","usage":{"input_tokens":18446744073709551615,"output_tokens":1}}}"#.into(),
                token_count(5, Some(usage(300, 0, 30, 0)), Some(usage(100, 0, 10, 0))),
            ],
        );
        let out = CodexParser.parse(&path, None).unwrap();
        assert_eq!(out.skipped, 2);
        let t: Vec<_> = out.events.iter().map(|e| e.tokens).collect();
        assert_eq!(t, [tb(100, 10, 0, 0), tb(100, 10, 0, 0)]);
    }

    #[test]
    fn corrupt_zst_is_a_format_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-x.jsonl.zst");
        std::fs::write(&path, b"not zstd").unwrap();
        assert!(matches!(
            CodexParser.parse(&path, None),
            Err(ParseError::Format { .. })
        ));
    }

    /// `cargo test -p agentbar-core real_codex_summary -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_codex_summary() {
        let parser = CodexParser;
        let env = Env::from_process();
        let mut events = Vec::new();
        let (mut files, mut skipped, mut errors) = (0, 0, 0);
        for root in parser.roots(&env) {
            for f in parser.discover_files(&root) {
                files += 1;
                match parser.parse(&f, None) {
                    Ok(out) => {
                        skipped += out.skipped;
                        events.extend(out.events);
                    }
                    Err(_) => errors += 1,
                }
            }
        }
        let all = crate::sources::util::store_merge(&events);
        println!(
            "files={files} errors={errors} skipped={skipped} events={}",
            all.len()
        );
        crate::sources::util::print_monthly(all.values());
    }
}
