use super::*;
use crate::model::{TokenBreakdown, UsageEvent};
use crate::parser::ParseOutput;
use crate::store::Origin;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) type Calls = Arc<Mutex<Vec<(String, Option<Resume>)>>>;

/// Event times in fixtures are offsets from this (2023-11-14), so they pass
/// the ingest timestamp validation.
pub(crate) const T0: i64 = 1_700_000_000_000;

/// Line format: `<key> <ts offset ms> <input> [cwd]`. `.jsonl` = AppendOnly,
/// `.zst` = Immutable, `.db` = Rewritable with a `-wal` companion.
/// A file whose first line is `BROKEN` is a format error. State counts lines.
pub(crate) struct FakeParser {
    pub(crate) kind: SourceKind,
    pub(crate) version: u32,
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) calls: Calls,
}

impl SourceParser for FakeParser {
    fn kind(&self) -> SourceKind {
        self.kind
    }
    fn parser_version(&self) -> u32 {
        self.version
    }
    fn roots(&self, _env: &Env) -> Vec<PathBuf> {
        self.roots.clone()
    }
    fn discover_files(&self, root: &Path) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = std::fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                matches!(
                    p.extension().and_then(|e| e.to_str()),
                    Some("jsonl" | "zst" | "db")
                )
            })
            .collect();
        out.sort();
        out
    }
    fn file_kind(&self, path: &Path) -> FileKind {
        match path.extension().and_then(|e| e.to_str()) {
            Some("zst") => FileKind::Immutable,
            Some("db") => FileKind::Rewritable,
            _ => FileKind::AppendOnly,
        }
    }
    fn companion_paths(&self, path: &Path) -> Vec<PathBuf> {
        let mut p = path.as_os_str().to_owned();
        p.push("-wal");
        vec![PathBuf::from(p)]
    }
    fn parse(&self, path: &Path, resume: Option<&Resume>) -> Result<ParseOutput, ParseError> {
        self.calls.lock().unwrap().push((
            path.file_name().unwrap().to_string_lossy().into_owned(),
            resume.cloned(),
        ));
        let bytes = std::fs::read(path).map_err(|source| ParseError::Io {
            path: path.into(),
            source,
        })?;
        if bytes.starts_with(b"BROKEN") {
            return Err(ParseError::Format {
                path: path.into(),
                message: "broken".into(),
            });
        }
        let start = resume.map_or(0, |r| r.byte_offset as usize);
        let mut lines: u64 = resume
            .map(|r| String::from_utf8_lossy(&r.state).parse().unwrap())
            .unwrap_or(0);
        let mut out = ParseOutput::default();
        let mut offset = start;
        let rest = &bytes[start..];
        let complete = rest.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        for line in String::from_utf8_lossy(&rest[..complete]).lines() {
            offset += line.len() + 1;
            lines += 1;
            let f: Vec<&str> = line.split(' ').collect();
            if f.len() < 3 {
                out.skipped += 1;
                continue;
            }
            out.events.push(UsageEvent {
                source: self.kind,
                dedup_key: f[0].into(),
                ts_ms: T0 + f[1].parse::<i64>().unwrap(),
                model: "m".into(),
                session_id: Some(format!("s-{}", f[0])),
                cwd: f.get(3).map(|s| s.to_string()),
                tokens: TokenBreakdown {
                    input: f[2].parse().unwrap(),
                    ..Default::default()
                },
            });
        }
        out.resume = Resume {
            byte_offset: offset as u64,
            state: lines.to_string().into_bytes(),
        };
        Ok(out)
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    calls: Calls,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("claude")).unwrap();
        Fixture {
            dir,
            calls: Calls::default(),
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("claude")
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root().join(name)
    }

    fn db_path(&self) -> PathBuf {
        self.dir.path().join("db/agentbar.sqlite")
    }

    fn engine_v(&self, version: u32) -> Engine {
        let parser = FakeParser {
            kind: SourceKind::Claude,
            version,
            roots: vec![self.root(), self.dir.path().join("missing")],
            calls: self.calls.clone(),
        };
        Engine::new(
            Store::open(self.db_path()).unwrap(),
            vec![Box::new(parser)],
            Env::default(),
        )
        .unwrap()
    }

    fn engine(&self) -> Engine {
        self.engine_v(1)
    }

    /// Parse calls since the last call to `take_calls`, as (file, resume offset).
    fn take_calls(&self) -> Vec<(String, Option<u64>)> {
        std::mem::take(&mut *self.calls.lock().unwrap())
            .into_iter()
            .map(|(f, r)| (f, r.map(|r| r.byte_offset)))
            .collect()
    }
}

fn write(path: &Path, s: &str) {
    std::fs::write(path, s).unwrap();
}

fn append(path: &Path, s: &str) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(s.as_bytes()).unwrap();
}

fn set_mtime(path: &Path, secs: u64) {
    let f = OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

fn source_report(r: &IngestReport) -> &SourceIngestReport {
    assert_eq!(r.sources.len(), 1);
    &r.sources[0]
}

#[test]
fn parses_new_files_then_skips_unchanged() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 5\nk2 2000 6\n");
    write(&fx.file("b.zst"), "k3 3000 7\n");
    let e = fx.engine();
    let r = e.ingest().unwrap();
    let s = source_report(&r);
    assert_eq!(s.source, Some(SourceKind::Claude));
    assert_eq!((s.files_seen, s.files_parsed, s.files_unchanged), (2, 2, 0));
    assert_eq!(s.events_upserted, 3);
    assert_eq!(s.roots_found, vec![fx.root()]);
    assert_eq!(e.store().event_count(None).unwrap(), 3);
    assert_eq!(fx.take_calls().len(), 2);
    // Every new event is priced in the transaction that commits it (the fake
    // model is unknown, so the cost is NULL but stamped with the table
    // version), leaving nothing for the pricing pass after the run.
    assert_eq!(r.events_repriced, 0);
    let k1 = e
        .store()
        .get_event(SourceKind::Claude, "k1")
        .unwrap()
        .unwrap();
    assert_eq!(
        (k1.cost_usd, k1.price_version),
        (None, Some(e.pricing().version()))
    );

    let r = e.ingest().unwrap();
    let s = source_report(&r);
    assert_eq!(
        (s.files_parsed, s.files_unchanged, s.events_upserted),
        (0, 2, 0)
    );
    assert!(fx.take_calls().is_empty());
    assert!(e.store().meta("last_ingest").unwrap().is_some());
}

