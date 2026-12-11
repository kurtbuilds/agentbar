use super::*;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

/// A temp home with the Claude fixtures as `~/.claude/projects`, and a core
/// on a database inside it.
struct Fx {
    dir: tempfile::TempDir,
    core: AgentBarCore,
}

impl Fx {
    fn new() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        copy_dir(
            &Path::new(FIXTURES).join("claude/projects"),
            &home.join(".claude/projects"),
        );
        let core = Fx::open(dir.path());
        Fx { dir, core }
    }

    fn open(dir: &Path) -> AgentBarCore {
        let env = Env {
            home: dir.join("home"),
            vars: Default::default(),
        };
        AgentBarCore::open_with(
            &dir.join("data/agentbar.sqlite"),
            "Europe/Berlin",
            "0.0.0-test",
            agentbar_core::sources::all_parsers,
            env,
        )
        .unwrap()
    }

    fn finish_onboarding(&self) {
        let mut s = self.core.settings().unwrap();
        s.onboarding_completed = true;
        self.core.set_settings(s).unwrap();
    }
}

#[test]
fn nothing_is_ingested_before_onboarding() {
    let fx = Fx::new();
    let r = fx.core.ingest().unwrap();
    assert!(!r.ran);
    assert_eq!(
        fx.core
            .summary(CoreFilter::default())
            .unwrap()
            .all_time
            .events,
        0
    );
    // Sources default to enabled; the gate is onboarding.
    let sources = fx.core.detected_sources().unwrap();
    let claude = sources
        .iter()
        .find(|s| s.source == CoreSource::Claude)
        .unwrap();
    assert!(claude.enabled && claude.detected && !claude.is_new);
    assert!(claude.file_count >= 3);
    assert!(
        !sources
            .iter()
            .find(|s| s.source == CoreSource::Codex)
            .unwrap()
            .detected
    );

    fx.finish_onboarding();
    let r = fx.core.ingest().unwrap();
    assert!(r.ran && r.events_upserted > 0, "{r:?}");
    let summary = fx.core.summary(CoreFilter::default()).unwrap();
    // Upserts also count merges of duplicates (resumed sessions, streaming), so
    // there are at most as many rows as upserts.
    assert!(summary.all_time.events > 0 && summary.all_time.events <= r.events_upserted);
    assert!(summary.all_time.tokens.input > 0);
}

#[test]
fn queries_mirror_the_core() {
    let fx = Fx::new();
    fx.finish_onboarding();
    fx.core.ingest().unwrap();
    let all = CoreFilter::default();
    let daily = fx.core.daily(all.clone()).unwrap();
    assert!(!daily.is_empty());
    let total: u64 = daily.iter().map(|d| d.amount.events).sum();
    assert_eq!(total, fx.core.summary(all.clone()).unwrap().all_time.events);
    let weekly = fx.core.weekly(all.clone()).unwrap();
    assert!(weekly.iter().any(|w| !w.by_source.is_empty()));
    assert_eq!(
        fx.core
            .weekday_avg(all.clone(), CoreMetric::Cost)
            .unwrap()
            .len(),
        7
    );
    let projects = fx.core.projects(all.clone(), CoreMetric::Cost).unwrap();
    assert!(!projects.is_empty());
    let g = fx.core.gauge(all.clone(), CoreMetric::Tokens).unwrap();
    assert_eq!(g.metric, CoreMetric::Tokens);
    // A date filter and a per-source filter.
    let first = daily[0].day;
    let one_day = CoreFilter {
        since: Some(first),
        until: Some(first),
        source: Some(CoreSource::Claude),
    };
    let d = fx.core.daily(one_day.clone()).unwrap();
    assert!(d.iter().all(|p| p.day == first));
    let heat = fx.core.heatmap(one_day, CoreMetric::Cost).unwrap();
    assert!(heat.iter().all(|c| c.level <= 4));
    let bad = CoreFilter {
        since: Some(CoreDate {
            year: 2026,
            month: 2,
            day: 30,
        }),
        ..Default::default()
    };
    assert!(matches!(fx.core.daily(bad), Err(CoreError::Failed { .. })));
    assert!(fx.core.set_time_zone("Mars/Olympus".into()).is_err());
    fx.core.set_time_zone("America/New_York".into()).unwrap();
}

