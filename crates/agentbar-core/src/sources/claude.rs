//! Claude Code transcript parser.
//!
//! Ported from tokscale (MIT): `crates/tokscale-core/src/sessions/claudecode.rs`
//! (record selection, `message.id:requestId` dedup, streaming-duplicate merge,
//! `<synthetic>` skipping, advisor iterations), `sessions/utils.rs`
//! (`AnthropicUsage`) and `claude_desktop/mod.rs` (Desktop transcript roots).
//!
//! Layout: `<root>/<encoded-project>/<session>.jsonl`, plus subagent sidechain
//! files below the project dir. Every line is one JSON record; usage lives on
//! `type == "assistant"` records under `message.usage`. Streaming writes the
//! same `message.id`/`requestId` several times with growing counts, and
//! resumed sessions copy earlier history into new files, so the dedup key is
//! global and duplicates are merged with a per-field max.

use super::util::{
    canonical_roots, contains, counts_plausible, env_dir, file_name_ends_with, for_each_line,
    io_err, json_count, mtime_ms, open_at, parse_rfc3339_ms, walk_files,
};
use crate::model::{SourceKind, TokenBreakdown, UsageEvent};
use crate::parser::{Env, FileKind, ParseError, ParseOutput, Resume, SourceParser};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub struct ClaudeParser;

impl SourceParser for ClaudeParser {
    fn kind(&self) -> SourceKind {
        SourceKind::Claude
    }

    /// 2: duplicates merged with the store's split-aware rule, absurd counts
    /// skipped.
    fn parser_version(&self) -> u32 {
        2
    }

    fn roots(&self, env: &Env) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        // Like ccusage/Claude Code, CLAUDE_CONFIG_DIR may list several dirs.
        if let Some(dirs) = env.var("CLAUDE_CONFIG_DIR") {
            roots.extend(
                dirs.split(',')
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .map(|d| env_dir(&env.home, d).join("projects")),
            );
        }
        roots.push(env.home.join(".claude/projects"));
        roots.push(env.home.join(".config/claude/projects"));
        roots.extend(desktop_roots(&env.home));
        canonical_roots(roots)
    }

    fn discover_files(&self, root: &Path) -> Vec<PathBuf> {
        walk_files(root, |p| file_name_ends_with(p, ".jsonl"))
    }

    fn file_kind(&self, _path: &Path) -> FileKind {
        FileKind::AppendOnly
    }

    fn parse(&self, path: &Path, resume: Option<&Resume>) -> Result<ParseOutput, ParseError> {
        let start = resume.map_or(0, |r| r.byte_offset);
        let reader = open_at(path, start)?;
        let mut state = FileState::new(path);
        let end = for_each_line(reader, start, false, |line| state.line(line))
            .map_err(|e| io_err(path, e))?;
        Ok(ParseOutput {
            events: state.finish(),
            resume: Resume {
                byte_offset: end,
                state: Vec::new(),
            },
            skipped: state.skipped,
        })
    }
}

/// Claude Desktop keeps Claude Code transcripts for its local agent modes in
/// `<app>/{local-agent-mode-sessions,claude-code-sessions}/**/.claude/projects`.
fn desktop_roots(home: &Path) -> Vec<PathBuf> {
    let app = home.join("Library/Application Support/Claude");
    let mut roots = Vec::new();
    for name in ["local-agent-mode-sessions", "claude-code-sessions"] {
        let mut walk = walkdir::WalkDir::new(app.join(name))
            .follow_links(false)
            .into_iter();
        while let Some(entry) = walk.next() {
            let Ok(entry) = entry else { continue };
            if entry.file_type().is_dir() && entry.file_name() == ".claude" {
                roots.push(entry.path().join("projects"));
                walk.skip_current_dir();
            }
        }
    }
    roots.sort();
    roots
}

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    ty: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    cwd: Option<String>,
    uuid: Option<String>,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Value>,
}

/// One record's Anthropic usage block.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Usage {
    input: u64,
    output: u64,
    cache_read: u64,
    /// `cache_creation_input_tokens` (5m + 1h).
    cache_write: u64,
    cache_write_1h: u64,
}