#[test]
fn append_only_growth_resumes_from_last_complete_line() {
    let fx = Fixture::new();
    let f = fx.file("a.jsonl");
    write(&f, "k1 1000 5\n");
    let e = fx.engine();
    e.ingest().unwrap();
    fx.take_calls();

    // A complete line plus a partial (still being written) one.
    append(&f, "k2 2000 6\nk3 30");
    e.ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("a.jsonl".into(), Some(10))]);
    assert_eq!(e.store().event_count(None).unwrap(), 2);
    let c = e.store().cursor(&f.to_string_lossy()).unwrap().unwrap();
    assert_eq!(c.byte_offset, 20);
    assert_eq!(c.state, b"2");

    append(&f, "00 7\n");
    e.ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("a.jsonl".into(), Some(20))]);
    let k3 = e
        .store()
        .get_event(SourceKind::Claude, "k3")
        .unwrap()
        .unwrap();
    assert_eq!(k3.ts_ms, T0 + 3000);
    let c = e.store().cursor(&f.to_string_lossy()).unwrap().unwrap();
    assert_eq!(c.state, b"3", "parser state is carried across resumes");
}

#[test]
fn shrink_inode_change_and_version_bump_force_full_parse() {
    let fx = Fixture::new();
    let f = fx.file("a.jsonl");
    write(&f, "k1 1000 5\nk2 2000 6\n");
    fx.engine().ingest().unwrap();
    fx.take_calls();

    // Shrink (truncated/rewritten).
    write(&f, "k1 1000 9\n");
    fx.engine().ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("a.jsonl".into(), None)]);

    // Replaced by a different, larger file (new inode).
    let tmp = fx.dir.path().join("tmp.jsonl");
    write(&tmp, "k1 1000 9\nk4 4000 1\nk5 5000 1\n");
    std::fs::rename(&tmp, &f).unwrap();
    fx.engine().ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("a.jsonl".into(), None)]);

    // Parser version bump.
    fx.engine_v(2).ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("a.jsonl".into(), None)]);
    fx.engine_v(2).ingest().unwrap();
    assert!(fx.take_calls().is_empty());

    // Dedupe makes re-parses safe; the merge keeps the max.
    let e = fx.engine_v(2);
    assert_eq!(e.store().event_count(None).unwrap(), 4);
    let k1 = e
        .store()
        .get_event(SourceKind::Claude, "k1")
        .unwrap()
        .unwrap();
    assert_eq!(k1.tokens.input, 9);
}

#[test]
fn touched_append_only_file_of_same_size_is_reparsed_fully() {
    let fx = Fixture::new();
    let f = fx.file("a.jsonl");
    write(&f, "k1 1000 5\n");
    fx.engine().ingest().unwrap();
    fx.take_calls();
    set_mtime(&f, 1_000_000);
    fx.engine().ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("a.jsonl".into(), None)]);
}

#[test]
fn immutable_files_are_parsed_once() {
    let fx = Fixture::new();
    let f = fx.file("old.zst");
    write(&f, "k1 1000 5\n");
    fx.engine().ingest().unwrap();
    fx.take_calls();
    set_mtime(&f, 1_000_000);
    fx.engine().ingest().unwrap();
    assert!(fx.take_calls().is_empty());
}

#[test]
fn rewritable_reparsed_when_file_or_companion_changes() {
    let fx = Fixture::new();
    let db = fx.file("conv.db");
    let wal = fx.file("conv.db-wal");
    write(&db, "k1 1000 5\n");
    let e = fx.engine();
    e.ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("conv.db".into(), None)]);
    e.ingest().unwrap();
    assert!(fx.take_calls().is_empty());

    // Companion appears.
    write(&wal, "x");
    e.ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("conv.db".into(), None)]);
    // Companion modified.
    set_mtime(&wal, 1_000_000);
    e.ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("conv.db".into(), None)]);
    // Main file rewritten in place with the same size: never resumed.
    write(&db, "k1 1000 6\n");
    set_mtime(&db, 2_000_000);
    e.ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("conv.db".into(), None)]);
    e.ingest().unwrap();
    assert!(fx.take_calls().is_empty());
}

#[test]
fn vanished_files_drop_cursor_but_keep_events() {
    let fx = Fixture::new();
    let f = fx.file("a.jsonl");
    write(&f, "k1 1000 5\n");
    let e = fx.engine();
    e.ingest().unwrap();
    std::fs::remove_file(&f).unwrap();
    let r = e.ingest().unwrap();
    assert_eq!(source_report(&r).files_vanished, 1);
    assert!(e.store().cursor(&f.to_string_lossy()).unwrap().is_none());
    assert_eq!(e.store().event_count(None).unwrap(), 1);
}

#[test]
fn disabled_sources_are_not_scanned() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 5\n");
    let e = fx.engine();
    e.store()
        .set_source_enabled(SourceKind::Claude, false)
        .unwrap();
    let r = e.ingest().unwrap();
    assert!(r.sources.is_empty());
    assert!(fx.take_calls().is_empty());
    assert_eq!(e.store().event_count(None).unwrap(), 0);
    assert_eq!(
        e.store().source(SourceKind::Claude).unwrap().detected_at,
        None
    );

    e.store()
        .set_source_enabled(SourceKind::Claude, true)
        .unwrap();
    e.ingest().unwrap();
    assert_eq!(e.store().event_count(None).unwrap(), 1);
    assert!(
        e.store()
            .source(SourceKind::Claude)
            .unwrap()
            .detected_at
            .is_some()
    );
}

