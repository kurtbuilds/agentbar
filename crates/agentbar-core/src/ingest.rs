//! Incremental ingest (SPEC.md §4 "Incremental ingest").
//!
//! The [`Engine`] walks every *enabled* source's roots, decides per file
//! whether it must be parsed (and from where) using the `file_cursor` table,
//! resolves projects, and stores events. Parsers stay pure: they never touch
//! the database.
//!
//! Only one ingest runs at a time across processes (CLI and app share the DB):
//! an advisory lock on `<db path>.lock` is held for the duration of a run.

use crate::model::SourceKind;
use crate::parser::{Env, FileKind, ParseError, Resume, SourceParser};
use crate::pricing::Pricing;
use crate::store::{EventRecord, FileCursor, Store, StoreError};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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
    /// Records the parsers could not interpret ([`crate::ParseOutput::skipped`]).
    pub records_skipped: u64,
    /// Non-fatal per-file errors (the file is retried on the next run if it
    /// was an I/O error).
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestReport {
    /// One entry per *enabled* source that has a registered parser, in
    /// [`SourceKind`] order. Disabled sources are not scanned at all.
    pub sources: Vec<SourceIngestReport>,
    /// Events whose `cost_usd` was (re)computed after this run.
    pub events_repriced: u64,
    pub started_ms: i64,
    pub finished_ms: i64,
}

impl IngestReport {
    pub fn events_upserted(&self) -> u64 {
        self.sources.iter().map(|s| s.events_upserted).sum()
    }

    pub fn errors(&self) -> impl Iterator<Item = &str> {
        self.sources
            .iter()
            .flat_map(|s| s.errors.iter().map(String::as_str))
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

pub struct Engine {
    store: Store,
    parsers: Vec<Box<dyn SourceParser>>,
    env: Env,
    pricing: Pricing,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("store", &self.store)
            .field("pricing", &self.pricing)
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

/// Resolve a session's working directory to its project: the nearest
/// ancestor (including itself) that contains `.git` (a directory, or a file
/// for worktrees/submodules). A cwd outside any repo — or one that no longer
/// exists — is its own project.
pub fn resolve_project(cwd: &str) -> String {
    let p = Path::new(cwd);
    if !p.is_dir() {
        return cwd.to_string();
    }
    p.ancestors()
        .find(|a| a.join(".git").symlink_metadata().is_ok())
        .map(|a| a.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.to_string())
}

/// Advisory, cross-process exclusive lock; released on drop.
struct IngestLock {
    _file: Option<File>,
}

impl IngestLock {
    fn acquire(db_path: Option<&Path>) -> Result<IngestLock, IngestError> {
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
        file.lock().map_err(err)?;
        Ok(IngestLock { _file: Some(file) })
    }
}

impl Engine {
    pub fn new(store: Store, parsers: Vec<Box<dyn SourceParser>>, env: Env) -> Engine {
        Engine {
            store,
            parsers,
            env,
            pricing: Pricing::bundled(),
        }
    }

    /// Replace the price table (e.g. after a models.dev refresh) and
    /// recompute stored costs that were priced with a different table.
    pub fn set_pricing(&mut self, pricing: Pricing) -> Result<u64, StoreError> {
        self.pricing = pricing;
        self.reprice()
    }

    pub fn pricing(&self) -> &Pricing {
        &self.pricing
    }

    /// Price every event not yet priced with the current table. Cheap when
    /// nothing changed; [`Engine::ingest`] calls it after each run.
    pub fn reprice(&self) -> Result<u64, StoreError> {
        self.store.reprice(&self.pricing)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn env(&self) -> &Env {
        &self.env
    }

    /// Incremental ingest of every enabled source. Idempotent.
    pub fn ingest(&self) -> Result<IngestReport, IngestError> {
        self.run(false)
    }

    /// Forget all file cursors of enabled sources and re-parse everything.
    /// Stored events are kept (including those whose logs are gone); re-parsed
    /// events merge with them.
    pub fn ingest_full(&self) -> Result<IngestReport, IngestError> {
        self.run(true)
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

    fn run(&self, full: bool) -> Result<IngestReport, IngestError> {
        let _lock = IngestLock::acquire(self.store.path())?;
        let started_ms = now_ms();
        let enabled = self.store.enabled_sources()?;
        let mut projects: HashMap<String, Option<String>> = HashMap::new();
        let mut report = IngestReport {
            started_ms,
            ..Default::default()
        };
        for kind in self.kinds() {
            if !enabled.contains(&kind) {
                continue;
            }
            if full {
                self.store.clear_cursors(kind)?;
            }
            let mut sr = SourceIngestReport {
                source: Some(kind),
                ..Default::default()
            };
            let mut seen_files: HashSet<String> = HashSet::new();
            let mut seen_roots: HashSet<PathBuf> = HashSet::new();
            for parser in self.parsers.iter().filter(|p| p.kind() == kind) {
                let roots = self.existing_roots(parser.as_ref(), &mut seen_roots);
                for root in roots {
                    for file in parser.discover_files(&root) {
                        let key = file.to_string_lossy().into_owned();
                        if !seen_files.insert(key.clone()) {
                            continue;
                        }
                        sr.files_seen += 1;
                        self.ingest_file(parser.as_ref(), &file, key, &mut projects, &mut sr)?;
                    }
                    sr.roots_found.push(root);
                }
            }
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
        report.events_repriced = self.reprice()?;
        report.finished_ms = now_ms();
        self.store
            .set_meta("last_ingest", &report.finished_ms.to_string())?;
        Ok(report)
    }

    fn ingest_file(
        &self,
        parser: &dyn SourceParser,
        file: &Path,
        key: String,
        projects: &mut HashMap<String, Option<String>>,
        sr: &mut SourceIngestReport,
    ) -> Result<(), IngestError> {
        let st = match stat(file) {
            Ok(st) => st,
            Err(e) => {
                sr.errors.push(format!("{}: {e}", file.display()));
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
            Plan::Resume(r) => Some(r),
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
        };
        match parser.parse(file, resume.as_ref()) {
            Ok(out) => {
                sr.records_skipped += out.skipped;
                if kind == FileKind::AppendOnly {
                    new_cursor.byte_offset = out.resume.byte_offset;
                    new_cursor.state = out.resume.state;
                }
                let records: Vec<EventRecord> = out
                    .events
                    .into_iter()
                    .filter(|e| e.source == parser.kind())
                    .map(|event| {
                        let project = event.cwd.as_ref().and_then(|cwd| {
                            projects
                                .entry(cwd.clone())
                                .or_insert_with(|| Some(resolve_project(cwd)))
                                .clone()
                        });
                        EventRecord { event, project }
                    })
                    .collect();
                sr.events_upserted += self.store.commit_file(&records, &new_cursor)?;
            }
            Err(e @ ParseError::Format { .. }) => {
                // Remember the file so it is not retried until it changes.
                sr.errors.push(e.to_string());
                self.store.commit_file(&[], &new_cursor)?;
            }
            Err(e @ ParseError::Io { .. }) => sr.errors.push(e.to_string()),
        }
        Ok(())
    }

    /// Detection status of every source with a registered parser, without
    /// parsing anything. Records `detected_at` for sources found on disk.
    pub fn detected_sources(&self) -> Result<Vec<DetectedSource>, StoreError> {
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
                    let file_count = if exists {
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

#[cfg(test)]
mod tests;