impl Usage {
    fn from_json(u: &Value) -> Usage {
        let creation = u.get("cache_creation");
        let w1h = json_count(creation.and_then(|c| c.get("ephemeral_1h_input_tokens")));
        let w5m = json_count(creation.and_then(|c| c.get("ephemeral_5m_input_tokens")));
        let total = json_count(u.get("cache_creation_input_tokens"));
        let split_sum = w5m.unwrap_or(0).saturating_add(w1h.unwrap_or(0));
        Usage {
            input: json_count(u.get("input_tokens")).unwrap_or(0),
            output: json_count(u.get("output_tokens")).unwrap_or(0),
            cache_read: json_count(u.get("cache_read_input_tokens")).unwrap_or(0),
            // The split is part of the total. A partial record can carry the
            // split before (or without) the total, so the total is never
            // taken below the split's sum: that keeps the 1h bucket for a
            // later duplicate that reports only the total.
            cache_write: total.unwrap_or(0).max(split_sum),
            cache_write_1h: w1h.unwrap_or(0),
        }
    }

    /// No counter is beyond [`super::util::MAX_TOKEN_COUNT`].
    fn plausible(&self) -> bool {
        counts_plausible(&[
            self.input,
            self.output,
            self.cache_read,
            self.cache_write,
            self.cache_write_1h,
        ])
    }

    fn tokens(&self) -> TokenBreakdown {
        let w1h = self.cache_write_1h.min(self.cache_write);
        TokenBreakdown {
            input: self.input,
            output: self.output,
            reasoning: 0,
            cache_read: self.cache_read,
            cache_write_5m: self.cache_write - w1h,
            cache_write_1h: w1h,
        }
    }
}

/// Merge two records of the same call with exactly the store's rule for
/// duplicate rows: per-field max, except cache writes, which are split-aware
/// (`total = max(totals)`, `1h = max(1h)`, `5m = total - 1h`).
///
/// Using the store's rule here (rather than tokscale's
/// `merge_claude_duplicate`) makes the result independent of where a stream
/// is split between parses: merging records in one pass, or merging the
/// rows of several resumed parses in the store, gives the same row. The rule
/// is associative and commutative.
///
/// Unlike tokscale, `input` is a plain max even when only one record reports
/// the prompt-cache split (tokscale lets the split-reporting side win). The
/// store can't apply that rule across parses, and real transcripts never mix
/// split and non-split records for one call.
fn merge_duplicate(a: &TokenBreakdown, b: &TokenBreakdown) -> TokenBreakdown {
    let total = |t: &TokenBreakdown| t.cache_write_5m.saturating_add(t.cache_write_1h);
    let w_total = total(a).max(total(b));
    let w1h = a.cache_write_1h.max(b.cache_write_1h);
    TokenBreakdown {
        input: a.input.max(b.input),
        output: a.output.max(b.output),
        reasoning: a.reasoning.max(b.reasoning),
        cache_read: a.cache_read.max(b.cache_read),
        cache_write_5m: w_total.saturating_sub(w1h),
        cache_write_1h: w1h,
    }
}

struct Pending {
    key: String,
    ts_ms: i64,
    model: String,
    session_id: Option<String>,
    cwd: Option<String>,
    tokens: TokenBreakdown,
}

struct FileState {
    fallback_session: Option<String>,
    fallback_ts: Option<i64>,
    path: PathBuf,
    pending: Vec<Pending>,
    index: HashMap<String, usize>,
    skipped: u64,
}