#[test]
fn ingest_full_reparses_and_keeps_archived_events() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 5\n");
    write(&fx.file("b.jsonl"), "k2 1000 5\n");
    let e = fx.engine();
    e.ingest().unwrap();
    std::fs::remove_file(fx.file("b.jsonl")).unwrap();
    fx.take_calls();
    let r = e.ingest_full().unwrap();
    assert_eq!(source_report(&r).files_parsed, 1);
    assert_eq!(fx.take_calls(), vec![("a.jsonl".into(), None)]);
    assert_eq!(e.store().event_count(None).unwrap(), 2);
}

#[test]
fn format_errors_are_reported_once_until_the_file_changes() {
    let fx = Fixture::new();
    let f = fx.file("bad.jsonl");
    write(&f, "BROKEN\n");
    let e = fx.engine();
    let r = e.ingest().unwrap();
    assert_eq!(source_report(&r).errors.len(), 1);
    assert_eq!(r.errors().count(), 1);
    let r = e.ingest().unwrap();
    assert!(source_report(&r).errors.is_empty());
    assert_eq!(source_report(&r).files_unchanged, 1);
}

#[test]
fn skipped_records_are_counted() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "garbage\nk1 1000 5\n");
    let r = fx.engine().ingest().unwrap();
    assert_eq!(source_report(&r).records_skipped, 1);
    assert_eq!(source_report(&r).events_upserted, 1);
}

#[test]
fn project_resolution() {
    let fx = Fixture::new();
    let repo = fx.dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("sub/deep")).unwrap();
    // A submodule: `.git` file into the superproject's `modules/`, no
    // `commondir`; it stays its own project.
    let sm = fx.dir.path().join("submodule");
    std::fs::create_dir_all(&sm).unwrap();
    write(&sm.join(".git"), "gitdir: elsewhere\n");
    let plain = fx.dir.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let gone = fx.dir.path().join("gone/away");

    let s = |p: &Path| p.to_string_lossy().into_owned();
    let none = Path::new("");
    assert_eq!(resolve_project(&s(&repo.join("sub/deep")), none), s(&repo));
    assert_eq!(resolve_project(&s(&repo), none), s(&repo));
    assert_eq!(resolve_project(&s(&sm), none), s(&sm));
    // Outside any repo (the temp dir is not inside a git checkout).
    if !fx.dir.path().ancestors().any(|a| a.join(".git").exists()) {
        assert_eq!(resolve_project(&s(&plain), none), s(&plain));
        assert_eq!(resolve_project(&s(&gone), none), s(&gone));
    }

    write(
        &fx.file("a.jsonl"),
        &format!(
            "k1 1000 5 {}\nk2 1000 5\nk3 1000 5 {}\n",
            s(&repo.join("sub")),
            s(&gone)
        ),
    );
    let e = fx.engine();
    e.ingest().unwrap();
    let get = |k| e.store().get_event(SourceKind::Claude, k).unwrap().unwrap();
    assert_eq!(get("k1").project, Some(s(&repo)));
    assert_eq!(get("k1").cwd, Some(s(&repo.join("sub"))));
    assert_eq!(get("k2").project, None);
    assert_eq!(get("k3").project, Some(s(&gone)));
}

/// A linked worktree as `git worktree add` lays it out: `<wt>/.git` names
/// `<repo>/.git/worktrees/<name>`, whose `commondir` is `../..`.
fn add_worktree(repo: &Path, wt: &Path, name: &str) {
    let admin = repo.join(".git/worktrees").join(name);
    std::fs::create_dir_all(&admin).unwrap();
    write(&admin.join("commondir"), "../..\n");
    std::fs::create_dir_all(wt).unwrap();
    write(&wt.join(".git"), &format!("gitdir: {}\n", admin.display()));
}

