//! Codex rollout parser.
//!
//! Ported from tokscale (MIT): `crates/tokscale-core/src/sessions/codex.rs`
//! (token_count accounting, the out-of-order snapshot heuristic, fork-replay
//! skipping, `token_usage_record` settlement, dedup identities) and the Codex
//! root in `clients.rs`. Agent bucketing, service tiers, OpenClaw ownership,
//! headless `codex exec` JSON and turn/duration bookkeeping are not ported.
//!
//! Layout: `$CODEX_HOME/{sessions/YYYY/MM/DD,archived_sessions}/rollout-*.jsonl`
//! and their `.jsonl.zst` archives. A rollout starts with `session_meta`
//! (thread id, cwd); `turn_context` lines name the model; `event_msg` /
//! `token_count` lines carry `info.last_token_usage` (the per-call increment)
//! and `info.total_token_usage` (cumulative, used only for identity and
//! ordering). The same rollout can exist both live and archived, so keys are
//! derived from the thread id and cumulative totals, never from the path.

use super::util::{
    contains, counts_plausible, dedup_paths, file_name_ends_with, for_each_line, io_err,
    json_count, mtime_ms, open_at, parse_rfc3339_ms, walk_files,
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

    fn parser_version(&self) -> u32 {
        1
    }

    fn roots(&self, env: &Env) -> Vec<PathBuf> {
        let home = env
            .var("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| env.home.join(".codex"));
        dedup_paths(vec![home.join("sessions"), home.join("archived_sessions")])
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
            return Ok(p.finish(0));
        }
        let start = match resume {
            Some(r) => {
                if !r.state.is_empty() {
                    // Unreadable carry state (e.g. from an older build): the
                    // engine re-parses fully when parser_version changes, so
                    // a fresh state here only loses the session context.
                    p.state = serde_json::from_slice(&r.state).unwrap_or_default();
                }
                r.byte_offset
            }
            None => 0,
        };
        let reader = open_at(path, start)?;
        let end =
            for_each_line(reader, start, false, |l| p.line(l)).map_err(|e| io_err(path, e))?;
        Ok(p.finish(end))
    }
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

    /// SPEC §3.2: `input` excludes cached input; reasoning is a subset of
    /// output and is split out of it.
    fn tokens(self) -> TokenBreakdown {
        let cached = self.cached.min(self.input);
        let reasoning = self.reasoning.min(self.output);
        TokenBreakdown {
            input: self.input - cached,
            output: self.output - reasoning,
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

    // `token_usage_record` settlement.
    pending_record: Option<PendingRecord>,
    settled_records: VecDeque<Totals>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PendingRecord {
    usage: Totals,
    ts_ms: Option<i64>,
    turn_id: Option<String>,
    response_id: Option<String>,
    model: Option<String>,
    after_compacted: bool,
}

const SETTLED_RECORD_LIMIT: usize = 16;

impl State {
    /// Identity shared by sibling fork replays: the fork parent, else the
    /// thread itself.
    fn dedup_scope<'a>(&'a self, fallback: &'a str) -> &'a str {
        self.forked_from_id
            .as_deref()
            .or(self.session_id.as_deref())
            .unwrap_or(fallback)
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
        st.fork_inherited_baseline = None;
        st.fork_inherited_reported_total = None;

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

        if st
            .pending_record
            .as_ref()
            .is_some_and(|r| r.usage.reports_same_response(usage))
        {
            st.pending_record = None;
        } else if st.take_settled(usage) {
            // Late report of a record already counted on its own.
            return;
        } else if st
            .pending_record
            .as_ref()
            .is_some_and(|r| r.after_compacted)
        {
            self.emit_pending_record();
        } else {
            // Outside compaction the next report confirms the record by order.
            self.state.pending_record = None;
        }
        self.state.turn_id_announced_by_task_started = false;

        let scope = self.state.dedup_scope(&self.path_session).to_string();
        let key = match (total, ts) {
            (Some(t), _) => format!("{scope}:{}", t.fingerprint()),
            (None, Some(ts)) => format!("{scope}:ts{ts}:{}", usage.fingerprint()),
            (None, None) => format!("{scope}:n{ordinal}:{}", usage.fingerprint()),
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
        let scope = self.state.dedup_scope(&self.path_session).to_string();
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
                model: d.model.unwrap_or_else(|| "unknown".to_string()),
                session_id: st.session_id.clone().or(Some(self.path_session.clone())),
                cwd: st.cwd.clone(),
                tokens: d.tokens,
            })
            .collect();
        ParseOutput {
            events,
            resume: Resume {
                byte_offset: end,
                state: serde_json::to_vec(&self.state).unwrap_or_default(),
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
                // resp_2's record is confirmed by its token_count: once.
                format!("{SID}:7000:600:3500:150"),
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
        for cut in (1..content.len()).step_by(97) {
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
    fn fork_replay_is_skipped_and_scoped_to_parent() {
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
        assert_eq!(keys(&out), [format!("{parent}:1500:20:0:0")]);
        assert_eq!(out.events[0].tokens, tb(500, 10, 0, 0));
        assert_eq!(out.events[0].model, "gpt-5.1");
        assert_eq!(out.events[0].session_id.as_deref(), Some(child));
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
        let mut all: HashMap<String, UsageEvent> = HashMap::new();
        let (mut files, mut skipped, mut errors) = (0, 0, 0);
        for root in parser.roots(&env) {
            for f in parser.discover_files(&root) {
                files += 1;
                match parser.parse(&f, None) {
                    Ok(out) => {
                        skipped += out.skipped;
                        for e in out.events {
                            all.entry(e.dedup_key.clone())
                                .and_modify(|x| {
                                    x.tokens = x.tokens.merge_max(&e.tokens);
                                    x.ts_ms = x.ts_ms.min(e.ts_ms);
                                })
                                .or_insert(e);
                        }
                    }
                    Err(_) => errors += 1,
                }
            }
        }
        println!(
            "files={files} errors={errors} skipped={skipped} events={}",
            all.len()
        );
        crate::sources::util::print_monthly(all.values());
    }
}
