use super::super::tests::{DEC, Mac, NOV, ev, folder};
use super::*;
use crate::archive::{FolderSink, snapshot_key};
use crate::model::SourceKind;
use crate::query::{Filter, Summary};
use crate::time::DayBoundary;

fn summary(mac: &Mac) -> Summary {
    let b = DayBoundary::new(chrono_tz::UTC, 4);
    let now = DEC + 30 * 86_400_000;
    mac.engine
        .reader()
        .unwrap()
        .summary(&Filter::default(), &b, now)
        .unwrap()
}

fn owner(mac: &Mac, key: &str) -> String {
    let row = mac.store().get_event(SourceKind::Claude, key).unwrap();
    row.unwrap().origin_machine.unwrap()
}

/// Keys in `mac`'s snapshot of 2023-11, as stored in `sink`.
fn exported(sink: &FolderSink, mac: &Mac) -> Vec<String> {
    let path = sink.root().join(snapshot_key(&mac.id(), "2023-11"));
    let snap = read_snapshot(&path, &mac.id(), "2023-11", DEC).unwrap();
    let mut keys: Vec<String> = snap.events.into_iter().map(|e| e.event.dedup_key).collect();
    keys.sort();
    keys
}

/// Two Macs each with a chat synced to both, plus one chat of their own.
fn two_macs() -> (Mac, Mac) {
    let a = Mac::new();
    let b = Mac::new();
    a.log("chat.jsonl", "shared-1 1000 5\nshared-2 2000 6\n");
    a.log("only-a.jsonl", "only-a 3000 7\n");
    b.log("chat.jsonl", "shared-1 1000 5\nshared-2 2000 6\n");
    b.log("only-b.jsonl", "only-b 4000 8\n");
    a.engine.ingest().unwrap();
    b.engine.ingest().unwrap();
    (a, b)
}

#[test]
fn a_chat_on_two_macs_counts_once() {
    let (_d, sink) = folder();
    let (a, b) = two_macs();
    a.push(&sink).unwrap();
    b.push(&sink).unwrap();
    let ra = a.pull(&sink);
    let rb = b.pull(&sink);
    assert_eq!((ra.files_seen, ra.files_imported), (1, 1));
    assert_eq!((rb.files_seen, rb.files_imported), (1, 1));
    assert!(ra.errors.is_empty() && rb.errors.is_empty());
    // Each Mac gains the other's own chat; the smaller id also takes over
    // the two shared rows on the Mac that had them first.
    assert_eq!(ra.events_upserted + rb.events_upserted, 1 + 1 + 2);
    for mac in [&a, &b] {
        assert_eq!(mac.store().event_count(None).unwrap(), 4);
        assert_eq!(summary(mac).all_time.tokens.input, 5 + 6 + 7 + 8);
    }
    assert_eq!(summary(&a), summary(&b));

    // Both claim the shared chat; they agree on the smaller id as its owner.
    let small = a.id().min(b.id());
    for mac in [&a, &b] {
        assert_eq!(owner(mac, "shared-1"), small);
        assert_eq!(owner(mac, "only-a"), a.id());
        assert_eq!(owner(mac, "only-b"), b.id());
    }
    // After the next push, only the owner exports it.
    a.push(&sink).unwrap();
    b.push(&sink).unwrap();
    let (winner, loser, own) = if small == a.id() {
        (&a, &b, "only-b")
    } else {
        (&b, &a, "only-a")
    };
    assert!(exported(&sink, winner).contains(&"shared-1".to_string()));
    assert_eq!(exported(&sink, loser), [own]);
    // A third Mac restoring from the archive still sees everything once.
    let c = Mac::new();
    let rc = c.pull(&sink);
    assert_eq!(rc.files_imported, 2);
    assert_eq!(summary(&c), summary(&a));
}

#[test]
fn reimport_is_a_no_op() {
    let (_d, sink) = folder();
    let (a, b) = two_macs();
    a.push(&sink).unwrap();
    b.pull(&sink);
    let again = b.pull(&sink);
    assert_eq!(again.files_seen, 1);
    assert_eq!(again.files_unchanged, 1);
    assert_eq!((again.files_imported, again.events_upserted), (0, 0));
    // Forced: forget what was pulled and import everything again.
    b.store().exec("DELETE FROM archive_file", []).unwrap();
    let forced = b.pull(&sink);
    assert_eq!(forced.files_imported, 1);
    assert_eq!(forced.events_upserted, 0);
    // Importing did not dirty B's months beyond its own changes.
    let st = b.engine.archive_status(&sink).unwrap();
    assert!(st.last_pull_ms.is_some());
    assert_eq!(st.import_errors, []);
}