#[test]
fn project_resolution_groups_worktrees_by_repo() {
    let fx = Fixture::new();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let none = Path::new("");
    let repo = fx.dir.path().join("myrepo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    // Inside the repo (e.g. `.claude/worktrees/<name>`).
    let inner = repo.join(".claude/worktrees/feature-x");
    add_worktree(&repo, &inner, "feature-x");
    std::fs::create_dir_all(inner.join("src")).unwrap();
    assert_eq!(resolve_project(&s(&inner), none), s(&repo));
    assert_eq!(resolve_project(&s(&inner.join("src")), none), s(&repo));

    // Elsewhere, under a different folder name.
    let outer = fx.dir.path().join("elsewhere/other-name");
    add_worktree(&repo, &outer, "other-name");
    assert_eq!(resolve_project(&s(&outer), none), s(&repo));

    // A relative `gitdir:` path.
    let rel = fx.dir.path().join("rel-wt");
    let admin = repo.join(".git/worktrees/rel-wt");
    std::fs::create_dir_all(&admin).unwrap();
    write(&admin.join("commondir"), "../..\n");
    std::fs::create_dir_all(&rel).unwrap();
    write(
        &rel.join(".git"),
        "gitdir: ../myrepo/.git/worktrees/rel-wt\n",
    );
    assert_eq!(resolve_project(&s(&rel), none), s(&repo));

    // A bare repository's worktree resolves to the bare repository.
    let bare = fx.dir.path().join("bare.git");
    let admin = bare.join("worktrees/main");
    std::fs::create_dir_all(&admin).unwrap();
    write(&admin.join("commondir"), "../..\n");
    let bwt = fx.dir.path().join("bare-main");
    std::fs::create_dir_all(&bwt).unwrap();
    write(&bwt.join(".git"), &format!("gitdir: {}\n", admin.display()));
    assert_eq!(resolve_project(&s(&bwt), none), s(&bare));

    // A removed worktree inside the repo still belongs to it.
    let removed = repo.join(".claude/worktrees/long-gone/sub");
    assert_eq!(resolve_project(&s(&removed), none), s(&repo));
}

#[test]
fn ingest_reresolves_stored_projects_once() {
    let fx = Fixture::new();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let repo = fx.dir.path().join("myrepo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let wt = repo.join(".claude/worktrees/wt");
    add_worktree(&repo, &wt, "wt");

    write(&fx.file("a.jsonl"), &format!("k1 1000 5 {}\n", s(&wt)));
    let e = fx.engine();
    e.ingest().unwrap();
    let get = |k| e.store().get_event(SourceKind::Claude, k).unwrap().unwrap();
    assert_eq!(get("k1").project, Some(s(&repo)));

    // Simulate a row stored by the old rules, plus one owned by another
    // machine, which must be left alone.
    e.store()
        .exec("UPDATE usage_event SET project = cwd", [])
        .unwrap();
    e.store()
        .exec(
            "INSERT INTO usage_event (source_id, dedup_key, ts_utc, model, cwd, project, \
             input, output, reasoning, cache_read, cache_write_5m, cache_write_1h, origin_machine) \
             SELECT source_id, 'k-remote', ts_utc, model, cwd, cwd, 0, 0, 0, 0, 0, 0, 'other' \
             FROM usage_event WHERE dedup_key = 'k1'",
            [],
        )
        .unwrap();
    e.store().delete_meta_for_test(meta_keys::PROJECT_RESOLVER);
    e.ingest().unwrap();
    assert_eq!(get("k1").project, Some(s(&repo)));
    assert_eq!(get("k-remote").project, Some(s(&wt)));
    assert_eq!(
        e.store().meta(meta_keys::PROJECT_RESOLVER).unwrap(),
        Some(PROJECT_RESOLVER_VERSION.to_string())
    );

    // Already current: not re-run.
    e.store()
        .exec(
            "UPDATE usage_event SET project = 'stale' WHERE dedup_key = 'k1'",
            [],
        )
        .unwrap();
    e.ingest().unwrap();
    assert_eq!(get("k1").project, Some("stale".into()));
}

#[test]
fn detected_sources_reports_roots_counts_and_bounds() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 5\nk2 5000 5\n");
    write(&fx.file("b.zst"), "k3 3000 7\n");
    write(&fx.file("ignored.txt"), "");
    let e = fx.engine();
    let d = e.detected_sources().unwrap();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].kind, SourceKind::Claude);
    assert!(d[0].is_detected());
    assert!(d[0].detected_at.is_some());
    assert_eq!(d[0].file_count(), 2);
    assert_eq!(d[0].roots.len(), 2);
    assert!(d[0].roots.iter().any(|r| !r.exists && r.file_count == 0));
    assert_eq!((d[0].first_event_ms, d[0].event_count), (None, 0));
    assert!(fx.take_calls().is_empty(), "detection never parses");

    e.ingest().unwrap();
    let d = e.detected_sources().unwrap();
    assert_eq!(d[0].event_count, 3);
    assert_eq!(
        (d[0].first_event_ms, d[0].last_event_ms),
        (Some(T0 + 1000), Some(T0 + 5000))
    );
}

#[test]
fn undetected_source_has_no_detected_at() {
    let fx = Fixture::new();
    std::fs::remove_dir(fx.root()).unwrap();
    let e = fx.engine();
    let d = e.detected_sources().unwrap();
    assert!(!d[0].is_detected());
    assert_eq!(d[0].detected_at, None);
    let r = e.ingest().unwrap();
    assert!(source_report(&r).roots_found.is_empty());
}

#[test]
fn concurrent_ingests_are_serialized_by_lock_file() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 5\n");
    drop(Store::open(fx.db_path()).unwrap());
    let held = IngestLock::acquire(Some(&fx.db_path()), true).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let db = fx.db_path();
    let root = fx.root();
    let calls = fx.calls.clone();
    let t = std::thread::spawn(move || {
        let parser = FakeParser {
            kind: SourceKind::Claude,
            version: 1,
            roots: vec![root],
            calls,
        };
        let e = Engine::new(
            Store::open(db).unwrap(),
            vec![Box::new(parser)],
            Env::default(),
        )
        .unwrap();
        e.ingest().unwrap();
        tx.send(()).unwrap();
    });
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    drop(held);
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    t.join().unwrap();
}

#[test]
fn plan_matrix() {
    let st = FileStat {
        size: 100,
        mtime_ns: 5,
        inode: 7,
    };
    let c = FileCursor {
        path: "p".into(),
        source: SourceKind::Codex,
        size: 100,
        mtime_ns: 5,
        inode: 7,
        byte_offset: 90,
        parser_version: 1,
        state: vec![1],
        companion_mtime_ns: None,
        prefix_hash: None,
    };
    use FileKind::*;
    assert_eq!(plan(AppendOnly, 1, st, None, None), Plan::Full);
    assert_eq!(plan(AppendOnly, 1, st, None, Some(&c)), Plan::Skip);
    let grown = FileStat { size: 150, ..st };
    assert_eq!(
        plan(AppendOnly, 1, grown, None, Some(&c)),
        Plan::Resume(Resume {
            byte_offset: 90,
            state: vec![1]
        })
    );
    assert_eq!(plan(AppendOnly, 2, grown, None, Some(&c)), Plan::Full);
    assert_eq!(
        plan(
            AppendOnly,
            1,
            FileStat { inode: 8, ..grown },
            None,
            Some(&c)
        ),
        Plan::Full
    );
    assert_eq!(
        plan(AppendOnly, 1, FileStat { size: 50, ..st }, None, Some(&c)),
        Plan::Full
    );
    assert_eq!(
        plan(Immutable, 1, FileStat { mtime_ns: 9, ..st }, None, Some(&c)),
        Plan::Skip
    );
    assert_eq!(plan(Rewritable, 1, st, None, Some(&c)), Plan::Skip);
    assert_eq!(plan(Rewritable, 1, st, Some(3), Some(&c)), Plan::Full);
}