impl FileState {
    fn new(path: &Path) -> FileState {
        FileState {
            fallback_session: path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string),
            fallback_ts: None,
            path: path.to_path_buf(),
            pending: Vec::new(),
            index: HashMap::new(),
            skipped: 0,
        }
    }

    fn line(&mut self, raw: &[u8]) {
        // Cheap pre-filter: most lines are user/tool/meta records.
        if !contains(raw, b"\"assistant\"") || !contains(raw, b"\"usage\"") {
            return;
        }
        let Ok(line) = serde_json::from_slice::<Line>(raw) else {
            self.skipped += 1;
            return;
        };
        if line.ty.as_deref() != Some("assistant") {
            return;
        }
        let Some(message) = line.message else { return };
        if message
            .model
            .as_deref()
            .is_some_and(is_synthetic_placeholder)
        {
            return;
        }
        let Some(usage_json) = message.usage.as_ref().filter(|u| u.is_object()) else {
            return;
        };
        let usage = Usage::from_json(usage_json);
        if !usage.plausible() {
            self.skipped += 1;
            return;
        }
        let ts = line.timestamp.as_deref().and_then(parse_rfc3339_ms);

        let key = match (&message.id, &line.request_id) {
            (Some(id), Some(req)) => format!("{id}:{req}"),
            (Some(id), None) => format!("message:{id}"),
            // tokscale leaves these un-deduplicated; we need a stable key, and
            // the entry uuid survives resume copies.
            _ => match (&line.uuid, &line.session_id, &line.timestamp) {
                (Some(uuid), _, _) => format!("uuid:{uuid}"),
                (None, Some(s), Some(t)) => format!("line:{s}:{t}"),
                _ => {
                    self.skipped += 1;
                    return;
                }
            },
        };

        let parent = if let Some(&i) = self.index.get(&key) {
            let p = &mut self.pending[i];
            p.tokens = merge_duplicate(&p.tokens, &usage.tokens());
            if let Some(ts) = ts {
                p.ts_ms = p.ts_ms.min(ts);
            }
            i
        } else {
            // A new record must name its model; a later duplicate may not.
            let Some(model) = message.model.clone().filter(|m| !m.trim().is_empty()) else {
                return;
            };
            let ts_ms = match ts {
                Some(ts) => ts,
                None => *self.fallback_ts.get_or_insert_with(|| mtime_ms(&self.path)),
            };
            self.index.insert(key.clone(), self.pending.len());
            self.pending.push(Pending {
                key: key.clone(),
                ts_ms,
                model,
                session_id: line.session_id.clone().or(self.fallback_session.clone()),
                cwd: line.cwd.clone(),
                tokens: usage.tokens(),
            });
            self.pending.len() - 1
        };

        // Server-side advisor calls billed inside this response.
        if let Some(iterations) = usage_json.get("iterations").and_then(Value::as_array) {
            for (n, it) in iterations.iter().enumerate() {
                if it.get("type").and_then(Value::as_str) != Some("advisor_message") {
                    continue;
                }
                let Some(model) = it.get("model").and_then(Value::as_str) else {
                    continue;
                };
                if model.trim().is_empty() || is_synthetic_placeholder(model) {
                    continue;
                }
                let adv_usage = Usage::from_json(it);
                if !adv_usage.plausible() {
                    self.skipped += 1;
                    continue;
                }
                let adv_key = format!("{key}:advisor:{n}");
                if let Some(&i) = self.index.get(&adv_key) {
                    let p = &mut self.pending[i];
                    p.tokens = merge_duplicate(&p.tokens, &adv_usage.tokens());
                    continue;
                }
                let p = &self.pending[parent];
                let adv = Pending {
                    key: adv_key.clone(),
                    ts_ms: p.ts_ms,
                    model: model.to_string(),
                    session_id: p.session_id.clone(),
                    cwd: p.cwd.clone(),
                    tokens: adv_usage.tokens(),
                };
                self.index.insert(adv_key, self.pending.len());
                self.pending.push(adv);
            }
        }
    }

    fn finish(&mut self) -> Vec<UsageEvent> {
        self.pending
            .drain(..)
            .map(|p| UsageEvent {
                source: SourceKind::Claude,
                dedup_key: p.key,
                ts_ms: p.ts_ms,
                model: p.model,
                session_id: p.session_id,
                cwd: p.cwd,
                tokens: p.tokens,
            })
            .filter(|e| !e.tokens.is_zero())
            .collect()
    }
}