#[test]
fn restore_after_losing_the_db_reproduces_the_totals() {
    let (_d, sink) = folder();
    let a = Mac::new();
    a.log("one.jsonl", "k1 1000 5\nk2 2000 6\n");
    a.log("dec.jsonl", &format!("k3 {} 7\n", DEC - NOV));
    a.engine.ingest().unwrap();
    a.push(&sink).unwrap();
    // Claude Code deletes an old transcript; the archive still has it.
    std::fs::remove_file(a.dir.path().join("logs/one.jsonl")).unwrap();
    let before = summary(&a);
    let old_id = a.id();

    let a = a.lose_db();
    assert_ne!(a.id(), old_id, "a restored Mac gets a new id");
    let st = a.engine.archive_status(&sink).unwrap();
    assert_eq!(st.local_events, 0);
    assert_eq!(st.machines.len(), 1, "offer a restore");
    let r = a.pull(&sink);
    assert_eq!(r.files_imported, 2, "its own old folder is imported");
    assert_eq!(r.events_upserted, 3);
    assert_eq!(summary(&a), before);
    // The first scan of the remaining local logs merges into restored rows.
    a.engine.ingest().unwrap();
    assert_eq!(summary(&a), before);
    assert_eq!(a.store().event_count(None).unwrap(), 3);
    // Rows still backed by a log are claimed back; the rest stay with the
    // old id's folder unless the new id is smaller.
    let k3 = a.store().get_event(SourceKind::Claude, "k3").unwrap();
    assert_eq!(
        k3.unwrap().origin_machine.unwrap(),
        old_id.clone().min(a.id())
    );
    assert_eq!(owner(&a, "k1"), old_id);
}

#[test]
fn corrupt_and_partial_snapshots_are_reported_not_fatal() {
    let (_d, sink) = folder();
    let (a, b) = two_macs();
    a.push(&sink).unwrap();
    let good = sink.root().join(snapshot_key(&a.id(), "2023-11"));
    // A file that is not SQLite, and a truncated copy of a real snapshot.
    let garbage = sink.root().join(snapshot_key("bad-mac", "2023-11"));
    std::fs::create_dir_all(garbage.parent().unwrap()).unwrap();
    std::fs::write(&garbage, b"definitely not sqlite").unwrap();
    let bytes = std::fs::read(&good).unwrap();
    let partial = sink.root().join(snapshot_key("bad-mac", "2023-12"));
    std::fs::write(&partial, &bytes[..bytes.len() / 2]).unwrap();
    // A valid snapshot copied into the wrong machine's folder.
    let misfiled = sink.root().join(snapshot_key("bad-mac", "2024-01"));
    std::fs::copy(&good, &misfiled).unwrap();

    let r = b.pull(&sink);
    assert_eq!(r.files_seen, 4);
    assert_eq!(r.files_imported, 1);
    assert_eq!(b.store().event_count(None).unwrap(), 4);
    let mut bad: Vec<&str> = r.errors.iter().map(|e| e.key.as_str()).collect();
    bad.sort();
    assert_eq!(
        bad,
        [
            "machines/bad-mac/events-2023-11.sqlite",
            "machines/bad-mac/events-2023-12.sqlite",
            "machines/bad-mac/events-2024-01.sqlite"
        ]
    );
    assert!(r.errors.iter().all(|e| e.corrupt));
    let st = b.engine.archive_status(&sink).unwrap();
    assert_eq!(st.last_error, None, "the pull itself succeeded");
    assert_eq!(st.import_errors.len(), 3);
    // Not retried until the file changes.
    let r = b.pull(&sink);
    assert_eq!((r.files_unchanged, r.errors.len()), (4, 0));
    // A file that changes is retried.
    std::fs::write(&garbage, b"still not sqlite, but longer").unwrap();
    let r = b.pull(&sink);
    assert_eq!(r.errors.len(), 1);
    assert_eq!(r.errors[0].key, "machines/bad-mac/events-2023-11.sqlite");
}