fn input_of(e: &Engine, key: &str) -> u64 {
    e.store()
        .get_event(SourceKind::Claude, key)
        .unwrap()
        .unwrap()
        .tokens
        .input
}

#[test]
fn parser_fix_lowers_over_counted_values() {
    let fx = Fixture::new();
    let f = fx.file("a.jsonl");
    write(&f, "k1 1000 500\n");
    fx.engine_v(1).ingest().unwrap();
    // A buggy v1 over-counted; the same version can never lower the value…
    write(&f, "k1 1000 5\n");
    let e = fx.engine_v(1);
    e.ingest().unwrap();
    assert_eq!(input_of(&e, "k1"), 500);
    // …but the fixed v2 parser replaces it.
    let e = fx.engine_v(2);
    e.ingest().unwrap();
    assert_eq!(input_of(&e, "k1"), 5);
    let stored = e
        .store()
        .get_event(SourceKind::Claude, "k1")
        .unwrap()
        .unwrap();
    assert_eq!(stored.parser_version, 2);
}

#[test]
fn rebuild_source_drops_rows_with_stale_keys() {
    let fx = Fixture::new();
    let f = fx.file("a.jsonl");
    write(&f, "old-key 1000 5\n");
    let e = fx.engine();
    e.ingest().unwrap();
    // The parser now derives a different key for the same call.
    write(&f, "new-key 1000 5\n");
    e.ingest_full().unwrap();
    assert_eq!(e.store().event_count(None).unwrap(), 2, "double count");
    let r = e.rebuild_source(SourceKind::Claude).unwrap();
    assert_eq!(source_report(&r).files_parsed, 1);
    assert_eq!(e.store().event_count(None).unwrap(), 1);
    assert!(
        e.store()
            .get_event(SourceKind::Claude, "new-key")
            .unwrap()
            .is_some()
    );
}

#[test]
fn rebuild_source_keeps_rows_from_vanished_logs_and_imports() {
    let fx = Fixture::new();
    let live = fx.file("a.jsonl");
    let gone = fx.file("b.jsonl");
    write(&live, "old-key 1000 5\n");
    write(&gone, "kept 2000 7\n");
    let e = fx.engine();
    e.ingest().unwrap();
    // A row imported from the archive has no origin file.
    let imported = Origin {
        machine: Some("another-mac".into()),
        file: None,
    };
    let rec = EventRecord {
        event: UsageEvent {
            source: SourceKind::Claude,
            dedup_key: "imported".into(),
            ts_ms: T0,
            model: "m".into(),
            session_id: None,
            cwd: None,
            tokens: TokenBreakdown {
                input: 9,
                ..Default::default()
            },
        },
        project: None,
        parser_version: 1,
    };
    e.store().upsert_events_from(&[rec], &imported).unwrap();
    // Claude Code deletes an old transcript, then the key format changes.
    std::fs::remove_file(&gone).unwrap();
    write(&live, "new-key 1000 5\n");
    let r = e.rebuild_source(SourceKind::Claude).unwrap();
    assert_eq!(source_report(&r).files_parsed, 1);
    let keys = |k: &str| e.store().get_event(SourceKind::Claude, k).unwrap();
    assert!(keys("old-key").is_none(), "row of a live log is re-derived");
    assert!(keys("new-key").is_some());
    assert_eq!(keys("kept").unwrap().tokens.input, 7, "vanished log");
    let imp = keys("imported").unwrap();
    assert_eq!(imp.origin_file, None);
    assert_eq!(imp.origin_machine.as_deref(), Some("another-mac"));
    assert_eq!(e.store().event_count(None).unwrap(), 3);
}

#[test]
fn rebuild_of_a_disabled_source_deletes_nothing() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 5\n");
    let e = fx.engine();
    e.ingest().unwrap();
    e.store()
        .set_source_enabled(SourceKind::Claude, false)
        .unwrap();
    let r = e.rebuild_source(SourceKind::Claude).unwrap();
    assert!(r.sources.is_empty());
    assert_eq!(e.store().event_count(None).unwrap(), 1);
}

#[test]
fn ingested_rows_record_their_origin() {
    let fx = Fixture::new();
    let f = fx.file("a.jsonl");
    write(&f, "k1 1000 5\n");
    let e = fx.engine();
    e.ingest().unwrap();
    let row = e
        .store()
        .get_event(SourceKind::Claude, "k1")
        .unwrap()
        .unwrap();
    assert_eq!(row.origin_machine.as_deref(), Some(e.store().machine_id()));
    assert_eq!(row.origin_file, Some(origin_file_hash(&f)));
}

#[test]
fn origin_file_hash_uses_the_canonical_path() {
    let fx = Fixture::new();
    let f = fx.file("a.jsonl");
    write(&f, "");
    let indirect = fx.root().join("../claude/a.jsonl");
    let link = fx.dir.path().join("link");
    std::os::unix::fs::symlink(fx.root(), &link).unwrap();
    let h = origin_file_hash(&f);
    assert_eq!(h.len(), 16);
    assert_eq!(origin_file_hash(&indirect), h);
    assert_eq!(origin_file_hash(&link.join("a.jsonl")), h);
    assert_ne!(origin_file_hash(&fx.file("b.jsonl")), h);
    // Stable across runs: pinned value for a path that does not exist.
    assert_eq!(
        origin_file_hash(Path::new("/nonexistent/agentbar/x.jsonl")),
        format!(
            "{:016x}",
            fnv1a(b"/nonexistent/agentbar/x.jsonl".iter().copied())
        )
    );
    assert_eq!(fnv1a(*b"a"), 0xaf63_dc4c_8601_ec8c);
}