#[test]
fn settings_roundtrip_and_shape_queries() {
    let fx = Fx::new();
    let s = fx.core.settings().unwrap();
    assert_eq!(s.rollover_hour, 4);
    assert!(!s.onboarding_completed && s.price_refresh_enabled);
    fx.core
        .set_settings(CoreSettings {
            rollover_hour: 7,
            onboarding_completed: true,
            price_refresh_enabled: false,
            last_price_refresh_ms: Some(1),
            show_unpriced_warnings: false,
        })
        .unwrap();
    let back = fx.core.settings().unwrap();
    assert_eq!(back.rollover_hour, 7);
    assert!(back.onboarding_completed);
    assert!(!back.price_refresh_enabled && !back.show_unpriced_warnings);
    assert_eq!(back.last_price_refresh_ms, None, "owned by the core");
    let mut bad = back.clone();
    bad.rollover_hour = 24;
    assert!(fx.core.set_settings(bad).is_err());
    // A second core on the same database (the CLI, or a relaunch) agrees.
    let again = Fx::open(fx.dir.path());
    assert_eq!(again.settings().unwrap(), back);
}

#[test]
fn sources_flags_names_and_new_detection() {
    let fx = Fx::new();
    // Onboarding sees Claude; Codex is not installed and is switched off.
    fx.core.detected_sources().unwrap();
    fx.core
        .set_source_enabled(CoreSource::Codex, false)
        .unwrap();
    fx.finish_onboarding();
    std::thread::sleep(std::time::Duration::from_millis(5));
    // Codex is installed later: new, and not tracked.
    copy_dir(
        &Path::new(FIXTURES).join("codex"),
        &fx.dir.path().join("home/.codex"),
    );
    let codex = |core: &AgentBarCore| {
        core.sources()
            .unwrap()
            .into_iter()
            .find(|s| s.source == CoreSource::Codex)
            .unwrap()
    };
    let c = codex(&fx.core);
    assert!(c.detected && !c.enabled && c.is_new);
    assert_eq!(c.file_count, 0, "sources() does not count files");
    let roots = fx.core.watch_roots().unwrap();
    assert!(roots.iter().all(|r| !r.contains(".codex")), "{roots:?}");
    fx.core.ingest().unwrap();
    assert_eq!(codex(&fx.core).stored_events, 0);
    // Turned on: tracked and no longer new, even if turned off again.
    fx.core.set_source_enabled(CoreSource::Codex, true).unwrap();
    assert!(
        fx.core
            .watch_roots()
            .unwrap()
            .iter()
            .any(|r| r.contains(".codex"))
    );
    fx.core.ingest().unwrap();
    assert!(codex(&fx.core).stored_events > 0);
    fx.core
        .set_source_enabled(CoreSource::Codex, false)
        .unwrap();
    assert!(!codex(&fx.core).is_new);
    // Rename, delete.
    fx.core
        .rename_source(CoreSource::Codex, "Work Codex".into())
        .unwrap();
    assert_eq!(codex(&fx.core).display_name, "Work Codex");
    assert!(fx.core.delete_source_data(CoreSource::Codex).unwrap() > 0);
    assert_eq!(codex(&fx.core).stored_events, 0);
}

#[test]
fn queries_do_not_wait_for_the_writer() {
    let fx = Fx::new();
    fx.finish_onboarding();
    fx.core.ingest().unwrap();
    let core = Arc::new(fx.core);
    // Hold the writer as a long ingest would.
    let held = core.writer();
    let (tx, rx) = std::sync::mpsc::channel();
    let c = core.clone();
    let t = std::thread::spawn(move || {
        let events = c.summary(CoreFilter::default()).unwrap().all_time.events;
        c.sources().unwrap();
        c.settings().unwrap();
        c.archive_status(None).unwrap();
        tx.send(events).unwrap();
    });
    let events = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("queries must not wait for the writer");
    assert!(events > 0);
    drop(held);
    t.join().unwrap();
}

