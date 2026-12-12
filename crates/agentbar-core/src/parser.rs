//! The contract between source parsers (Stack B) and the ingest engine (Stack A).
//!
//! The engine owns file discovery bookkeeping (`file_cursor` table), change
//! detection, locking and storage. A parser only knows how to find its files
//! and turn one file into [`UsageEvent`]s.

use crate::model::{SourceKind, UsageEvent};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Process environment, injectable for tests.
#[derive(Debug, Clone, Default)]
pub struct Env {
    pub home: PathBuf,
    pub vars: HashMap<String, String>,
    /// Temporary directories; a session run under one of them counts as a
    /// throwaway workspace, not a project.
    pub temp_dirs: Vec<PathBuf>,
}

impl Env {
    pub fn from_process() -> Env {
        Env {
            home: std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default(),
            vars: std::env::vars().collect(),
            temp_dirs: default_temp_dirs(),
        }
    }

    pub fn var(&self, key: &str) -> Option<&str> {
        self.vars
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }
}

/// `/tmp`, macOS's per-user `/var/folders`, their `/private` spellings, and
/// `$TMPDIR` if it is elsewhere.
fn default_temp_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [
        "/tmp",
        "/private/tmp",
        "/var/folders",
        "/private/var/folders",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect();
    if let Some(t) = std::env::var_os("TMPDIR").map(PathBuf::from)
        && t.is_absolute()
        && t.parent().is_some()
        && !dirs.iter().any(|d| t.starts_with(d))
    {
        dirs.push(t);
    }
    dirs
}

/// How a file changes over time; drives the engine's re-parse strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// Line-oriented text that only grows (JSONL). The engine passes the last
    /// [`Resume`] back so the parser can continue from `byte_offset`. If the
    /// file shrank or its inode changed, the engine passes `None` (full parse).
    AppendOnly,
    /// Never changes once written (e.g. `.jsonl.zst` archives). Parsed once.
    Immutable,
    /// Rewritten in place (e.g. SQLite). Fully re-parsed whenever the file or
    /// any of its [`SourceParser::companion_paths`] change. `Resume` is not used.
    Rewritable,
}

/// Opaque per-file resume point, persisted by the engine in `file_cursor`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resume {
    /// Byte offset just past the last *complete* line consumed.
    /// A trailing partial line must not be consumed.
    pub byte_offset: u64,
    /// Parser-owned carry state needed to continue mid-file (e.g. Codex's
    /// current session id / model / last cumulative total). Any encoding.
    pub state: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct ParseOutput {
    pub events: Vec<UsageEvent>,
    /// Where to continue next time (ignored for non-`AppendOnly` files).
    pub resume: Resume,
    /// Count of records that looked like usage but could not be parsed.
    /// Surfaced in diagnostics; never fatal.
    pub skipped: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("io error reading {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The whole file is unreadable in its format (bad zstd frame, not a
    /// SQLite db, ...). Individual bad records should be counted in
    /// [`ParseOutput::skipped`] instead.
    #[error("cannot parse {path}: {message}")]
    Format { path: PathBuf, message: String },
}

pub trait SourceParser: Send + Sync {
    fn kind(&self) -> SourceKind;

    /// Bump when parsing behavior changes; the engine fully re-parses every
    /// file whose stored cursor has an older version.
    ///
    /// Each stored event records the version that produced it. A re-parsed
    /// event from a **newer** version *replaces* the stored row (so a fix can
    /// lower an over-counted value or correct a model), the same version
    /// merges with it, and an older version is ignored.
    ///
    /// **Key format change ⇒ needs rebuild.** Replacement works per
    /// `dedup_key`. If a change alters how `dedup_key` is built, bumping the
    /// version is not enough: rows stored under the old keys would survive
    /// next to the new ones and double-count. Such a change must also trigger
    /// [`crate::Engine::rebuild_source`] for the source.
    fn parser_version(&self) -> u32;

    /// Candidate root directories for this source, honoring env overrides
    /// (e.g. `CLAUDE_CONFIG_DIR`, `CODEX_HOME`). Roots need not exist.
    fn roots(&self, env: &Env) -> Vec<PathBuf>;

    /// All files under `root` that this parser handles. Must not follow
    /// symlinks out of `root` infinitely; ordering does not matter.
    fn discover_files(&self, root: &Path) -> Vec<PathBuf>;

    fn file_kind(&self, path: &Path) -> FileKind;

    /// Extra files whose modification should trigger a re-parse of `path`
    /// (e.g. SQLite `-wal`). Default: none.
    fn companion_paths(&self, _path: &Path) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Parse one file. `resume` is `Some` only for `AppendOnly` files that
    /// grew since the last parse. Must be read-only with respect to `path`.
    fn parse(&self, path: &Path, resume: Option<&Resume>) -> Result<ParseOutput, ParseError>;
}