#[test]
fn invalid_timestamps_are_skipped_and_counted() {
    let fx = Fixture::new();
    // Offsets from T0: epoch 0, 2014-12-31, and ~28 years ahead.
    write(
        &fx.file("a.jsonl"),
        &format!(
            "bad1 {} 5\nbad2 {} 5\nbad3 900000000000000 5\nok 1000 5\n",
            -T0,
            MIN_EVENT_TS_MS - 1 - T0
        ),
    );
    let e = fx.engine();
    let r = e.ingest().unwrap();
    let s = source_report(&r);
    assert_eq!((s.invalid_timestamps, s.records_skipped), (3, 3));
    assert_eq!(s.events_upserted, 1);
    assert_eq!(e.store().event_count(None).unwrap(), 1);
    let now = 1_800_000_000_000;
    assert!(valid_event_ts(now + MAX_EVENT_FUTURE_MS, now));
    assert!(!valid_event_ts(now + MAX_EVENT_FUTURE_MS + 1, now));
    assert!(!valid_event_ts(i64::MIN, now));
    assert!(valid_event_ts(MIN_EVENT_TS_MS, now));
    assert!(!valid_event_ts(MIN_EVENT_TS_MS - 1, now));
}

#[test]
fn truncated_and_regrown_file_is_reparsed_in_full() {
    let fx = Fixture::new();
    let f = fx.file("a.jsonl");
    write(&f, "k1 1000 5\nk2 2000 6\n");
    let e = fx.engine();
    e.ingest().unwrap();
    let inode = std::fs::metadata(&f).unwrap().ino();
    fx.take_calls();
    // Rewritten in place (same inode), now longer than before.
    write(&f, "z1 1000 1\nz2 2000 2\nz3 3000 3\n");
    assert_eq!(std::fs::metadata(&f).unwrap().ino(), inode);
    e.ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("a.jsonl".into(), None)]);
    assert!(
        e.store()
            .get_event(SourceKind::Claude, "z1")
            .unwrap()
            .is_some()
    );
    // A plain append afterwards resumes again.
    append(&f, "z4 4000 4\n");
    e.ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("a.jsonl".into(), Some(30))]);
}

#[test]
fn cursor_without_fingerprint_is_not_resumed() {
    let fx = Fixture::new();
    let f = fx.file("a.jsonl");
    write(&f, "k1 1000 5\n");
    let e = fx.engine();
    e.ingest().unwrap();
    // A cursor written before fingerprints existed.
    e.store()
        .exec("UPDATE file_cursor SET prefix_hash = NULL", [])
        .unwrap();
    fx.take_calls();
    append(&f, "k2 2000 6\n");
    e.ingest().unwrap();
    assert_eq!(fx.take_calls(), vec![("a.jsonl".into(), None)]);
}

#[test]
fn try_ingest_reports_busy_instead_of_waiting() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 5\n");
    let e = fx.engine();
    let held = IngestLock::acquire(Some(&fx.db_path()), true).unwrap();
    assert!(matches!(e.try_ingest(), Err(IngestError::Busy)));
    drop(held);
    assert_eq!(source_report(&e.try_ingest().unwrap()).events_upserted, 1);
}

#[test]
fn delete_source_data_waits_for_a_running_ingest() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 5\n");
    fx.engine().ingest().unwrap();
    let held = IngestLock::acquire(Some(&fx.db_path()), true).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let db = fx.db_path();
    let t = std::thread::spawn(move || {
        let e = Engine::new(Store::open(db).unwrap(), Vec::new(), Env::default()).unwrap();
        tx.send(e.delete_source_data(SourceKind::Claude).unwrap())
            .unwrap();
    });
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    drop(held);
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), 1);
    t.join().unwrap();
}

#[test]
fn errors_are_structured() {
    let fx = Fixture::new();
    let f = fx.file("bad.jsonl");
    write(&f, "BROKEN\n");
    let r = fx.engine().ingest().unwrap();
    let issue = r.errors().next().unwrap();
    assert_eq!(issue.path, f);
    assert_eq!(issue.source, SourceKind::Claude);
    assert_eq!(issue.kind, IngestIssueKind::Format);
    assert!(issue.message.contains("broken"));
    assert!(issue.to_string().starts_with(&*f.to_string_lossy()));
}

const PRICED_M: &str = r#"{"anthropic": {"models": {"m": {"cost": {"input": 1, "output": 1}}}}}"#;

#[test]
fn every_process_prices_from_the_database_table() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 1000000\n");
    // Two engines on one DB, like the app and the CLI.
    let app = fx.engine();
    let cli = fx.engine();
    assert_eq!(app.pricing().version(), Pricing::bundled().version());
    let refreshed = Pricing::from_models_dev_json(PRICED_M).unwrap();
    app.set_pricing(refreshed.clone()).unwrap();

    // The CLI picks up the refreshed table instead of its bundled one…
    cli.ingest().unwrap();
    assert_eq!(cli.pricing().version(), refreshed.version());
    let k1 = cli
        .store()
        .get_event(SourceKind::Claude, "k1")
        .unwrap()
        .unwrap();
    assert_eq!(
        (k1.cost_usd, k1.price_version),
        (Some(1.0), Some(refreshed.version()))
    );
    // …so alternating ingests never reprice anything.
    write(&fx.file("b.jsonl"), "k2 1000 5\n");
    assert_eq!(app.ingest().unwrap().events_repriced, 0);
    assert_eq!(cli.ingest().unwrap().events_repriced, 0);
    // A newly opened engine starts from the stored table too.
    assert_eq!(fx.engine().pricing().version(), refreshed.version());
}

#[test]
fn set_pricing_reprices_existing_rows() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 1000000\n");
    let e = fx.engine();
    e.ingest().unwrap();
    assert_eq!(
        e.store()
            .get_event(SourceKind::Claude, "k1")
            .unwrap()
            .unwrap()
            .cost_usd,
        None
    );
    assert_eq!(
        e.set_pricing(Pricing::from_models_dev_json(PRICED_M).unwrap())
            .unwrap(),
        1
    );
    assert_eq!(
        e.store()
            .get_event(SourceKind::Claude, "k1")
            .unwrap()
            .unwrap()
            .cost_usd,
        Some(1.0)
    );
}

