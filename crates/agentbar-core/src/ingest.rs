//! Incremental ingest.
//!
//! The [`Engine`] is the **writer**: it walks every *enabled* source's roots,
//! decides per file whether it must be parsed (and from where) using the
//! `file_cursor` table, resolves projects, and stores and prices events. It
//! also owns settings, source management and the active price table. Parsers
//! stay pure: they never touch the database.
//!
//! Queries do not go through the engine: [`Engine::reader`] hands out a
//! [`Reader`] with its own connections, so UI queries never wait behind an
//! ingest.
//!
//! Only one writer operation (ingest, rebuild, delete, price change) runs at
//! a time across processes (CLI and app share the DB): an advisory lock on
//! `<db path>.lock` is held for its duration. [`Engine::try_ingest`] returns
//! [`IngestError::Busy`] instead of waiting for it.

use crate::model::SourceKind;
use crate::parser::{Env, FileKind, ParseError, Resume, SourceParser};
use crate::pricing::Pricing;
use crate::store::{EventRecord, FileCursor, Reader, Store, StoreError};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Earliest accepted event time: 2015-01-01T00:00:00Z. Nothing this crate
/// parses predates it; anything earlier is a parse error.
pub const MIN_EVENT_TS_MS: i64 = 1_420_070_400_000;

/// How far in the future an event may be (clock skew between machines).
pub const MAX_EVENT_FUTURE_MS: i64 = 2 * 86_400_000;

/// An ingest that follows the previous one by at least this long records a
/// scan gap: Claude Code may have deleted logs that
/// AgentBar never read.
pub const SCAN_GAP_MS: i64 = 25 * 86_400_000;

/// How long after it ended a scan gap is still reported.
pub const SCAN_GAP_REPORTED_FOR_MS: i64 = 30 * 86_400_000;

/// `meta` keys of the last ingest and the last scan gap.
pub mod meta_keys {
    /// Unix ms when the last ingest finished.
    pub const LAST_INGEST: &str = "last_ingest";
    /// `"<start ms>,<end ms>"` of the most recent scan gap.
    pub const SCAN_GAP: &str = "scan_gap";
    /// [`super::PROJECT_RESOLVER_VERSION`] the stored projects were
    /// resolved with.
    pub const PROJECT_RESOLVER: &str = "project_resolver";
}

#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("cannot lock {path}: {source}")]
    Lock {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Another ingest (in this or another process) holds the lock; returned
    /// only by the non-blocking entry points such as [`Engine::try_ingest`].
    #[error("an ingest is already in progress")]
    Busy,
}

/// What went wrong with one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestIssueKind {
    /// The file could not be stat'ed or read; it is retried on the next run.
    Io,
    /// The parser rejected the whole file; it is not retried until it changes.
    Format,
}

/// A non-fatal per-file problem, reported in [`SourceIngestReport::errors`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestIssue {
    pub path: PathBuf,
    pub source: SourceKind,
    pub kind: IngestIssueKind,
    pub message: String,
}

impl std::fmt::Display for IngestIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

/// Per-source outcome of one ingest run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceIngestReport {
    pub source: Option<SourceKind>,
    /// Roots that exist on disk.
    pub roots_found: Vec<PathBuf>,
    /// Files discovered under the roots.
    pub files_seen: u64,
    /// Files handed to the parser (fully or from a resume point).
    pub files_parsed: u64,
    /// Files skipped because they were unchanged since the last run.
    pub files_unchanged: u64,
    /// Cursors dropped because their file no longer exists (events kept).
    pub files_vanished: u64,
    /// Event rows inserted or changed.
    pub events_upserted: u64,
    /// Records not stored: those the parsers could not interpret
    /// ([`crate::ParseOutput::skipped`]) plus events with an invalid
    /// timestamp (also counted in `invalid_timestamps`).
    pub records_skipped: u64,
    /// Events rejected because `ts_ms` was before [`MIN_EVENT_TS_MS`] or more
    /// than [`MAX_EVENT_FUTURE_MS`] in the future.
    pub invalid_timestamps: u64,
    /// Non-fatal per-file errors.
    pub errors: Vec<IngestIssue>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestReport {
    /// One entry per *enabled* source that has a registered parser, in
    /// [`SourceKind`] order. Disabled sources are not scanned at all.
    pub sources: Vec<SourceIngestReport>,
    /// Events whose `cost_usd` was (re)computed by the pricing pass after
    /// the run (rows are normally priced as they are committed, so this is
    /// usually 0).
    pub events_repriced: u64,
    pub started_ms: i64,
    pub finished_ms: i64,
}