#[test]
fn archive_round_trip_between_two_macs() {
    let a = Fx::new();
    a.finish_onboarding();
    a.core.ingest().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let root = dest.path().join("AgentBar").to_string_lossy().into_owned();

    let local = a.core.archive_status(None).unwrap();
    assert!(!local.available && local.destination.is_empty());
    assert!(local.local_events > 0 && !local.dirty_months.is_empty());

    let push = a.core.archive_push(root.clone(), false).unwrap();
    assert!(push.rows_exported > 0);
    let st = a.core.archive_status(Some(root.clone())).unwrap();
    assert!(st.available && st.dirty_months.is_empty());
    assert_eq!(st.machines.len(), 1);
    assert!(st.machines[0].is_self);
    assert!(st.machines[0].last_push_ms.is_some());

    // A new Mac with an empty database: the restore offer, then the restore.
    let b_dir = tempfile::tempdir().unwrap();
    let b = Fx::open(b_dir.path());
    let probe = b.archive_probe(root.clone()).unwrap();
    assert!(probe.available && probe.has_archive);
    assert_eq!(probe.events, push.rows_exported);
    let st = b.archive_status(Some(root.clone())).unwrap();
    assert!(st.local_events == 0 && !st.machines.is_empty());
    let pull = b.archive_pull(root.clone()).unwrap();
    assert_eq!(pull.events_upserted, push.rows_exported);
    assert!(pull.not_local_paths.is_empty() && pull.errors.is_empty());
    assert_eq!(
        b.summary(CoreFilter::default()).unwrap().all_time.events,
        a.core
            .summary(CoreFilter::default())
            .unwrap()
            .all_time
            .events
    );

    // An unreachable destination.
    let gone = dest
        .path()
        .join("missing/AgentBar")
        .to_string_lossy()
        .into_owned();
    assert!(matches!(
        a.core.archive_push(gone.clone(), true),
        Err(CoreError::DestinationUnavailable { .. })
    ));
    assert!(!a.core.archive_probe(gone).unwrap().available);
}