#[test]
fn project_resolution_stops_at_home() {
    let fx = Fixture::new();
    let home = fx.dir.path().join("home");
    // A dotfiles repo at ~/.git.
    std::fs::create_dir_all(home.join(".git")).unwrap();
    let scratch = home.join("scratch/deep");
    std::fs::create_dir_all(&scratch).unwrap();
    let repo = home.join("code/repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let s = |p: &Path| p.to_string_lossy().into_owned();

    assert_eq!(resolve_project(&s(&scratch), &home), s(&scratch));
    assert_eq!(resolve_project(&s(&repo.join("src")), &home), s(&repo));
    assert_eq!(resolve_project(&s(&home), &home), s(&home));
    // Without a home boundary the dotfiles repo would claim everything.
    assert_eq!(resolve_project(&s(&scratch), Path::new("")), s(&home));

    // The engine uses `Env::home`.
    write(&fx.file("a.jsonl"), &format!("k1 1000 5 {}\n", s(&scratch)));
    let parser = FakeParser {
        kind: SourceKind::Claude,
        version: 1,
        roots: vec![fx.root()],
        calls: fx.calls.clone(),
    };
    let e = Engine::new(
        Store::open(fx.db_path()).unwrap(),
        vec![Box::new(parser)],
        Env {
            home: home.clone(),
            ..Env::default()
        },
    )
    .unwrap();
    e.ingest().unwrap();
    assert_eq!(
        e.store()
            .get_event(SourceKind::Claude, "k1")
            .unwrap()
            .unwrap()
            .project,
        Some(s(&scratch))
    );
}

#[test]
fn reader_sees_ingested_data() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 5\n");
    let e = fx.engine();
    let reader = e.reader().unwrap();
    e.ingest().unwrap();
    let total = crate::store::Queries::totals(&reader, &[SourceKind::Claude], 0, i64::MAX).unwrap();
    assert_eq!((total.events, total.tokens.input), (1, 5));
}

#[test]
fn a_late_ingest_records_a_scan_gap() {
    let fx = Fixture::new();
    let e = fx.engine();
    e.ingest().unwrap();
    let first = e.last_ingest_ms().unwrap().unwrap();
    assert_eq!(e.scan_gap(first).unwrap(), None);
    // A short pause is no gap.
    e.store()
        .set_meta(
            meta_keys::LAST_INGEST,
            &(first - 24 * 86_400_000).to_string(),
        )
        .unwrap();
    e.ingest().unwrap();
    assert_eq!(e.scan_gap(now_ms()).unwrap(), None);
    // 26 days without an ingest.
    let before = e.last_ingest_ms().unwrap().unwrap() - 26 * 86_400_000;
    e.store()
        .set_meta(meta_keys::LAST_INGEST, &before.to_string())
        .unwrap();
    e.ingest().unwrap();
    let end = e.last_ingest_ms().unwrap().unwrap();
    assert_eq!(e.scan_gap(end).unwrap(), Some((before, end)));
    // Later ingests keep it; it is reported for 30 days after it ended.
    e.ingest().unwrap();
    assert_eq!(
        e.scan_gap(end + 29 * 86_400_000).unwrap(),
        Some((before, end))
    );
    assert_eq!(e.scan_gap(end + 30 * 86_400_000).unwrap(), None);
}

#[test]
fn quick_detection_does_not_count_files() {
    let fx = Fixture::new();
    write(&fx.file("a.jsonl"), "k1 1000 5\n");
    let e = fx.engine();
    let d = e.detected_sources_with(false).unwrap();
    assert!(d[0].is_detected());
    assert!(d[0].detected_at.is_some());
    assert_eq!(d[0].file_count(), 0);
    assert_eq!(e.detected_sources().unwrap()[0].file_count(), 1);
}

#[test]
fn adopt_orphan_matches_removed_worktrees_to_known_repos() {
    let fx = Fixture::new();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let home = fx.dir.path().join("home");
    let invest = home.join("invest");
    std::fs::create_dir_all(invest.join(".git")).unwrap();
    let tool = home.join("tools/exec");
    std::fs::create_dir_all(tool.join(".git")).unwrap();
    // Two repositories named `dup`: ambiguous, never matched.
    std::fs::create_dir_all(home.join("a/dup/.git")).unwrap();
    std::fs::create_dir_all(home.join("b/dup/.git")).unwrap();
    // A plain folder is not a repository.
    std::fs::create_dir_all(home.join("notes")).unwrap();
    let bare = home.join("mirror.git");
    std::fs::create_dir_all(&bare).unwrap();
    let projects = [
        s(&invest),
        s(&tool),
        s(&home.join("a/dup")),
        s(&home.join("b/dup")),
        s(&home.join("notes")),
        s(&bare),
        s(&home),
        "/nonexistent/ghost".into(),
    ];
    let repos = RepoIndex::new(projects, &home);
    let adopt = |p: &Path| adopt_orphan(&s(p), &home, &repos);

    // Removed worktrees in the usual tool layouts, and subfolders of them.
    assert_eq!(
        adopt(&home.join(".codex/worktrees/deb1/invest")),
        Some(s(&invest))
    );
    assert_eq!(
        adopt(&home.join("conductor/workspaces/invest/madison")),
        Some(s(&invest))
    );
    assert_eq!(
        adopt(&home.join("worktree/invest/wsj/admin")),
        Some(s(&invest))
    );
    // The shallowest component wins, so a subfolder named like another repo
    // does not steal it.
    assert_eq!(adopt(&home.join("worktree/invest/exec")), Some(s(&invest)));
    // A path under another home (a renamed account), and a moved repo.
    assert_eq!(
        adopt(Path::new("/Users/someone/invest/.claude/worktrees/x")),
        Some(s(&invest))
    );
    assert_eq!(adopt(&home.join("old/exec")), Some(s(&tool)));
    // A bare repository by its name without `.git`.
    assert_eq!(adopt(&home.join("wt/mirror/feature")), Some(s(&bare)));
    // No match, ambiguous, not a repo, or the path exists.
    assert_eq!(adopt(&home.join("backpack-v2")), None);
    assert_eq!(adopt(&home.join("wt/dup/x")), None);
    assert_eq!(adopt(&home.join("wt/notes/x")), None);
    assert_eq!(adopt(&home.join("wt/ghost/x")), None);
    assert_eq!(adopt(&home.join("notes")), None);
}