impl IngestReport {
    pub fn events_upserted(&self) -> u64 {
        self.sources.iter().map(|s| s.events_upserted).sum()
    }

    pub fn errors(&self) -> impl Iterator<Item = &IngestIssue> {
        self.sources.iter().flat_map(|s| s.errors.iter())
    }
}

/// One candidate root directory of a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootStatus {
    pub path: PathBuf,
    pub exists: bool,
    /// Files the parser would handle under this root (0 if missing).
    pub file_count: u64,
}

/// What [`Engine::detected_sources`] reports for onboarding and `agentbar sources`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedSource {
    pub kind: SourceKind,
    pub display_name: String,
    pub enabled: bool,
    /// When any root was first seen on disk; `None` = never detected.
    pub detected_at: Option<i64>,
    pub roots: Vec<RootStatus>,
    pub event_count: u64,
    pub first_event_ms: Option<i64>,
    pub last_event_ms: Option<i64>,
}

impl DetectedSource {
    pub fn is_detected(&self) -> bool {
        self.roots.iter().any(|r| r.exists)
    }

    pub fn file_count(&self) -> u64 {
        self.roots.iter().map(|r| r.file_count).sum()
    }
}

/// The in-memory copy of the active price table.
struct ActivePricing {
    /// `meta.price_version` when `pricing` was loaded from the database.
    loaded_meta: Option<i64>,
    pricing: Arc<Pricing>,
}

/// The ingest **writer** (see the module docs). `Send` but not `Sync`: it
/// owns the writer connection. Share it across threads behind a `Mutex`, and
/// use [`Engine::reader`] for queries.
pub struct Engine {
    store: Store,
    parsers: Vec<Box<dyn SourceParser>>,
    env: Env,
    pricing: Mutex<ActivePricing>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("store", &self.store)
            .field("pricing", &self.pricing())
            .field(
                "parsers",
                &self.parsers.iter().map(|p| p.kind()).collect::<Vec<_>>(),
            )
            .finish()
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Whether an event timestamp is plausible at `now_ms` (see
/// [`MIN_EVENT_TS_MS`], [`MAX_EVENT_FUTURE_MS`]).
pub fn valid_event_ts(ts_ms: i64, now_ms: i64) -> bool {
    (MIN_EVENT_TS_MS..=now_ms.saturating_add(MAX_EVENT_FUTURE_MS)).contains(&ts_ms)
}

/// Stat snapshot of a file taken just before parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStat {
    size: u64,
    mtime_ns: i64,
    inode: u64,
}

fn stat(path: &Path) -> std::io::Result<FileStat> {
    let m = std::fs::metadata(path)?;
    Ok(FileStat {
        size: m.len(),
        mtime_ns: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
        inode: m.ino(),
    })
}

/// Bytes hashed at each end of the consumed prefix by [`prefix_fingerprint`].
const FINGERPRINT_WINDOW: u64 = 64;

/// Fingerprint of the first `offset` bytes of `path`: the offset itself plus
/// up to 64 bytes at the start of the file and the 64 bytes just before
/// `offset`. Cheap (two small reads) and enough to tell that an AppendOnly
/// file was truncated and rewritten in place, even if it regrew past its
/// old size.
fn prefix_fingerprint(path: &Path, offset: u64) -> std::io::Result<i64> {
    let mut f = File::open(path)?;
    let mut head = vec![0u8; offset.min(FINGERPRINT_WINDOW) as usize];
    f.read_exact(&mut head)?;
    let tail = offset.saturating_sub(FINGERPRINT_WINDOW);
    f.seek(SeekFrom::Start(tail))?;
    let mut end = vec![0u8; (offset - tail) as usize];
    f.read_exact(&mut end)?;
    let bytes = offset.to_le_bytes().into_iter().chain(head).chain(end);
    Ok((fnv1a(bytes) >> 1) as i64)
}

/// 64-bit FNV-1a: stable across processes, platforms and Rust versions
/// (unlike `std::hash`), which matters for values persisted in the DB.
pub(crate) fn fnv1a(bytes: impl IntoIterator<Item = u8>) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// The `usage_event.origin_file` value of a log: a stable hash of its
/// canonical path (or of the path as given if it cannot be resolved), as 16
/// hex digits. A hash rather than the path, so the column is fixed-size and
/// carries no path.
pub fn origin_file_hash(path: &Path) -> String {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    format!(
        "{:016x}",
        fnv1a(canonical.as_os_str().as_encoded_bytes().iter().copied())
    )
}

/// What to do with one file.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Skip,
    Full,
    Resume(Resume),
}

