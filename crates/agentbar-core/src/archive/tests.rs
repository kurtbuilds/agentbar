use super::*;
use crate::model::{SourceKind, TokenBreakdown, UsageEvent};
use crate::store::{EventRecord, Origin};
use rusqlite::Connection;

/// 2023-11-14T22:13:20Z.
pub(super) const NOV: i64 = 1_700_000_000_000;
/// 2023-12-15.
pub(super) const DEC: i64 = NOV + 31 * 86_400_000;

const PRICED: &str = r#"{"anthropic": {"models": {"m": {"cost": {"input": 1, "output": 1}}}}}"#;

/// A simulated Mac: its own database and a log folder read by the ingest
/// tests' `FakeParser` (lines `<key> <ts offset from NOV> <input>`).
pub(super) struct Mac {
    pub(super) dir: tempfile::TempDir,
    pub(super) engine: Engine,
}

impl Mac {
    pub(super) fn new() -> Mac {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("logs")).unwrap();
        let engine = Mac::open(dir.path());
        Mac { dir, engine }
    }

    fn open(dir: &Path) -> Engine {
        let parser = crate::ingest::tests::FakeParser {
            kind: SourceKind::Claude,
            version: 1,
            roots: vec![dir.join("logs")],
            calls: Default::default(),
        };
        let store = Store::open(dir.join("agentbar.sqlite")).unwrap();
        Engine::new(store, vec![Box::new(parser)], Env::default()).unwrap()
    }

    /// The Mac loses its database (its logs stay).
    pub(super) fn lose_db(self) -> Mac {
        let Mac { dir, engine } = self;
        drop(engine);
        for name in [
            "agentbar.sqlite",
            "agentbar.sqlite-wal",
            "agentbar.sqlite-shm",
        ] {
            let _ = std::fs::remove_file(dir.path().join(name));
        }
        let engine = Mac::open(dir.path());
        Mac { dir, engine }
    }

    pub(super) fn log(&self, name: &str, lines: &str) {
        std::fs::write(self.dir.path().join("logs").join(name), lines).unwrap();
    }

    pub(super) fn store(&self) -> &Store {
        self.engine.store()
    }

    pub(super) fn id(&self) -> String {
        self.store().machine_id().to_string()
    }

    pub(super) fn push(&self, sink: &dyn ArchiveSink) -> Result<PushReport> {
        self.engine.archive_push(sink, &info())
    }

    pub(super) fn pull(&self, sink: &dyn ArchiveSink) -> PullReport {
        self.engine.archive_pull(sink).unwrap()
    }
}

fn info() -> MachineInfo {
    MachineInfo {
        name: "Test Mac".into(),
        hardware_model: "Mac0,0".into(),
        app_version: "0.0.0-test".into(),
    }
}

pub(super) fn ev(key: &str, ts: i64, input: u64) -> EventRecord {
    EventRecord {
        event: UsageEvent {
            source: SourceKind::Claude,
            dedup_key: key.into(),
            ts_ms: ts,
            model: "claude-sonnet-4-5".into(),
            session_id: Some("s".into()),
            cwd: Some("/synthetic/project".into()),
            tokens: TokenBreakdown {
                input,
                ..Default::default()
            },
        },
        project: Some("/synthetic/project".into()),
        parser_version: 1,
    }
}

fn foreign(machine: &str) -> Origin {
    Origin {
        machine: Some(machine.into()),
        file: None,
    }
}

pub(super) fn folder() -> (tempfile::TempDir, FolderSink) {
    let dir = tempfile::tempdir().unwrap();
    let sink = FolderSink::new(dir.path().join("AgentBar"));
    (dir, sink)
}

/// `(dedup_key, input)` rows and the meta of a snapshot file.
type SnapshotRows = (Vec<(String, i64)>, Vec<(String, String)>);

