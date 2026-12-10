use super::*;
use crate::model::{TokenBreakdown, UsageEvent};
use crate::parser::ParseOutput;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Calls = Arc<Mutex<Vec<(String, Option<Resume>)>>>;

/// Line format: `<key> <ts_ms> <input> [cwd]`. `.jsonl` = AppendOnly,
/// `.zst` = Immutable, `.db` = Rewritable with a `-wal` companion.
/// A file whose first line is `BROKEN` is a format error. State counts lines.
struct FakeParser {
    kind: SourceKind,
    version: u32,
    roots: Vec<PathBuf>,
    calls: Calls,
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
                ts_ms: f[1].parse().unwrap(),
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
    // Every new event is priced right after the run (the fake model is
    // unknown, so the cost is NULL but stamped with the table version).
    assert_eq!(r.events_repriced, 3);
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
    assert_eq!(k3.ts_ms, 3000);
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
    let wt = fx.dir.path().join("worktree");
    std::fs::create_dir_all(&wt).unwrap();
    write(&wt.join(".git"), "gitdir: elsewhere\n");
    let plain = fx.dir.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let gone = fx.dir.path().join("gone/away");

    let s = |p: &Path| p.to_string_lossy().into_owned();
    assert_eq!(resolve_project(&s(&repo.join("sub/deep"))), s(&repo));
    assert_eq!(resolve_project(&s(&repo)), s(&repo));
    assert_eq!(resolve_project(&s(&wt)), s(&wt));
    assert_eq!(resolve_project(&s(&gone)), s(&gone));
    // Outside any repo (the temp dir is not inside a git checkout).
    if !fx.dir.path().ancestors().any(|a| a.join(".git").exists()) {
        assert_eq!(resolve_project(&s(&plain)), s(&plain));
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
        (Some(1000), Some(5000))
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
    let held = IngestLock::acquire(Some(&fx.db_path())).unwrap();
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
        );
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