fn is_synthetic_placeholder(model: &str) -> bool {
    model.trim().eq_ignore_ascii_case("<synthetic>")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fixture_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/claude")
    }

    fn parse_all(path: &Path) -> ParseOutput {
        ClaudeParser.parse(path, None).unwrap()
    }

    fn by_key(events: &[UsageEvent]) -> HashMap<&str, &UsageEvent> {
        events.iter().map(|e| (e.dedup_key.as_str(), e)).collect()
    }

    #[test]
    fn roots_honor_env_and_desktop() {
        let tmp = tempfile::tempdir().unwrap();
        // Roots come back canonical (on macOS the temp dir is a symlink).
        let home = std::fs::canonicalize(tmp.path()).unwrap();
        let desk = home.join(
            "Library/Application Support/Claude/local-agent-mode-sessions/acct/org/sess/.claude",
        );
        std::fs::create_dir_all(desk.join("projects")).unwrap();
        let env = Env {
            home: tmp.path().to_path_buf(),
            vars: [("CLAUDE_CONFIG_DIR".to_string(), "/a, /b ,".to_string())].into(),
            ..Default::default()
        };
        let roots = ClaudeParser.roots(&env);
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/a/projects"),
                PathBuf::from("/b/projects"),
                home.join(".claude/projects"),
                home.join(".config/claude/projects"),
                desk.join("projects"),
            ]
        );
    }

    #[test]
    fn config_dir_spelled_like_the_default_is_walked_once() {
        let tmp = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(home.join(".claude/projects")).unwrap();
        for dir in [
            "~/.claude/",
            "~/.claude",
            &format!("{}/.claude//", home.display()),
        ] {
            let env = Env {
                home: tmp.path().to_path_buf(),
                vars: [("CLAUDE_CONFIG_DIR".to_string(), dir.to_string())].into(),
                ..Default::default()
            };
            let roots = ClaudeParser.roots(&env);
            assert_eq!(
                roots,
                [
                    home.join(".claude/projects"),
                    home.join(".config/claude/projects")
                ],
                "CLAUDE_CONFIG_DIR={dir}"
            );
        }
    }

    #[test]
    fn discovers_nested_jsonl_only() {
        let files = ClaudeParser.discover_files(&fixture_root().join("projects"));
        let mut names: Vec<_> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "agent-a1b2c3.jsonl",
                "session-a.jsonl",
                "session-b-resumed.jsonl"
            ]
        );
    }

    #[test]
    fn maps_tokens_and_merges_streaming_duplicates() {
        let path = fixture_root().join("projects/-synthetic-project/session-a.jsonl");
        let out = parse_all(&path);
        let ev = by_key(&out.events);

        // Streaming duplicate: partial output first, final counts later.
        let e = ev["msg_01:req_01"];
        assert_eq!(e.model, "claude-opus-4-5-20251101");
        assert_eq!(
            e.session_id.as_deref(),
            Some("00000000-0000-4000-8000-00000000000a")
        );
        assert_eq!(e.cwd.as_deref(), Some("/synthetic/project"));
        assert_eq!(
            e.ts_ms,
            parse_rfc3339_ms("2026-11-01T10:00:01.000Z").unwrap()
        );
        assert_eq!(
            e.tokens,
            TokenBreakdown {
                input: 3,
                output: 120,
                reasoning: 0,
                cache_read: 1000,
                cache_write_5m: 200,
                cache_write_1h: 300,
            }
        );

        // Only the total present → 5m.
        let e = ev["msg_02:req_02"];
        assert_eq!(e.tokens.cache_write_5m, 400);
        assert_eq!(e.tokens.cache_write_1h, 0);

        // Thinking tokens are informational (already inside output_tokens).
        assert_eq!(ev["msg_03:req_03"].tokens.output, 50);
        assert_eq!(ev["msg_03:req_03"].tokens.reasoning, 0);

        // Missing requestId → tokscale's `message:` key.
        assert!(ev.contains_key("message:msg_04"));

        // Advisor iteration becomes its own event.
        let adv = ev["msg_03:req_03:advisor:1"];
        assert_eq!(adv.model, "claude-opus-4-6");
        assert_eq!(adv.tokens.input, 70);
        assert_eq!(adv.tokens.output, 8);

        // <synthetic>, user lines and the malformed line yield nothing.
        assert!(!out.events.iter().any(|e| e.model.contains("synthetic")));
        assert_eq!(out.events.len(), 5);
        assert_eq!(out.skipped, 1);
    }

    #[test]
    fn resumed_copy_and_sidechain_share_global_keys() {
        let root = fixture_root().join("projects/-synthetic-project");
        let a = parse_all(&root.join("session-a.jsonl"));
        let b = parse_all(&root.join("session-b-resumed.jsonl"));
        let a_keys = by_key(&a.events);
        let b_keys = by_key(&b.events);
        // The copied history in b reuses a's key with the final counts.
        assert_eq!(
            b_keys["msg_01:req_01"].tokens,
            a_keys["msg_01:req_01"].tokens
        );
        assert!(b_keys.contains_key("msg_10:req_10"));

        let side = parse_all(&root.join("session-a/subagents/agent-a1b2c3.jsonl"));
        assert_eq!(side.events.len(), 1);
        assert_eq!(
            side.events[0].session_id.as_deref(),
            Some("00000000-0000-4000-8000-00000000000a")
        );
        assert_eq!(side.events[0].model, "claude-haiku-4-5");
    }

    #[test]
    fn resume_continues_from_offset_and_skips_partial_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let line = |id: &str, out: u64| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-11-01T10:00:00Z","sessionId":"s","requestId":"r{id}","message":{{"id":"m{id}","model":"claude-sonnet-4-5","usage":{{"input_tokens":1,"output_tokens":{out}}}}}}}"#
            )
        };
        let mut f = std::fs::File::create(&path).unwrap();
        write!(f, "{}\n{}", line("1", 5), &line("2", 6)[..40]).unwrap();
        f.flush().unwrap();

        let first = ClaudeParser.parse(&path, None).unwrap();
        assert_eq!(first.events.len(), 1);
        let first_line_len = line("1", 5).len() as u64 + 1;
        assert_eq!(first.resume.byte_offset, first_line_len);

        // Finish the partial line and append another.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        write!(f, "{}\n{}\n", &line("2", 6)[40..], line("3", 7)).unwrap();
        f.flush().unwrap();

        let second = ClaudeParser.parse(&path, Some(&first.resume)).unwrap();
        let keys: Vec<_> = second.events.iter().map(|e| e.dedup_key.as_str()).collect();
        assert_eq!(keys, ["m2:r2", "m3:r3"]);
        assert_eq!(
            second.resume.byte_offset,
            std::fs::metadata(&path).unwrap().len()
        );
    }

    /// Streaming duplicates in every shape the merge has to handle: the
    /// cache split before the total, the total before the split, an earlier
    /// timestamp on a later line, advisor iterations growing, a stale resumed
    /// copy with lower counts, and a call whose records disagree on whether
    /// they report the prompt-cache split.
    const STREAM: &[&str] = &[
        r#"{"type":"user","timestamp":"2026-11-01T10:00:00Z","sessionId":"s","message":{"content":"[scrubbed]"}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-01T10:00:02Z","sessionId":"s","requestId":"ra","message":{"id":"ma","model":"claude-opus-4-5","usage":{"input_tokens":3,"cache_creation_input_tokens":500,"cache_read_input_tokens":1000,"output_tokens":1}}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-01T10:00:01Z","sessionId":"s","requestId":"ra","message":{"id":"ma","model":"claude-opus-4-5","usage":{"input_tokens":3,"cache_creation":{"ephemeral_5m_input_tokens":200,"ephemeral_1h_input_tokens":300},"output_tokens":40}}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-01T10:00:04Z","sessionId":"s","requestId":"rb","message":{"id":"mb","model":"claude-haiku-4-5","usage":{"input_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":2}}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-01T10:00:05Z","sessionId":"s","requestId":"ra","message":{"id":"ma","model":"claude-opus-4-5","usage":{"input_tokens":3,"cache_creation_input_tokens":500,"cache_read_input_tokens":1000,"cache_creation":{"ephemeral_5m_input_tokens":200,"ephemeral_1h_input_tokens":300},"output_tokens":90}}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-01T10:00:06Z","sessionId":"s","requestId":"rb","message":{"id":"mb","model":"claude-haiku-4-5","usage":{"input_tokens":5,"cache_creation_input_tokens":700,"cache_read_input_tokens":0,"output_tokens":20}}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-01T10:00:07Z","sessionId":"s","requestId":"rc","message":{"id":"mc","model":"claude-opus-4-5","usage":{"input_tokens":2,"cache_read_input_tokens":50,"output_tokens":3,"iterations":[{"type":"advisor_message","model":"claude-opus-4-6","input_tokens":70,"output_tokens":1,"cache_creation":{"ephemeral_1h_input_tokens":40}}]}}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-01T10:00:08Z","sessionId":"s","requestId":"rc","message":{"id":"mc","model":"claude-opus-4-5","usage":{"input_tokens":2,"cache_read_input_tokens":50,"output_tokens":30,"iterations":[{"type":"advisor_message","model":"claude-opus-4-6","input_tokens":70,"output_tokens":8,"cache_creation_input_tokens":100}]}}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-01T10:00:09Z","sessionId":"s","requestId":"rd","message":{"id":"md","model":"claude-sonnet-4-5","usage":{"input_tokens":50,"output_tokens":4}}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-01T10:00:10Z","sessionId":"s","requestId":"rd","message":{"id":"md","model":"claude-sonnet-4-5","usage":{"input_tokens":10,"cache_read_input_tokens":40,"output_tokens":6}}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-01T10:00:11Z","sessionId":"s","requestId":"ra","message":{"id":"ma","model":"claude-opus-4-5","usage":{"input_tokens":3,"cache_creation_input_tokens":500,"output_tokens":5}}}"#,
    ];

    fn write_stream(path: &Path, lines: &[&str]) {
        let mut body = String::new();
        for l in lines {
            body.push_str(l);
            body.push('\n');
        }
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn merge_matches_the_store_rule_at_every_split_point() {
        use crate::sources::util::store_merge;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        write_stream(&path, STREAM);
        let single = parse_all(&path);
        let single_rows = store_merge(&single.events);
        // One pass already yields one event per key.
        assert_eq!(single_rows.len(), single.events.len());

        for k in 0..=STREAM.len() {
            // Two passes: [0..k], then [k..] resumed from the first.
            write_stream(&path, &STREAM[..k]);
            let first = parse_all(&path);
            write_stream(&path, STREAM);
            let second = ClaudeParser.parse(&path, Some(&first.resume)).unwrap();
            let rows = store_merge(first.events.iter().chain(&second.events));
            assert_eq!(rows, single_rows, "split before line {k}");

            // Same split as two separate files (a resumed session's copy).
            let other = dir.path().join("t.jsonl");
            write_stream(&other, &STREAM[k..]);
            let copy = parse_all(&other);
            let rows = store_merge(first.events.iter().chain(&copy.events));
            assert_eq!(rows.len(), single_rows.len(), "split before line {k}");
            for (key, row) in &rows {
                assert_eq!(row.tokens, single_rows[key].tokens, "{key} at {k}");
                assert_eq!(row.ts_ms, single_rows[key].ts_ms, "{key} at {k}");
            }
        }

        let ev = by_key(&single.events);
        let tb = |i, o, cr, w5, w1| TokenBreakdown {
            input: i,
            output: o,
            reasoning: 0,
            cache_read: cr,
            cache_write_5m: w5,
            cache_write_1h: w1,
        };
        // Split from one record, total from another: 1h survives.
        assert_eq!(ev["ma:ra"].tokens, tb(3, 90, 1000, 200, 300));
        assert_eq!(
            ev["ma:ra"].ts_ms,
            parse_rfc3339_ms("2026-11-01T10:00:01Z").unwrap()
        );
        assert_eq!(ev["mb:rb"].tokens, tb(5, 20, 0, 700, 0));
        assert_eq!(ev["mc:rc"].tokens, tb(2, 30, 50, 0, 0));
        assert_eq!(ev["mc:rc:advisor:0"].tokens, tb(70, 8, 0, 60, 40));
        // `input` is a plain max, like the store, even though only the
        // second record reports the cache split (tokscale would take 10).
        assert_eq!(ev["md:rd"].tokens, tb(50, 6, 40, 0, 0));
    }

    #[test]
    fn absurd_counts_are_skipped_not_saturated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"assistant","timestamp":"2026-11-01T10:00:00Z","requestId":"r1","message":{"id":"m1","model":"claude-sonnet-4-5","usage":{"input_tokens":1e300,"output_tokens":2}}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2026-11-01T10:00:00Z","requestId":"r2","message":{"id":"m2","model":"claude-sonnet-4-5","usage":{"input_tokens":1,"cache_creation":{"ephemeral_5m_input_tokens":18446744073709551615,"ephemeral_1h_input_tokens":18446744073709551615}}}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2026-11-01T10:00:00Z","requestId":"r3","message":{"id":"m3","model":"claude-sonnet-4-5","usage":{"input_tokens":1000000000000,"output_tokens":2}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let out = parse_all(&path);
        assert_eq!(out.skipped, 2);
        let keys: Vec<_> = out.events.iter().map(|e| e.dedup_key.as_str()).collect();
        assert_eq!(keys, ["m3:r3"]);
    }

    #[test]
    fn missing_ids_fall_back_to_entry_uuid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"assistant","uuid":"u-1","timestamp":"2026-11-01T10:00:00Z","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":4,"output_tokens":2}}}"#,
                "\n"
            ),
        )
        .unwrap();
        let out = parse_all(&path);
        assert_eq!(out.events[0].dedup_key, "uuid:u-1");
        assert_eq!(out.events[0].session_id.as_deref(), Some("s"));
    }

    /// Prints aggregate numbers from the real `~/.claude` logs. Run with
    /// `cargo test -p agentbar-core real_claude_summary -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_claude_summary() {
        let parser = ClaudeParser;
        let env = Env::from_process();
        let mut events = Vec::new();
        let (mut files, mut skipped) = (0, 0);
        for root in parser.roots(&env) {
            for f in parser.discover_files(&root) {
                files += 1;
                let out = parser.parse(&f, None).unwrap();
                skipped += out.skipped;
                events.extend(out.events);
            }
        }
        let all = crate::sources::util::store_merge(&events);
        println!("files={files} skipped={skipped} events={}", all.len());
        crate::sources::util::print_monthly(all.values());
    }
}