#[test]
fn background_push_is_busy_while_another_process_ingests() {
    let fx = Fx::new();
    fx.finish_onboarding();
    fx.core.ingest().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let root = dest.path().join("AgentBar").to_string_lossy().into_owned();
    // Another process (the CLI) holds the ingest lock file.
    let lock_path = fx.dir.path().join("data/agentbar.sqlite.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
        .unwrap();
    lock.lock().unwrap();
    assert!(matches!(
        fx.core.archive_push(root.clone(), false),
        Err(CoreError::Busy)
    ));
    lock.unlock().unwrap();
    assert!(fx.core.archive_push(root, false).unwrap().rows_exported > 0);
}

#[test]
fn price_refresh_records_time_and_rejects_bad_data() {
    let fx = Fx::new();
    assert!(fx.core.settings().unwrap().last_price_refresh_ms.is_none());
    let json =
        r#"{"anthropic": {"models": {"claude-test-9": {"cost": {"input": 1, "output": 2}}}}}"#;
    let r = fx.core.refresh_prices(json.into()).unwrap();
    assert!(r.changed && r.models > 1);
    assert!(!fx.core.refresh_prices(json.into()).unwrap().changed);
    assert!(fx.core.settings().unwrap().last_price_refresh_ms.is_some());
    assert!(matches!(
        fx.core.refresh_prices("<html>".into()),
        Err(CoreError::Failed { .. })
    ));
}

#[test]
fn switching_destination_copies_then_pushes() {
    let a = Fx::new();
    a.finish_onboarding();
    a.core.ingest().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let path = |p: &str| dest.path().join(p).to_string_lossy().into_owned();
    assert_eq!(a.core.archive_destination().unwrap(), None);

    // Another Mac backs up to the old place.
    let b = Fx::new();
    b.finish_onboarding();
    b.core.ingest().unwrap();
    let r = b
        .core
        .set_archive_destination("old".into(), None, Some(path("old/AgentBar")))
        .unwrap();
    assert!(r.push.is_some());
    let a_rows = a.core.archive_push(path("old/AgentBar"), true).unwrap();

    // First choice: nothing to copy, this Mac's history is pushed.
    let r = a
        .core
        .set_archive_destination("old".into(), None, Some(path("old/AgentBar")))
        .unwrap();
    assert_eq!(r.copied, 0);
    assert_eq!(
        r.push.unwrap().rows_exported,
        a_rows.rows_exported,
        "own months rewritten"
    );
    assert_eq!(
        a.core.archive_destination().unwrap().as_deref(),
        Some("old")
    );

    // Switch: b's machine.json is copied, a's history re-pushed.
    let r = a
        .core
        .set_archive_destination(
            "new".into(),
            Some(path("old/AgentBar")),
            Some(path("new/AgentBar")),
        )
        .unwrap();
    assert!(r.copied >= 1, "{r:?}");
    assert!(r.push.unwrap().rows_exported > 0);
    let st = a.core.archive_status(Some(path("new/AgentBar"))).unwrap();
    assert_eq!(st.machines.len(), 2);
    assert_eq!(
        a.core.archive_destination().unwrap().as_deref(),
        Some("new")
    );

    // Not writable: nothing changes.
    let file = dest.path().join("a-file");
    std::fs::write(&file, b"").unwrap();
    let bad = file.join("AgentBar").to_string_lossy().into_owned();
    assert!(matches!(
        a.core
            .set_archive_destination("bad".into(), Some(path("new/AgentBar")), Some(bad)),
        Err(CoreError::DestinationUnavailable { .. })
    ));
    assert_eq!(
        a.core.archive_destination().unwrap().as_deref(),
        Some("new")
    );

    // Only on this Mac.
    let r = a
        .core
        .set_archive_destination("local".into(), Some(path("new/AgentBar")), None)
        .unwrap();
    assert!(r.push.is_none());
    assert_eq!(
        a.core.archive_destination().unwrap().as_deref(),
        Some("local")
    );
}

#[test]
fn icloud_placeholders_left_behind_by_a_switch_are_copied_once_downloaded() {
    let a = Fx::new();
    a.finish_onboarding();
    a.core.ingest().unwrap();
    let b = Fx::new();
    b.finish_onboarding();
    b.core.ingest().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let path = |p: &str| dest.path().join(p).to_string_lossy().into_owned();
    let (old, new) = (path("old/AgentBar"), path("new/AgentBar"));
    b.core
        .set_archive_destination("old".into(), None, Some(old.clone()))
        .unwrap();
    a.core
        .set_archive_destination("old".into(), None, Some(old.clone()))
        .unwrap();

    // iCloud evicts b's snapshots to placeholders (a stand-in: no real iCloud).
    let b_dir = Path::new(&old)
        .join("machines")
        .join(b.core.archive_status(None).unwrap().machine_id);
    let mut evicted = Vec::new();
    for entry in std::fs::read_dir(&b_dir).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if name.ends_with(".sqlite") {
            let aside = dest.path().join(&name);
            std::fs::rename(&p, &aside).unwrap();
            std::fs::write(b_dir.join(format!(".{name}.icloud")), "plist").unwrap();
            evicted.push((p, aside));
        }
    }
    assert!(!evicted.is_empty());
    let mut expected: Vec<String> = evicted
        .iter()
        .map(|(p, _)| p.to_string_lossy().into_owned())
        .collect();
    expected.sort();
    let mut before = a.core.archive_not_local_paths(old.clone()).unwrap();
    before.sort();
    assert_eq!(before, expected);

    // The switch copies what it can and remembers the rest.
    let r = a
        .core
        .set_archive_destination("new".into(), Some(old.clone()), Some(new.clone()))
        .unwrap();
    assert_eq!(r.not_local, evicted.len() as u64);
    let mut paths = r.not_local_paths.clone();
    paths.sort();
    assert_eq!(paths, expected);
    let st = a.core.archive_status(Some(new.clone())).unwrap();
    assert_eq!(st.pending_copy, evicted.len() as u64);
    // A pull while they are still placeholders keeps them pending.
    let pull = a.core.archive_pull(new.clone()).unwrap();
    assert_eq!(pull.pending_copied, 0);
    assert_eq!(pull.pending_copy_paths.len(), evicted.len());
    // Nothing was removed from the old destination.
    for (p, _) in &evicted {
        let name = p.file_name().unwrap().to_string_lossy();
        assert!(p.with_file_name(format!(".{name}.icloud")).exists());
    }

    // iCloud downloads them: the next pull copies and imports them.
    for (p, aside) in &evicted {
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        std::fs::rename(aside, p).unwrap();
        std::fs::remove_file(p.with_file_name(format!(".{name}.icloud"))).unwrap();
    }
    let pull = a.core.archive_pull(new.clone()).unwrap();
    assert_eq!(pull.pending_copied, evicted.len() as u64);
    assert!(pull.pending_copy_paths.is_empty() && pull.errors.is_empty());
    assert_eq!(pull.files_imported, evicted.len() as u64);
    assert_eq!(
        a.core
            .archive_status(Some(new.clone()))
            .unwrap()
            .pending_copy,
        0
    );
    for (p, _) in &evicted {
        let key = p.strip_prefix(&old).unwrap();
        assert!(Path::new(&new).join(key).exists());
    }
}