#[test]
fn icloud_placeholders_are_skipped_and_retried() {
    let (_d, sink) = folder();
    let (a, b) = two_macs();
    a.push(&sink).unwrap();
    let real = sink.root().join(snapshot_key(&a.id(), "2023-11"));
    let placeholder = real.with_file_name(".events-2023-11.sqlite.icloud");
    let content = std::fs::read(&real).unwrap();
    std::fs::remove_file(&real).unwrap();
    std::fs::write(&placeholder, "plist").unwrap();
    let r = b.pull(&sink);
    assert_eq!(r.not_local, [snapshot_key(&a.id(), "2023-11")]);
    assert_eq!((r.files_imported, r.events_upserted), (0, 0));
    assert!(r.errors.is_empty());
    let st = b.engine.archive_status(&sink).unwrap();
    assert_eq!(
        st.machines.iter().find(|m| !m.is_self).unwrap().not_local,
        1
    );
    // iCloud downloads it: the next pull imports it.
    std::fs::write(&real, content).unwrap();
    std::fs::remove_file(&placeholder).unwrap();
    let r = b.pull(&sink);
    assert!(r.not_local.is_empty());
    assert_eq!(r.files_imported, 1);
    assert_eq!(b.store().event_count(None).unwrap(), 4);
}

#[test]
fn own_folder_is_not_reimported() {
    let (_d, sink) = folder();
    let a = Mac::new();
    a.store().upsert_events(&[ev("a", NOV, 1)]).unwrap();
    a.push(&sink).unwrap();
    let r = a.pull(&sink);
    assert_eq!(r.files_seen, 0);
}

#[test]
fn unavailable_destination_fails_the_pull() {
    let dir = tempfile::tempdir().unwrap();
    let off = FolderSink::new(dir.path().join("off/AgentBar"));
    let a = Mac::new();
    let err = a.engine.archive_pull(&off).unwrap_err();
    assert!(matches!(err, ArchiveError::Unavailable(_)));
    let st = a.engine.archive_status(&off).unwrap();
    assert_eq!(st.last_pull_ms, None);
    assert!(st.last_error.is_some());
}

#[test]
fn snapshots_rewritten_during_a_pull_are_never_read_partially() {
    let (_d, sink) = folder();
    let a = Mac::new();
    let rows: Vec<_> = (0..2_000)
        .map(|i| ev(&format!("k{i}"), NOV + i, 1))
        .collect();
    a.store().upsert_events(&rows).unwrap();
    a.push(&sink).unwrap();
    let b = Mac::new();
    let writer_sink = sink.clone();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = done.clone();
    let writer = std::thread::spawn(move || {
        for round in 0..40u64 {
            // Grow every row so each push rewrites the whole month.
            let rows: Vec<_> = (0..2_000)
                .map(|i| ev(&format!("k{i}"), NOV + i, 2 + round))
                .collect();
            a.store().upsert_events(&rows).unwrap();
            a.push(&writer_sink).unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        a
    });
    let mut pulls = 0;
    while !done.load(std::sync::atomic::Ordering::SeqCst) {
        let r = b.pull(&sink);
        assert_eq!(r.errors, [], "pull {pulls} read a partial snapshot");
        pulls += 1;
    }
    let a = writer.join().unwrap();
    b.pull(&sink);
    assert!(pulls > 1);
    assert_eq!(summary(&b).all_time, summary(&a).all_time);
}

/// Timing on a realistic database (~10⁵ events per year).
/// `cargo test --release -p agentbar-core bench_archive -- --ignored --nocapture`
#[test]
#[ignore = "timing; run in release with --ignored --nocapture"]
fn bench_archive_100k_events_over_12_months() {
    let (_d, sink) = folder();
    let a = Mac::new();
    let step = 365 * 86_400_000 / 100_000;
    let rows: Vec<_> = (0..100_000)
        .map(|i| {
            let key = format!("msg_{i:08}:req_{i:08}");
            ev(&key, NOV + i * step, 1_000 + i as u64)
        })
        .collect();
    a.store().upsert_events(&rows).unwrap();
    let t = std::time::Instant::now();
    let r = a.push(&sink).unwrap();
    let (months, exported) = (r.months_written.len(), r.rows_exported);
    println!(
        "first push: {months} months, {exported} rows in {:?}",
        t.elapsed()
    );
    a.store().upsert_events(&[ev("new", NOV, 1)]).unwrap();
    let t = std::time::Instant::now();
    a.push(&sink).unwrap();
    println!("incremental push (1 month): {:?}", t.elapsed());
    let t = std::time::Instant::now();
    a.push(&sink).unwrap();
    println!("push with nothing dirty: {:?}", t.elapsed());
    let objects = sink.list("machines/").unwrap();
    let size: u64 = objects.iter().map(|o| o.size).sum();
    println!("archive bytes: {size}");
    let b = Mac::new();
    let t = std::time::Instant::now();
    let r = b.pull(&sink);
    let (files, events) = (r.files_imported, r.events_upserted);
    println!(
        "restore pull: {files} files, {events} events in {:?}",
        t.elapsed()
    );
    let t = std::time::Instant::now();
    b.pull(&sink);
    println!("pull with nothing changed: {:?}", t.elapsed());
}