fn read_snapshot_file(path: &Path) -> SnapshotRows {
    let c = Connection::open(path).unwrap();
    let rows = c
        .prepare("SELECT dedup_key, input FROM usage_event ORDER BY dedup_key")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let meta = c
        .prepare("SELECT key, value FROM snapshot_meta ORDER BY key")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    (rows, meta)
}

fn snapshot_keys(sink: &FolderSink, mac: &Mac) -> Vec<(String, i64)> {
    let path = sink.root().join(snapshot_key(&mac.id(), "2023-11"));
    read_snapshot_file(&path).0
}

#[test]
fn snapshot_keys_roundtrip() {
    let k = snapshot_key("abc", "2026-11");
    assert_eq!(k, "machines/abc/events-2026-11.sqlite");
    assert_eq!(parse_snapshot_key(&k), Some(("abc", "2026-11")));
    for bad in [
        "machines/abc/machine.json",
        "machines//events-2026-11.sqlite",
        "machines/abc/events-2026-1.sqlite",
        "machines/abc/events-2026_11.sqlite",
        "other/abc/events-2026-11.sqlite",
    ] {
        assert_eq!(parse_snapshot_key(bad), None, "{bad}");
    }
}

#[test]
fn owned_rows_mark_their_month_dirty() {
    let mac = Mac::new();
    let s = mac.store();
    assert!(s.dirty_months().unwrap().is_empty());
    // Rows owned by another machine are not ours to back up.
    s.upsert_events_from(&[ev("theirs", NOV, 1)], &foreign("zzz"))
        .unwrap();
    assert!(s.dirty_months().unwrap().is_empty());
    s.upsert_events(&[ev("a", NOV, 1), ev("b", DEC, 1)])
        .unwrap();
    assert_eq!(s.dirty_months().unwrap(), ["2023-11", "2023-12"]);
    s.clear_dirty_month("2023-11").unwrap();
    s.clear_dirty_month("2023-12").unwrap();
    // Repricing changes only cost columns.
    let repriced = mac
        .engine
        .set_pricing(crate::Pricing::from_models_dev_json(PRICED).unwrap())
        .unwrap();
    assert_eq!(repriced, 3);
    assert!(s.dirty_months().unwrap().is_empty());
    // A change to an owned row, and handing it to a smaller id.
    s.upsert_events(&[ev("a", NOV, 5)]).unwrap();
    assert_eq!(s.dirty_months().unwrap(), ["2023-11"]);
    s.clear_dirty_month("2023-11").unwrap();
    s.upsert_events_from(&[ev("b", DEC, 1)], &foreign(""))
        .unwrap();
    assert_eq!(s.dirty_months().unwrap(), ["2023-12"]);
    s.clear_dirty_month("2023-12").unwrap();
    // Deleting stored data drops our rows from the snapshots.
    mac.engine.delete_source_data(SourceKind::Claude).unwrap();
    assert_eq!(s.dirty_months().unwrap(), ["2023-11"]);
}