fn plan(
    kind: FileKind,
    version: u32,
    st: FileStat,
    companion_mtime_ns: Option<i64>,
    cursor: Option<&FileCursor>,
) -> Plan {
    let Some(c) = cursor else {
        return Plan::Full;
    };
    if c.parser_version != version {
        return Plan::Full;
    }
    let same_inode = c.inode == st.inode;
    let unchanged = same_inode && c.size == st.size && c.mtime_ns == st.mtime_ns;
    match kind {
        FileKind::Immutable => {
            if same_inode && c.size == st.size {
                Plan::Skip
            } else {
                Plan::Full
            }
        }
        FileKind::AppendOnly => {
            if unchanged {
                Plan::Skip
            } else if same_inode && st.size > c.size && st.size >= c.byte_offset {
                // The caller still checks `prefix_hash` before resuming.
                Plan::Resume(Resume {
                    byte_offset: c.byte_offset,
                    state: c.state.clone(),
                })
            } else {
                Plan::Full
            }
        }
        FileKind::Rewritable => {
            if unchanged && c.companion_mtime_ns == companion_mtime_ns {
                Plan::Skip
            } else {
                Plan::Full
            }
        }
    }
}

/// Version of [`resolve_project`]'s rules. Stored in `meta` under
/// [`meta_keys::PROJECT_RESOLVER`]; when it is behind, the next ingest
/// re-resolves the project of every locally owned row from its stored cwd.
pub const PROJECT_RESOLVER_VERSION: u32 = 3;

/// Project for Codex desktop chats, each of which gets its own folder under
/// `~/Documents/Codex/<date>/<slug>`.
pub const CODEX_CHATS_PROJECT: &str = "(Codex chats)";
/// Project for the Claude desktop app's own scratch and session folders
/// under `~/Library/Application Support/Claude/`.
pub const CLAUDE_SCRATCH_PROJECT: &str = "(Claude scratch)";
/// Project for anything under one of [`Env::temp_dirs`].
pub const TEMP_PROJECT: &str = "(temp folders)";

/// The bucket for a cwd under `home` that is a throwaway workspace rather
/// than a project: one shared project per kind, so they don't each become
/// one. Temporary directories are bucketed by the engine, from
/// [`Env::temp_dirs`].
fn bucket(p: &Path, home: &Path) -> Option<&'static str> {
    if home.as_os_str().is_empty() {
        return None;
    }
    if p.starts_with(home.join("Documents/Codex")) && p != home.join("Documents/Codex") {
        return Some(CODEX_CHATS_PROJECT);
    }
    if p.starts_with(home.join("Library/Application Support/Claude")) {
        return Some(CLAUDE_SCRATCH_PROJECT);
    }
    None
}