#[test]
fn ingest_adopts_removed_worktrees_into_their_repo() {
    let fx = Fixture::new();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let repo = fx.dir.path().join("myrepo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let gone_wt = fx.dir.path().join("worktrees/myrepo/feature");
    let gone_other = fx.dir.path().join("worktrees/unrelated/feature");

    // The removed worktree is ingested before any row of its repository
    // exists; it is adopted at the end of the same run.
    write(
        &fx.file("a.jsonl"),
        &format!(
            "k1 1000 5 {}\nk2 1000 5 {}\nk3 1000 5 {}\n",
            s(&gone_wt),
            s(&repo),
            s(&gone_other)
        ),
    );
    let e = fx.engine();
    e.ingest().unwrap();
    let get = |k| e.store().get_event(SourceKind::Claude, k).unwrap().unwrap();
    assert_eq!(get("k1").project, Some(s(&repo)));
    assert_eq!(get("k1").cwd, Some(s(&gone_wt)));
    assert_eq!(get("k2").project, Some(s(&repo)));
    assert_eq!(get("k3").project, Some(s(&gone_other)));
}

#[test]
fn throwaway_workspaces_resolve_to_shared_buckets() {
    let fx = Fixture::new();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let home = fx.dir.path().join("home");
    let chat = home.join("Documents/Codex/2026-10-12/design-a-backpack");
    std::fs::create_dir_all(chat.join("work/.git")).unwrap();
    let claude = home.join("Library/Application Support/Claude");
    let scratch = claude.join("local-agent-mode-sessions/a/b/local_1/outputs");

    assert_eq!(resolve_project(&s(&chat), &home), CODEX_CHATS_PROJECT);
    // Even a repository inside a chat folder, and a removed chat folder.
    assert_eq!(
        resolve_project(&s(&chat.join("work")), &home),
        CODEX_CHATS_PROJECT
    );
    assert_eq!(
        resolve_project(&s(&home.join("Documents/Codex/gone/x")), &home),
        CODEX_CHATS_PROJECT
    );
    assert_eq!(resolve_project(&s(&scratch), &home), CLAUDE_SCRATCH_PROJECT);
    assert_eq!(
        resolve_project(&s(&claude.join("scratch-workspaces/x")), &home),
        CLAUDE_SCRATCH_PROJECT
    );
    // Not the Codex folder itself, a look-alike name, or without a home.
    let codex = home.join("Documents/Codex");
    assert_eq!(resolve_project(&s(&codex), &home), s(&codex));
    let alike = home.join("Documents/Codex-notes");
    assert_eq!(resolve_project(&s(&alike), &home), s(&alike));
    assert_ne!(
        resolve_project(&s(&chat), Path::new("")),
        CODEX_CHATS_PROJECT
    );
}

#[test]
fn ingest_buckets_temp_dirs_and_reresolves_stored_rows() {
    let fx = Fixture::new();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let home = fx.dir.path().join("home");
    let tmp = fx.dir.path().join("tmp");
    let in_tmp = tmp.join("test-123/work");
    std::fs::create_dir_all(in_tmp.join(".git")).unwrap();
    let chat = home.join("Documents/Codex/2026-10-12/chat");
    let repo = fx.dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    write(
        &fx.file("a.jsonl"),
        &format!(
            "k1 1000 5 {}\nk2 1000 5 {}\nk3 1000 5 {}\n",
            s(&in_tmp),
            s(&chat),
            s(&repo)
        ),
    );
    let parser = FakeParser {
        kind: SourceKind::Claude,
        version: 1,
        roots: vec![fx.root()],
        calls: fx.calls.clone(),
    };
    let e = Engine::new(
        Store::open(fx.db_path()).unwrap(),
        vec![Box::new(parser)],
        Env {
            home: home.clone(),
            temp_dirs: vec![tmp.clone()],
            ..Env::default()
        },
    )
    .unwrap();
    e.ingest().unwrap();
    let get = |k| e.store().get_event(SourceKind::Claude, k).unwrap().unwrap();
    assert_eq!(get("k1").project.as_deref(), Some(TEMP_PROJECT));
    assert_eq!(get("k2").project.as_deref(), Some(CODEX_CHATS_PROJECT));
    assert_eq!(get("k3").project, Some(s(&repo)));
    assert_eq!(get("k1").cwd, Some(s(&in_tmp)));

    // Rows stored under older rules (project = cwd) are moved into the
    // buckets by the one-time re-resolve.
    e.store()
        .exec("UPDATE usage_event SET project = cwd", [])
        .unwrap();
    e.store().delete_meta_for_test(meta_keys::PROJECT_RESOLVER);
    e.ingest().unwrap();
    assert_eq!(get("k1").project.as_deref(), Some(TEMP_PROJECT));
    assert_eq!(get("k2").project.as_deref(), Some(CODEX_CHATS_PROJECT));
    assert_eq!(get("k3").project, Some(s(&repo)));
}

#[test]
fn bucket_projects_are_never_repos_for_adoption() {
    let repos = RepoIndex::new(
        [TEMP_PROJECT.to_string(), CODEX_CHATS_PROJECT.to_string()],
        Path::new("/h"),
    );
    assert_eq!(
        adopt_orphan("/gone/(temp folders)/x", Path::new("/h"), &repos),
        None
    );
}