#[test]
fn push_exports_only_owned_rows_of_dirty_months() {
    let mac = Mac::new();
    let (_d, sink) = folder();
    let s = mac.store();
    s.upsert_events(&[ev("a", NOV, 1), ev("b", NOV + 1, 2), ev("c", DEC, 3)])
        .unwrap();
    s.upsert_events_from(&[ev("theirs", NOV, 9)], &foreign("zzz"))
        .unwrap();
    let r = mac.push(&sink).unwrap();
    assert_eq!(r.months_written, ["2023-11", "2023-12"]);
    assert_eq!(r.rows_exported, 3);
    assert!(s.dirty_months().unwrap().is_empty());
    let id = mac.id();
    let (rows, meta) = read_snapshot_file(&sink.root().join(snapshot_key(&id, "2023-11")));
    assert_eq!(rows, [("a".to_string(), 1), ("b".to_string(), 2)]);
    let meta: std::collections::HashMap<_, _> = meta.into_iter().collect();
    assert_eq!(meta["format"], "1");
    assert_eq!(meta["machine_id"], id);
    assert_eq!(meta["month"], "2023-11");
    assert_eq!(meta["rows"], "2");
    // Snapshots are self-contained rollback-journal files.
    let mode: String = Connection::open(sink.root().join(snapshot_key(&id, "2023-12")))
        .unwrap()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    let archive_json = std::fs::read_to_string(sink.root().join(ARCHIVE_JSON)).unwrap();
    assert!(archive_json.contains("\"format\": 1"));
    assert!(s.setting(keys::LAST_PUSH_MS).unwrap().is_some());

    // Nothing dirty: nothing rewritten, but machine.json is refreshed.
    let r = mac.push(&sink).unwrap();
    assert!(r.months_written.is_empty());
    s.upsert_events(&[ev("b", NOV + 1, 7)]).unwrap();
    let r = mac.push(&sink).unwrap();
    assert_eq!(r.months_written, ["2023-11"]);
    assert_eq!(
        snapshot_keys(&sink, &mac),
        [("a".to_string(), 1), ("b".to_string(), 7)]
    );
}

#[test]
fn handed_off_rows_leave_the_snapshot() {
    let mac = Mac::new();
    let (_d, sink) = folder();
    let s = mac.store();
    s.upsert_events(&[ev("a", NOV, 1), ev("b", NOV, 1)])
        .unwrap();
    s.upsert_events(&[ev("only-dec", DEC, 1)]).unwrap();
    mac.push(&sink).unwrap();
    // "" sorts before any UUID: another machine now owns every row.
    s.upsert_events_from(&[ev("a", NOV, 1), ev("b", NOV, 1)], &foreign(""))
        .unwrap();
    let r = mac.push(&sink).unwrap();
    assert!(r.months_written.is_empty());
    assert_eq!(r.months_removed, ["2023-11"]);
    assert_eq!(r.rows_exported, 0);
    let id = mac.id();
    assert!(!sink.root().join(snapshot_key(&id, "2023-11")).exists());
    assert!(sink.root().join(snapshot_key(&id, "2023-12")).exists());
    let st = mac.engine.archive_status(&sink).unwrap();
    assert_eq!(st.machines[0].months, ["2023-12"]);
    // The last owned row goes too: the folder is emptied, machine.json
    // included, and the Mac drops out of the machine list.
    s.upsert_events_from(&[ev("only-dec", DEC, 1)], &foreign(""))
        .unwrap();
    let r = mac.push(&sink).unwrap();
    assert_eq!(r.months_removed, ["2023-12"]);
    assert!(!sink.root().join(format!("machines/{id}")).exists());
    assert!(
        mac.engine
            .archive_status(&sink)
            .unwrap()
            .machines
            .is_empty()
    );
    // A month that never had a snapshot gets no empty file.
    let mac2 = Mac::new();
    mac2.store()
        .upsert_events_from(&[ev("x", NOV, 1)], &foreign(""))
        .unwrap();
    mac2.store().upsert_events(&[ev("x", NOV, 1)]).unwrap();
    assert_eq!(mac2.store().dirty_months().unwrap(), Vec::<String>::new());
}

#[test]
fn push_on_an_empty_database_writes_nothing() {
    let mac = Mac::new();
    let (_d, sink) = folder();
    let r = mac.push(&sink).unwrap();
    assert!(r.months_written.is_empty() && r.months_removed.is_empty());
    assert!(!sink.root().exists(), "nothing to back up: no files");
    // The push still counts as a success.
    assert!(mac.store().setting(keys::LAST_PUSH_MS).unwrap().is_some());
    assert_eq!(mac.store().setting(keys::FIRST_PUSH_MS).unwrap(), None);
    // Rows imported from another machine are not this Mac's history either.
    mac.store()
        .upsert_events_from(&[ev("theirs", NOV, 1)], &foreign("zzz"))
        .unwrap();
    mac.push(&sink).unwrap();
    assert!(!sink.root().exists());
}