/// Resolve a session's working directory to its project: the repository
/// that contains it. That is the nearest ancestor (including itself) with a
/// `.git` entry, except that a linked worktree (`.git` file pointing into
/// another repository's `worktrees/`) resolves to the main repository, so
/// every worktree of a repo counts as one project. A submodule stays its own
/// project. A cwd that no longer exists (e.g. a removed worktree) resolves
/// through its nearest surviving ancestor; one outside any repo is its own
/// project. Throwaway workspaces under home (Codex chat folders, the Claude
/// app's scratch folders) resolve to a shared bucket instead, see
/// [`CODEX_CHATS_PROJECT`] and [`CLAUDE_SCRATCH_PROJECT`], even when they
/// hold a repository.
///
/// The search stops *below* `home`: `$HOME` itself is never a project root
/// (a dotfiles repo at `~/.git` would otherwise claim every directory under
/// home that is not in another repo). Pass an empty `home` to disable.
pub fn resolve_project(cwd: &str, home: &Path) -> String {
    let p = Path::new(cwd);
    if let Some(b) = bucket(p, home) {
        return b.to_string();
    }
    let in_home = !home.as_os_str().is_empty() && p.starts_with(home);
    p.ancestors()
        .take_while(|a| !in_home || (a.starts_with(home) && *a != home))
        .find(|a| a.join(".git").symlink_metadata().is_ok())
        .map(|a| {
            main_worktree(a)
                .unwrap_or_else(|| a.to_path_buf())
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| cwd.to_string())
}

/// For a linked worktree at `dir` (whose `.git` is a `gitdir: …` file into
/// `<common>/worktrees/<name>`, which holds a `commondir` file), the main
/// repository: the parent of `<common>` when that is a `.git` directory,
/// else `<common>` itself (a bare repository). `None` for anything else —
/// a normal checkout, a submodule, or unreadable metadata.
fn main_worktree(dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    if !dot_git.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
    let gitdir = normalize(&dir.join(gitdir));
    let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common = normalize(&gitdir.join(common.trim()));
    if common.file_name()? == ".git" {
        common.parent().map(Path::to_path_buf)
    } else {
        Some(common)
    }
}

/// Lexically resolve `.` and `..` (no symlinks followed), so a worktree's
/// relative `commondir` (usually `../..`) yields a clean path.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// Repositories that exist on this machine, by folder name, for
/// [`adopt_orphan`]. A name shared by two repositories maps to none.
pub(crate) struct RepoIndex {
    by_name: HashMap<String, Option<String>>,
}

impl RepoIndex {
    /// Index those of `projects` that are existing repositories (a `.git`
    /// entry, or a bare `*.git` directory), never `home` itself.
    pub(crate) fn new(projects: impl IntoIterator<Item = String>, home: &Path) -> Self {
        let mut by_name: HashMap<String, Option<String>> = HashMap::new();
        for project in projects {
            let p = Path::new(&project);
            if !p.is_absolute() || p == home || p.parent().is_none() {
                continue;
            }
            let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            let bare = name.ends_with(".git") && p.is_dir();
            if !bare && p.join(".git").symlink_metadata().is_err() {
                continue;
            }
            let name = name.strip_suffix(".git").unwrap_or(&name).to_string();
            if name.is_empty() {
                continue;
            }
            by_name
                .entry(name)
                .and_modify(|v| {
                    if v.as_deref() != Some(project.as_str()) {
                        *v = None;
                    }
                })
                .or_insert_with(|| Some(project.clone()));
        }
        Self { by_name }
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.by_name.get(name)?.as_deref()
    }
}

/// The project for a cwd that no longer exists and has no surviving
/// repository above it, such as a removed worktree kept outside its
/// repository (`~/.codex/worktrees/<id>/<repo>`,
/// `~/conductor/workspaces/<repo>/<name>`, `~/worktree/<repo>/<name>`), or
/// a repository that moved: the known repository whose folder name is the
/// shallowest component of the path (below `home`, when under it). `None`
/// when the cwd exists or no component names exactly one known repository.
pub(crate) fn adopt_orphan(cwd: &str, home: &Path, repos: &RepoIndex) -> Option<String> {
    let p = Path::new(cwd);
    if p.symlink_metadata().is_ok() {
        return None;
    }
    let rel = if !home.as_os_str().is_empty() {
        p.strip_prefix(home).unwrap_or(p)
    } else {
        p
    };
    rel.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(n) => Some(n.to_string_lossy()),
            _ => None,
        })
        .find_map(|name| repos.get(&name))
        .filter(|repo| *repo != cwd)
        .map(str::to_string)
}

/// Advisory, cross-process exclusive lock; released on drop.
pub(crate) struct IngestLock {
    _file: Option<File>,
}

impl IngestLock {
    fn acquire(db_path: Option<&Path>, wait: bool) -> Result<IngestLock, IngestError> {
        let Some(db) = db_path else {
            return Ok(IngestLock { _file: None });
        };
        let mut name = db.as_os_str().to_owned();
        name.push(".lock");
        let path = PathBuf::from(name);
        let err = |source| IngestError::Lock {
            path: path.clone(),
            source,
        };
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(err)?;
        if wait {
            file.lock().map_err(err)?;
        } else {
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Err(IngestError::Busy),
                Err(TryLockError::Error(e)) => return Err(err(e)),
            }
        }
        Ok(IngestLock { _file: Some(file) })
    }
}

/// Which sources a run covers and how.
#[derive(Debug, Clone, Copy)]
struct RunScope {
    /// Forget cursors first (full re-parse).
    full: bool,
    /// Only this source (still only if enabled).
    only: Option<SourceKind>,
}

impl Engine {
    /// Build the engine on `store`. Prices come from the database's active
    /// price table, which is seeded with the bundled snapshot on first use.
    pub fn new(
        store: Store,
        parsers: Vec<Box<dyn SourceParser>>,
        env: Env,
    ) -> Result<Engine, StoreError> {
        let pricing = store.active_pricing_or_seed(Pricing::bundled)?;
        let loaded_meta = store.active_price_version()?;
        Ok(Engine {
            store,
            parsers,
            env,
            pricing: Mutex::new(ActivePricing {
                loaded_meta,
                pricing: Arc::new(pricing),
            }),
        })
    }