#[test]
fn restore_only_mac_does_not_appear_in_the_archive() {
    let (_d, sink) = folder();
    let a = Mac::new();
    a.store()
        .upsert_events(&[ev("x", NOV, 1), ev("y", DEC, 2)])
        .unwrap();
    a.push(&sink).unwrap();
    // A new Mac restores a's history and pushes, but owns no row.
    let b = Mac::new();
    assert_eq!(b.pull(&sink).events_upserted, 2);
    b.push(&sink).unwrap();
    assert!(!sink.root().join(format!("machines/{}", b.id())).exists());
    for mac in [&a, &b] {
        let st = mac.engine.archive_status(&sink).unwrap();
        let ids: Vec<_> = st.machines.iter().map(|m| m.machine_id.clone()).collect();
        assert_eq!(ids, [a.id()]);
    }
    // A third Mac is offered one Mac to restore from, with its history.
    let c = Mac::new();
    let p = c.engine.archive_probe(&sink).unwrap();
    assert!(p.has_archive());
    assert_eq!(p.machines.len(), 1);
    assert_eq!(p.machines[0].machine_id, a.id());
    assert!(p.machines[0].manifest.is_some());
    assert_eq!(p.events, 2);
    // Once b has a row of its own, it appears with that month.
    b.store().upsert_events(&[ev("b-own", DEC, 3)]).unwrap();
    b.push(&sink).unwrap();
    let st = c.engine.archive_status(&sink).unwrap();
    assert_eq!(st.machines.len(), 2);
    let bm = st.machines.iter().find(|m| m.machine_id == b.id()).unwrap();
    assert_eq!(bm.months, ["2023-12"]);
    assert!(bm.manifest.is_some());
    assert_eq!(c.engine.archive_probe(&sink).unwrap().events, 3);
}

#[test]
fn legacy_empty_machine_folders_are_ignored_and_cleaned_up() {
    let (_d, sink) = folder();
    let a = Mac::new();
    a.store().upsert_events(&[ev("x", NOV, 1)]).unwrap();
    a.push(&sink).unwrap();
    // An earlier version wrote machine.json for a Mac with no history ...
    let ghost = "00000000-0000-4000-8000-000000000000";
    let manifest = MachineManifest {
        format: ARCHIVE_FORMAT,
        machine_id: ghost.into(),
        name: "Ghost".into(),
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    write_json(&sink, dir.path(), &machine_json_key(ghost), &manifest).unwrap();
    // ... and rewrote a snapshot empty once its rows moved to another Mac.
    let b = Mac::new();
    b.store().upsert_events(&[ev("y", NOV, 1)]).unwrap();
    b.push(&sink).unwrap();
    b.store()
        .upsert_events_from(&[ev("y", NOV, 1)], &foreign(""))
        .unwrap();
    b.store().clear_dirty_month("2023-11").unwrap();
    let empty = dir.path().join("empty.sqlite");
    b.store().export_month("2023-11", &empty, NOV).unwrap();
    sink.put_atomic(&snapshot_key(&b.id(), "2023-11"), &empty)
        .unwrap();

    // Status leaves out the folder without snapshots; the probe also leaves
    // out the Mac whose only snapshot is empty.
    let c = Mac::new();
    let st = c.engine.archive_status(&sink).unwrap();
    let mut ids: Vec<_> = st.machines.iter().map(|m| m.machine_id.clone()).collect();
    ids.sort();
    let mut want = vec![a.id(), b.id()];
    want.sort();
    assert_eq!(ids, want);
    let p = c.engine.archive_probe(&sink).unwrap();
    let ids: Vec<_> = p.machines.iter().map(|m| m.machine_id.clone()).collect();
    assert_eq!(ids, [a.id()]);
    assert_eq!(p.events, 1);
    // b's next push removes its stale empty snapshot and machine.json.
    let r = b.push(&sink).unwrap();
    assert_eq!(r.months_removed, ["2023-11"]);
    assert!(!sink.root().join(format!("machines/{}", b.id())).exists());
    let st = c.engine.archive_status(&sink).unwrap();
    assert_eq!(st.machines.len(), 1);
    // Nobody deletes another machine's folder.
    assert!(sink.root().join(machine_json_key(ghost)).exists());
}

#[test]
fn machine_json_records_first_and_last_push() {
    let mac = Mac::new();
    let (_d, sink) = folder();
    mac.store().upsert_events(&[ev("a", NOV, 1)]).unwrap();
    mac.push(&sink).unwrap();
    let st = mac.engine.archive_status(&sink).unwrap();
    assert!(st.available);
    assert_eq!(st.machines.len(), 1);
    let m = &st.machines[0];
    assert!(m.is_self);
    assert_eq!(m.machine_id, mac.id());
    assert_eq!(m.months, ["2023-11"]);
    let manifest = m.manifest.clone().unwrap();
    assert_eq!(manifest.name, "Test Mac");
    assert_eq!(manifest.hardware_model, "Mac0,0");
    assert_eq!(manifest.app_version, "0.0.0-test");
    let first = manifest.first_push_ms.unwrap();
    assert_eq!(manifest.last_push_ms, Some(first));
    std::thread::sleep(std::time::Duration::from_millis(5));
    mac.push(&sink).unwrap();
    let st = mac.engine.archive_status(&sink).unwrap();
    let manifest = st.machines[0].manifest.clone().unwrap();
    assert_eq!(manifest.first_push_ms, Some(first));
    assert!(manifest.last_push_ms.unwrap() > first);
    assert!(st.last_push_ms >= manifest.last_push_ms);
    assert!(st.dirty_months.is_empty());
    assert_eq!(st.last_error, None);
}

#[test]
fn unavailable_destination_is_reported_and_retried() {
    let mac = Mac::new();
    mac.store().upsert_events(&[ev("a", NOV, 1)]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let off = FolderSink::new(dir.path().join("iCloud-off/AgentBar"));
    let err = mac.push(&off).unwrap_err();
    assert!(matches!(err, ArchiveError::Unavailable(_)), "{err}");
    let st = mac.engine.archive_status(&off).unwrap();
    assert!(!st.available && st.machines.is_empty());
    assert!(st.last_error.unwrap().contains("unavailable"));
    assert!(st.last_error_ms.is_some());
    assert_eq!(st.last_push_ms, None);
    assert_eq!(st.dirty_months, ["2023-11"]);
    // The destination comes back: the month is pushed and the error cleared.
    std::fs::create_dir(dir.path().join("iCloud-off")).unwrap();
    mac.push(&off).unwrap();
    let st = mac.engine.archive_status(&off).unwrap();
    assert_eq!(st.last_error, None);
    assert!(st.dirty_months.is_empty());
}

/// A sink whose uploads of snapshots fail.
struct FailingSink(FolderSink);

impl ArchiveSink for FailingSink {
    fn describe(&self) -> String {
        self.0.describe()
    }
    fn available(&self) -> bool {
        true
    }
    fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.0.list(prefix)
    }
    fn get(&self, key: &str, dest: &Path) -> Result<GetOutcome> {
        self.0.get(key, dest)
    }
    fn put_atomic(&self, key: &str, src: &Path) -> Result<()> {
        if key.ends_with(".sqlite") {
            return Err(ArchiveError::Io {
                path: key.into(),
                source: std::io::Error::other("disk full"),
            });
        }
        self.0.put_atomic(key, src)
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.0.delete(key)
    }
}

#[test]
fn failed_upload_keeps_the_month_dirty() {
    let mac = Mac::new();
    let (_d, sink) = folder();
    mac.store().upsert_events(&[ev("a", NOV, 1)]).unwrap();
    let err = mac.push(&FailingSink(sink.clone())).unwrap_err();
    assert!(err.to_string().contains("disk full"));
    assert_eq!(mac.store().dirty_months().unwrap(), ["2023-11"]);
    mac.push(&sink).unwrap();
    assert_eq!(snapshot_keys(&sink, &mac), [("a".to_string(), 1)]);
}

#[test]
fn newer_archive_format_is_refused() {
    let mac = Mac::new();
    let (_d, sink) = folder();
    std::fs::create_dir_all(sink.root()).unwrap();
    std::fs::write(sink.root().join(ARCHIVE_JSON), r#"{"format": 2}"#).unwrap();
    mac.store().upsert_events(&[ev("a", NOV, 1)]).unwrap();
    let err = mac.push(&sink).unwrap_err();
    assert!(matches!(
        err,
        ArchiveError::FormatTooNew {
            found: 2,
            supported: 1
        }
    ));
    assert_eq!(mac.store().dirty_months().unwrap(), ["2023-11"]);
}

#[test]
fn push_waits_for_a_running_ingest() {
    let mac = Mac::new();
    let (_d, sink) = folder();
    mac.store().upsert_events(&[ev("a", NOV, 1)]).unwrap();
    let held = mac.engine.lock(true).unwrap();
    let path = mac.store().path().unwrap().to_path_buf();
    let sink2 = sink.clone();
    let t = std::thread::spawn(move || {
        let other = Engine::new(Store::open(&path).unwrap(), vec![], Env::default()).unwrap();
        other.archive_push(&sink2, &info()).unwrap()
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!t.is_finished(), "push must wait for the ingest lock");
    drop(held);
    assert_eq!(t.join().unwrap().months_written, ["2023-11"]);
}

#[test]
fn try_push_reports_busy_instead_of_waiting() {
    let mac = Mac::new();
    let (_d, sink) = folder();
    mac.store().upsert_events(&[ev("a", NOV, 1)]).unwrap();
    let path = mac.store().path().unwrap().to_path_buf();
    let other = Engine::new(Store::open(&path).unwrap(), vec![], Env::default()).unwrap();
    let held = mac.engine.lock(true).unwrap();
    let err = other.try_archive_push(&sink, &info()).unwrap_err();
    assert!(
        matches!(err, ArchiveError::Ingest(IngestError::Busy)),
        "{err}"
    );
    // Busy is not a failure of the destination: nothing is recorded.
    assert_eq!(mac.store().setting(keys::LAST_ERROR).unwrap(), None);
    drop(held);
    let r = other.try_archive_push(&sink, &info()).unwrap();
    assert_eq!(r.months_written, ["2023-11"]);
}

#[test]
fn probe_counts_other_machines_rows_without_writing() {
    let a = Mac::new();
    let (_d, sink) = folder();
    let b = Mac::new();
    // Nothing there yet: available (the parent exists), no archive, no writes.
    let p = b.engine.archive_probe(&sink).unwrap();
    assert!(p.available && !p.has_archive());
    assert!(!sink.root().exists(), "probing must not create the folder");
    a.store()
        .upsert_events(&[ev("x", NOV, 1), ev("y", NOV, 1), ev("z", DEC, 1)])
        .unwrap();
    a.push(&sink).unwrap();
    let p = b.engine.archive_probe(&sink).unwrap();
    assert!(p.has_archive());
    assert_eq!(p.machines.len(), 1);
    assert_eq!(p.events, 3);
    assert_eq!(p.not_local, 0);
    // From the pushing Mac's view, its own folder is no archive to restore.
    let own = a.engine.archive_probe(&sink).unwrap();
    assert!(!own.has_archive());
    assert_eq!(own.events, 0);
    // An unreachable destination.
    let dir = tempfile::tempdir().unwrap();
    let off = FolderSink::new(dir.path().join("missing/AgentBar"));
    let p = b.engine.archive_probe(&off).unwrap();
    assert!(!p.available && p.machines.is_empty());
}

#[test]
fn switching_destination_copies_other_macs_and_repushes_own_history() {
    let (_d1, old) = folder();
    let (_d2, new) = folder();
    let a = Mac::new();
    let b = Mac::new();
    a.store().upsert_events(&[ev("a1", NOV, 1)]).unwrap();
    b.store()
        .upsert_events(&[ev("b1", NOV, 2), ev("b2", DEC, 3)])
        .unwrap();
    a.push(&old).unwrap();
    b.push(&old).unwrap();
    // The new place already holds something of its own: it is kept.
    std::fs::create_dir_all(new.root()).unwrap();
    std::fs::write(new.root().join(ARCHIVE_JSON), r#"{"format": 1}"#).unwrap();

    let r = copy_archive(&old, &new, &b.id()).unwrap();
    // a's snapshot + machine.json; not b's own folder; archive.json kept.
    assert_eq!(r.copied, 2);
    assert_eq!(r.already_there, 1);
    assert!(r.not_local.is_empty());
    assert!(!new.root().join(format!("machines/{}", b.id())).exists());

    assert!(b.store().dirty_months().unwrap().is_empty());
    assert_eq!(b.store().mark_owned_months_dirty().unwrap(), 2);
    assert_eq!(b.store().dirty_months().unwrap(), ["2023-11", "2023-12"]);
    b.push(&new).unwrap();

    // A new Mac restoring from the new place gets everyone's history.
    let c = Mac::new();
    let pull = c.pull(&new);
    assert_eq!(pull.events_upserted, 3);
    // Copying again copies nothing.
    assert_eq!(copy_archive(&old, &new, &b.id()).unwrap().copied, 0);
}

/// A folder sink in which some keys are "evicted" like iCloud placeholders:
/// listed with `local: false`, and `get` reports `NotLocal`. Clones share the
/// evicted set, so a test can "download" a key later.
#[derive(Clone)]
struct EvictingSink {
    inner: FolderSink,
    evicted: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

impl EvictingSink {
    fn new(inner: FolderSink) -> EvictingSink {
        EvictingSink {
            inner,
            evicted: Default::default(),
        }
    }
    fn evict(&self, key: &str) {
        self.evicted.lock().unwrap().insert(key.to_string());
    }
    fn download(&self, key: &str) {
        self.evicted.lock().unwrap().remove(key);
    }
    fn is_evicted(&self, key: &str) -> bool {
        self.evicted.lock().unwrap().contains(key)
    }
}

impl ArchiveSink for EvictingSink {
    fn describe(&self) -> String {
        self.inner.describe()
    }
    fn available(&self) -> bool {
        self.inner.available()
    }
    fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        let mut all = self.inner.list(prefix)?;
        for o in &mut all {
            o.local = !self.is_evicted(&o.key);
        }
        Ok(all)
    }
    fn get(&self, key: &str, dest: &Path) -> Result<GetOutcome> {
        if self.is_evicted(key) {
            return Ok(GetOutcome::NotLocal);
        }
        self.inner.get(key, dest)
    }
    fn put_atomic(&self, key: &str, src: &Path) -> Result<()> {
        self.inner.put_atomic(key, src)
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key)
    }
}

/// Two Macs back up to `old`; `a`'s November snapshot is then evicted.
fn evicted_archive() -> (tempfile::TempDir, EvictingSink, Mac, Mac, String) {
    let (d, folder) = folder();
    let old = EvictingSink::new(folder);
    let a = Mac::new();
    let b = Mac::new();
    a.store()
        .upsert_events(&[ev("a1", NOV, 1), ev("a2", DEC, 2)])
        .unwrap();
    b.store().upsert_events(&[ev("b1", NOV, 3)]).unwrap();
    a.push(&old).unwrap();
    b.push(&old).unwrap();
    let key = snapshot_key(&a.id(), "2023-11");
    old.evict(&key);
    (d, old, a, b, key)
}

#[test]
fn placeholders_are_not_copied_and_never_removed_from_the_old_destination() {
    let (_d1, old, _a, b, key) = evicted_archive();
    let (_d2, new) = folder();
    assert_eq!(
        not_local_keys(&old, &b.id()).unwrap(),
        std::slice::from_ref(&key)
    );
    // b's own folder doesn't count: it is re-pushed from the database.
    old.evict(&snapshot_key(&b.id(), "2023-11"));
    assert_eq!(
        not_local_keys(&old, &b.id()).unwrap(),
        std::slice::from_ref(&key)
    );

    let before = old.list("").unwrap();
    let r = copy_archive(&old, &new, &b.id()).unwrap();
    assert_eq!(r.not_local, std::slice::from_ref(&key));
    // a's December snapshot + machine.json + archive.json.
    assert_eq!(r.copied, 3);
    assert!(new.list(&key).unwrap().is_empty());
    assert_eq!(old.list("").unwrap(), before);
}

#[test]
fn pending_copies_are_copied_once_downloaded() {
    let (_d1, old, _a, b, key) = evicted_archive();
    let (_d2, new) = folder();
    let r = copy_archive(&old, &new, &b.id()).unwrap();
    b.engine
        .add_pending_copy(&old.describe(), &r.not_local)
        .unwrap();
    // Remembering twice doesn't double-count.
    b.engine
        .add_pending_copy(&old.describe(), &r.not_local)
        .unwrap();
    assert_eq!(
        b.engine.pending_copies().unwrap(),
        [PendingCopy {
            from: old.describe(),
            keys: vec![key.clone()]
        }]
    );
    let open_old = {
        let old = old.clone();
        move |root: &str| -> Box<dyn ArchiveSink> {
            assert_eq!(root, old.describe());
            Box::new(old.clone())
        }
    };

    // Still a placeholder: nothing copied, still remembered.
    let p = b.engine.copy_pending(&new, &open_old).unwrap();
    assert_eq!(p.copied, 0);
    assert_eq!(p.outstanding_files(), 1);
    assert_eq!(b.engine.pending_copies().unwrap().len(), 1);
    // A new Mac restoring from the new destination misses a1 so far.
    assert_eq!(Mac::new().pull(&new).events_upserted, 1);

    // iCloud downloads it: the next pass copies it and forgets it.
    old.download(&key);
    let p = b.engine.copy_pending(&new, &open_old).unwrap();
    assert_eq!(p.copied, 1);
    assert!(p.outstanding.is_empty());
    assert!(b.engine.pending_copies().unwrap().is_empty());
    assert_eq!(Mac::new().pull(&new).events_upserted, 2);
    // Nothing left to do.
    assert_eq!(
        b.engine.copy_pending(&new, &open_old).unwrap(),
        PendingCopyReport::default()
    );
}

#[test]
fn pending_copies_survive_an_unreachable_source_and_end_when_moving_back() {
    let (_d1, old, _a, b, key) = evicted_archive();
    let (_d2, new) = folder();
    b.engine
        .add_pending_copy(&old.describe(), std::slice::from_ref(&key))
        .unwrap();
    let gone = |_: &str| -> Box<dyn ArchiveSink> {
        Box::new(FolderSink::new("/nonexistent-agentbar-test/AgentBar"))
    };
    let p = b.engine.copy_pending(&new, &gone).unwrap();
    assert_eq!(p.outstanding_files(), 1);
    assert_eq!(b.engine.pending_copies().unwrap().len(), 1);
    // Back to the old destination itself: the files are there already.
    let open_old = {
        let old = old.clone();
        move |_: &str| -> Box<dyn ArchiveSink> { Box::new(old.clone()) }
    };
    let p = b.engine.copy_pending(&old, &open_old).unwrap();
    assert!(p.outstanding.is_empty() && p.copied == 0);
    assert!(b.engine.pending_copies().unwrap().is_empty());
}