    /// [`Engine::new`] with every built-in parser
    /// ([`crate::sources::all_parsers`]): the engine the CLI and the app use.
    pub fn with_builtin_parsers(store: Store, env: Env) -> Result<Engine, StoreError> {
        Engine::new(store, crate::sources::all_parsers(), env)
    }

    /// A new query handle on this engine's database; see [`Reader`].
    pub fn reader(&self) -> Result<Reader, StoreError> {
        self.store.reader()
    }

    fn active(&self) -> std::sync::MutexGuard<'_, ActivePricing> {
        self.pricing.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The price table in use (the database's active table as of the last
    /// sync).
    pub fn pricing(&self) -> Arc<Pricing> {
        self.active().pricing.clone()
    }

    /// Reload the active price table if another process replaced it.
    pub(crate) fn sync_pricing(&self) -> Result<Arc<Pricing>, StoreError> {
        let meta = self.store.active_price_version()?;
        let mut active = self.active();
        if meta.is_some() && meta != active.loaded_meta {
            if let Some(p) = self.store.active_pricing()? {
                active.pricing = Arc::new(p);
            }
            active.loaded_meta = meta;
        }
        Ok(active.pricing.clone())
    }

    /// Make `pricing` the active table for every process sharing the
    /// database (e.g. after a models.dev refresh) and recompute stored costs
    /// priced with a different table. Waits for a running ingest.
    pub fn set_pricing(&self, pricing: Pricing) -> Result<u64, IngestError> {
        let _lock = self.lock(true)?;
        self.store.set_active_pricing(&pricing)?;
        let meta = self.store.active_price_version()?;
        let pricing = Arc::new(pricing);
        *self.active() = ActivePricing {
            loaded_meta: meta,
            pricing: pricing.clone(),
        };
        Ok(self.store.reprice(&pricing)?)
    }

    /// Price every event not yet priced with the active table. Cheap when
    /// nothing changed; [`Engine::ingest`] calls it after each run.
    pub fn reprice(&self) -> Result<u64, StoreError> {
        let pricing = self.sync_pricing()?;
        self.store.reprice(&pricing)
    }

    /// The writer's store, for settings and source management. Queries
    /// should use [`Engine::reader`].
    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn env(&self) -> &Env {
        &self.env
    }

    /// Take the writer lock (see the module docs).
    pub(crate) fn lock(&self, wait: bool) -> Result<IngestLock, IngestError> {
        IngestLock::acquire(self.store.path(), wait)
    }

    /// Incremental ingest of every enabled source. Idempotent. Waits if
    /// another ingest holds the lock; see [`Engine::try_ingest`].
    pub fn ingest(&self) -> Result<IngestReport, IngestError> {
        let _lock = self.lock(true)?;
        self.run(RunScope {
            full: false,
            only: None,
        })
    }

    /// Like [`Engine::ingest`], but returns [`IngestError::Busy`] at once if
    /// another ingest (this process or another) is running, so a CLI can say
    /// "ingest in progress" instead of hanging.
    pub fn try_ingest(&self) -> Result<IngestReport, IngestError> {
        let _lock = self.lock(false)?;
        self.run(RunScope {
            full: false,
            only: None,
        })
    }

    /// Forget all file cursors of enabled sources and re-parse everything.
    /// Stored events are kept (including those whose logs are gone);
    /// re-parsed events combine with them by the store's merge rules (a
    /// newer parser version replaces, the same version merges).
    ///
    /// This cannot remove rows: if a parser changes its **dedup key format**,
    /// old rows would survive next to the re-keyed ones and double-count.
    /// Use [`Engine::rebuild_source`] for that.
    pub fn ingest_full(&self) -> Result<IngestReport, IngestError> {
        let _lock = self.lock(true)?;
        self.run(RunScope {
            full: true,
            only: None,
        })
    }

    /// Re-derive `kind`'s events from the logs currently on disk: delete the
    /// rows whose origin log still exists, forget the source's cursors and
    /// re-ingest it. The escape hatch for dedup-key format changes (see
    /// [`crate::SourceParser`]).
    ///
    /// Rows whose log is gone, and rows with no origin log (imported from the
    /// archive, or stored before origins were recorded and not re-parsed
    /// since), are kept: they cannot be re-derived. A disabled source is left untouched.
    pub fn rebuild_source(&self, kind: SourceKind) -> Result<IngestReport, IngestError> {
        let _lock = self.lock(true)?;
        if self.store.is_enabled(kind)? {
            let on_disk: HashSet<String> = self
                .discover(kind)
                .files
                .iter()
                .map(|(_, file)| origin_file_hash(file))
                .collect();
            self.store.delete_events_from_files(kind, &on_disk)?;
        }
        self.run(RunScope {
            full: true,
            only: Some(kind),
        })
    }

    /// Delete every stored event and file cursor of `kind`,
    /// holding the ingest lock so a concurrent ingest cannot interleave.
    pub fn delete_source_data(&self, kind: SourceKind) -> Result<u64, IngestError> {
        let _lock = self.lock(true)?;
        Ok(self.store.delete_source_data(kind)?)
    }

    fn kinds(&self) -> Vec<SourceKind> {
        let mut kinds: Vec<SourceKind> = self.parsers.iter().map(|p| p.kind()).collect();
        kinds.sort();
        kinds.dedup();
        kinds
    }

    /// Existing roots of `parser`, deduplicated by canonical path.
    fn existing_roots(
        &self,
        parser: &dyn SourceParser,
        seen: &mut HashSet<PathBuf>,
    ) -> Vec<PathBuf> {
        parser
            .roots(&self.env)
            .into_iter()
            .filter(|r| r.is_dir())
            .filter(|r| seen.insert(r.canonicalize().unwrap_or_else(|_| r.clone())))
            .collect()
    }

    /// The existing roots of `kind` and every log file under them
    /// (deduplicated by path, in discovery order) with the index of the
    /// parser that handles it.
    fn discover(&self, kind: SourceKind) -> Discovered {
        let mut seen_files: HashSet<PathBuf> = HashSet::new();
        let mut seen_roots: HashSet<PathBuf> = HashSet::new();
        let mut found = Discovered::default();
        for (i, parser) in self.parsers.iter().enumerate() {
            if parser.kind() != kind {
                continue;
            }
            for root in self.existing_roots(parser.as_ref(), &mut seen_roots) {
                for file in parser.discover_files(&root) {
                    if seen_files.insert(file.clone()) {
                        found.files.push((i, file));
                    }
                }
                found.roots.push(root);
            }
        }
        found
    }

    /// One run; the caller holds the ingest lock.
    fn run(&self, scope: RunScope) -> Result<IngestReport, IngestError> {
        let started_ms = now_ms();
        let pricing = self.sync_pricing()?;
        let enabled = self.store.enabled_sources()?;
        let mut ctx = FileCtx {
            pricing: &pricing,
            projects: HashMap::new(),
            now_ms: started_ms,
        };
        let mut report = IngestReport {
            started_ms,
            ..Default::default()
        };
        self.reresolve_projects(&mut ctx)?;
        for kind in self.kinds() {
            if !enabled.contains(&kind) || scope.only.is_some_and(|k| k != kind) {
                continue;
            }
            if scope.full {
                self.store.clear_cursors(kind)?;
            }
            let mut sr = SourceIngestReport {
                source: Some(kind),
                ..Default::default()
            };
            let found = self.discover(kind);
            let mut seen_files: HashSet<String> = HashSet::new();
            for (i, file) in found.files {
                let key = file.to_string_lossy().into_owned();
                seen_files.insert(key.clone());
                sr.files_seen += 1;
                self.ingest_file(self.parsers[i].as_ref(), &file, key, &mut ctx, &mut sr)?;
            }
            sr.roots_found = found.roots;
            if !sr.roots_found.is_empty() {
                self.store.mark_detected(kind, started_ms)?;
            }
            for c in self.store.cursors_for(kind)? {
                if !seen_files.contains(&c.path) && !Path::new(&c.path).exists() {
                    self.store.delete_cursor(&c.path)?;
                    sr.files_vanished += 1;
                }
            }
            report.sources.push(sr);
        }
        self.adopt_orphan_projects()?;
        report.events_repriced = self.store.reprice(&pricing)?;
        report.finished_ms = now_ms();
        self.record_scan(report.finished_ms)?;
        Ok(report)
    }

    fn ingest_file(
        &self,
        parser: &dyn SourceParser,
        file: &Path,
        key: String,
        ctx: &mut FileCtx<'_>,
        sr: &mut SourceIngestReport,
    ) -> Result<(), IngestError> {
        let issue = |kind, message: String| IngestIssue {
            path: file.to_path_buf(),
            source: parser.kind(),
            kind,
            message,
        };
        let st = match stat(file) {
            Ok(st) => st,
            Err(e) => {
                sr.errors.push(issue(IngestIssueKind::Io, e.to_string()));
                return Ok(());
            }
        };
        let kind = parser.file_kind(file);
        let companion_mtime_ns = match kind {
            FileKind::Rewritable => parser
                .companion_paths(file)
                .iter()
                .filter_map(|p| stat(p).ok())
                .map(|s| s.mtime_ns)
                .max(),
            _ => None,
        };
        let version = parser.parser_version();
        let cursor = self.store.cursor(&key)?;
        let resume = match plan(kind, version, st, companion_mtime_ns, cursor.as_ref()) {
            Plan::Skip => {
                sr.files_unchanged += 1;
                return Ok(());
            }
            Plan::Full => None,
            Plan::Resume(r) => {
                // Resume only if the consumed prefix is still the same bytes
                // (a file truncated and regrown in place keeps its inode).
                let expected = cursor.as_ref().and_then(|c| c.prefix_hash);
                let actual = prefix_fingerprint(file, r.byte_offset).ok();
                (expected.is_some() && expected == actual).then_some(r)
            }
        };
        sr.files_parsed += 1;
        let mut new_cursor = FileCursor {
            path: key,
            source: parser.kind(),
            size: st.size,
            mtime_ns: st.mtime_ns,
            inode: st.inode,
            byte_offset: 0,
            parser_version: version,
            state: Vec::new(),
            companion_mtime_ns,
            prefix_hash: None,
        };
        match parser.parse(file, resume.as_ref()) {
            Ok(out) => {
                sr.records_skipped += out.skipped;
                if kind == FileKind::AppendOnly {
                    new_cursor.byte_offset = out.resume.byte_offset;
                    new_cursor.state = out.resume.state;
                    new_cursor.prefix_hash = prefix_fingerprint(file, new_cursor.byte_offset).ok();
                }
                let origin_file = Some(origin_file_hash(file));
                let mut records = Vec::with_capacity(out.events.len());
                for event in out.events {
                    if event.source != parser.kind() {
                        continue;
                    }
                    if !valid_event_ts(event.ts_ms, ctx.now_ms) {
                        sr.records_skipped += 1;
                        sr.invalid_timestamps += 1;
                        continue;
                    }
                    let project = event.cwd.as_ref().map(|cwd| ctx.project(cwd, &self.env));
                    records.push(EventRecord {
                        event,
                        project,
                        parser_version: version,
                    });
                }
                sr.events_upserted +=
                    self.store
                        .commit_file(&records, &new_cursor, origin_file, ctx.pricing)?;
            }
            Err(e @ ParseError::Format { .. }) => {
                // Remember the file so it is not retried until it changes.
                sr.errors
                    .push(issue(IngestIssueKind::Format, e.to_string()));
                self.store
                    .commit_file(&[], &new_cursor, None, ctx.pricing)?;
            }
            Err(e @ ParseError::Io { .. }) => {
                sr.errors.push(issue(IngestIssueKind::Io, e.to_string()));
            }
        }
        Ok(())
    }

    /// Recompute the project of every locally owned row from its stored cwd
    /// when [`resolve_project`]'s rules changed since they were stored. Rows
    /// imported from other machines keep their project: their cwds are
    /// resolved on the machine that owns them.
    fn reresolve_projects(&self, ctx: &mut FileCtx<'_>) -> Result<(), StoreError> {
        let stored = self
            .store
            .meta(meta_keys::PROJECT_RESOLVER)?
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        if stored >= PROJECT_RESOLVER_VERSION {
            return Ok(());
        }
        let cwds = self.store.local_cwds()?;
        let projects: Vec<(String, String)> = cwds
            .into_iter()
            .map(|cwd| {
                let project = ctx.project(&cwd, &self.env);
                (cwd, project)
            })
            .collect();
        self.store.set_local_projects(&projects)?;
        self.store.set_meta(
            meta_keys::PROJECT_RESOLVER,
            &PROJECT_RESOLVER_VERSION.to_string(),
        )
    }

    /// Give rows whose cwd no longer exists, and that resolved to no
    /// repository (so their project is still the cwd itself), the project of
    /// a known repository named in their path: see [`adopt_orphan`]. Runs on
    /// every ingest, so rows are adopted as soon as their repository is seen.
    /// Only locally owned rows are touched.
    fn adopt_orphan_projects(&self) -> Result<(), StoreError> {
        let orphans = self.store.local_self_project_cwds()?;
        if orphans.is_empty() {
            return Ok(());
        }
        let repos = RepoIndex::new(self.store.distinct_projects()?, &self.env.home);
        let adopted: Vec<(String, String)> = orphans
            .into_iter()
            .filter_map(|cwd| {
                let project = adopt_orphan(&cwd, &self.env.home, &repos)?;
                Some((cwd, project))
            })
            .collect();
        if !adopted.is_empty() {
            self.store.set_local_projects(&adopted)?;
        }
        Ok(())
    }

    /// Record that an ingest finished at `finished_ms`, and a scan gap if
    /// the previous one finished [`SCAN_GAP_MS`] or more before.
    fn record_scan(&self, finished_ms: i64) -> Result<(), StoreError> {
        if let Some(prev) = self
            .last_ingest_ms()?
            .filter(|p| finished_ms - p >= SCAN_GAP_MS)
        {
            self.store
                .set_meta(meta_keys::SCAN_GAP, &format!("{prev},{finished_ms}"))?;
        }
        self.store
            .set_meta(meta_keys::LAST_INGEST, &finished_ms.to_string())
    }

    /// Unix ms when the last ingest finished.
    pub fn last_ingest_ms(&self) -> Result<Option<i64>, StoreError> {
        Ok(self
            .store
            .meta(meta_keys::LAST_INGEST)?
            .and_then(|v| v.parse().ok()))
    }

    /// The most recent stretch of [`SCAN_GAP_MS`] or more without an ingest,
    /// as `(start, end)` unix ms, if it ended less than
    /// [`SCAN_GAP_REPORTED_FOR_MS`] before `now_ms`.
    pub fn scan_gap(&self, now_ms: i64) -> Result<Option<(i64, i64)>, StoreError> {
        let Some(v) = self.store.meta(meta_keys::SCAN_GAP)? else {
            return Ok(None);
        };
        let gap = v
            .split_once(',')
            .and_then(|(a, b)| Some((a.parse::<i64>().ok()?, b.parse::<i64>().ok()?)));
        Ok(gap.filter(|&(_, end)| now_ms - end < SCAN_GAP_REPORTED_FOR_MS))
    }

    /// Detection status of every source with a registered parser, without
    /// parsing anything. Records `detected_at` for sources found on disk.
    pub fn detected_sources(&self) -> Result<Vec<DetectedSource>, StoreError> {
        self.detected_sources_with(true)
    }

    /// [`Engine::detected_sources`], optionally without counting files: with
    /// `count_files == false` only the roots' existence is checked, which is
    /// cheap enough for every UI refresh (`file_count` is then 0).
    pub fn detected_sources_with(
        &self,
        count_files: bool,
    ) -> Result<Vec<DetectedSource>, StoreError> {
        let now = now_ms();
        let mut out = Vec::new();
        for kind in self.kinds() {
            let mut roots: BTreeMap<PathBuf, RootStatus> = BTreeMap::new();
            for parser in self.parsers.iter().filter(|p| p.kind() == kind) {
                for path in parser.roots(&self.env) {
                    if roots.contains_key(&path) {
                        continue;
                    }
                    let exists = path.is_dir();
                    let file_count = if exists && count_files {
                        parser.discover_files(&path).len() as u64
                    } else {
                        0
                    };
                    roots.insert(
                        path.clone(),
                        RootStatus {
                            path,
                            exists,
                            file_count,
                        },
                    );
                }
            }
            if roots.values().any(|r| r.exists) {
                self.store.mark_detected(kind, now)?;
            }
            let row = self.store.source(kind)?;
            let bounds = self.store.event_ts_bounds(kind)?;
            out.push(DetectedSource {
                kind,
                display_name: row.display_name,
                enabled: row.enabled,
                detected_at: row.detected_at,
                roots: roots.into_values().collect(),
                event_count: self.store.event_count(Some(kind))?,
                first_event_ms: bounds.map(|b| b.0),
                last_event_ms: bounds.map(|b| b.1),
            });
        }
        Ok(out)
    }
}

/// What [`Engine::discover`] found for one source.
#[derive(Debug, Default)]
struct Discovered {
    roots: Vec<PathBuf>,
    files: Vec<(usize, PathBuf)>,
}

/// Per-run state shared by every file.
struct FileCtx<'a> {
    pricing: &'a Pricing,
    /// cwd → project cache.
    projects: HashMap<String, String>,
    now_ms: i64,
}

impl FileCtx<'_> {
    /// [`resolve_project`], except that a cwd under one of
    /// [`Env::temp_dirs`] is [`TEMP_PROJECT`].
    fn project(&mut self, cwd: &str, env: &Env) -> String {
        self.projects
            .entry(cwd.to_string())
            .or_insert_with(|| {
                let p = Path::new(cwd);
                if env.temp_dirs.iter().any(|t| p.starts_with(t)) {
                    TEMP_PROJECT.to_string()
                } else {
                    resolve_project(cwd, &env.home)
                }
            })
            .clone()
    }
}

#[cfg(test)]
pub(crate) mod tests;
