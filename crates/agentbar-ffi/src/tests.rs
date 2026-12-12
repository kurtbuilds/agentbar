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
            ..Default::default()
        };
        AgentBarCore::open_with(
            &dir.join("data/agentbar.sqlite"),
            "Europe/Berlin",
            "0.0.0-test",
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
            tokscale_submit_enabled: true,
        })
        .unwrap();
    let back = fx.core.settings().unwrap();
    assert!(back.tokscale_submit_enabled);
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
        c.sync_status().unwrap();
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
fn sync_round_trip_between_two_macs() {
    let a = Fx::new();
    a.finish_onboarding();
    a.core.ingest().unwrap();
    let b = Fx::new();
    b.finish_onboarding();
    let st = a.core.sync_status().unwrap();
    assert!(st.pending_rollups > 0);
    assert!(st.local_events > 0);
    assert!(st.last_ingest_ms.is_some());

    // "Upload" every pending rollup of a, as CloudKit would.
    let pending = a.core.sync_pending().unwrap();
    assert!(pending.iter().all(|p| !p.delete));
    let built = a
        .core
        .sync_local_rollups(pending.iter().map(|p| p.name.clone()).collect())
        .unwrap();
    assert_eq!(built.len(), pending.len());
    for l in &built {
        a.core
            .sync_rollup_sent(l.rollup.name.clone(), l.seq)
            .unwrap();
    }
    a.core.sync_record_result(true, None).unwrap();
    let st = a.core.sync_status().unwrap();
    assert_eq!(st.pending_rollups, 0);
    assert!(st.last_send_ms.is_some());

    // b downloads them: same totals, b has no events of its own.
    let me = a.core.sync_this_machine();
    assert_eq!(me.machine_id, st.machine_id);
    let n = b
        .core
        .sync_apply_remote(
            built.iter().map(|l| l.rollup.clone()).collect(),
            vec![me.clone()],
            vec![],
            Some(vec![7, 7]),
        )
        .unwrap();
    assert_eq!(n, built.len() as u64);
    assert_eq!(b.core.sync_change_token().unwrap(), Some(vec![7, 7]));
    let sum = |c: &AgentBarCore| c.summary(CoreFilter::default()).unwrap().all_time;
    let (at, bt) = (sum(&a.core), sum(&b.core));
    assert_eq!(at.events, bt.events);
    assert_eq!(at.tokens, bt.tokens);
    assert!((at.cost_usd - bt.cost_usd).abs() < 1e-9);
    let machines = b.core.sync_status().unwrap().machines;
    assert_eq!(machines.len(), 1);
    assert_eq!(machines[0].info.as_ref().unwrap().machine_id, me.machine_id);
    // b never uploads a's rows.
    assert!(b.core.sync_pending().unwrap().is_empty());

    // Deletions of the machine record and of rollups.
    b.core
        .sync_apply_remote(
            vec![],
            vec![],
            vec![
                b.core.sync_machine_record_name(me.machine_id.clone()),
                built[0].rollup.name.clone(),
            ],
            None,
        )
        .unwrap();
    let machines = b.core.sync_status().unwrap().machines;
    assert!(machines[0].info.is_none());
    assert_eq!(machines[0].rollups, built.len() as u64 - 1);
    assert_eq!(b.core.sync_clear_remote().unwrap(), built.len() as u64 - 1);
    assert_eq!(sum(&b.core).events, 0);
    assert_eq!(b.core.sync_change_token().unwrap(), None);

    // A reset uploads everything again.
    assert!(a.core.sync_reset().unwrap() > 0);
    assert_eq!(a.core.sync_pending().unwrap().len(), pending.len());
    a.core
        .sync_record_result(false, Some("network down".into()))
        .unwrap();
    assert_eq!(
        a.core.sync_status().unwrap().last_error.as_deref(),
        Some("network down")
    );
}

#[test]
fn tokscale_submission_needs_tokscale_login() {
    let fx = Fx::new();
    fx.finish_onboarding();
    fx.core.ingest().unwrap();
    assert!(
        !fx.core.settings().unwrap().tokscale_submit_enabled,
        "off by default"
    );
    assert_eq!(fx.core.tokscale_submission().unwrap(), None);
    let st = fx.core.tokscale_status().unwrap();
    assert!(!st.signed_in && st.last_attempt_ms.is_none());

    let cfg = fx.dir.path().join("home/.config/tokscale");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("credentials.json"),
        r#"{"token":"tk_test","username":"octo","createdAt":"x"}"#,
    )
    .unwrap();
    std::fs::write(cfg.join("device.json"), r#"{"id":"dev_test"}"#).unwrap();

    let sub = fx.core.tokscale_submission().unwrap().unwrap();
    assert_eq!(sub.url, "https://tokscale.ai/api/submit");
    assert_eq!(sub.token, "tk_test");
    assert_eq!(sub.username.as_deref(), Some("octo"));
    assert_eq!(sub.device_id, "dev_test");
    assert!(sub.days > 0 && sub.total_tokens > 0);
    let body: serde_json::Value = serde_json::from_str(&sub.body).unwrap();
    assert_eq!(body["device"]["id"], "dev_test");
    assert_eq!(body["meta"]["version"], "agentbar-0.0.0-test");
    assert_eq!(
        body["summary"]["totalTokens"].as_u64(),
        Some(sub.total_tokens)
    );
    assert_eq!(
        body["contributions"].as_array().unwrap().len() as u64,
        sub.days
    );

    fx.core
        .tokscale_record_result(Some("401: Invalid API token".into()))
        .unwrap();
    let st = fx.core.tokscale_status().unwrap();
    assert!(st.signed_in);
    assert_eq!(st.username.as_deref(), Some("octo"));
    assert!(st.last_attempt_ms.is_some() && st.last_success_ms.is_none());
    assert_eq!(st.last_error.as_deref(), Some("401: Invalid API token"));
    fx.core.tokscale_record_result(None).unwrap();
    let st = fx.core.tokscale_status().unwrap();
    assert!(st.last_success_ms.is_some() && st.last_error.is_none());

    // Disabled sources are left out.
    fx.core
        .set_source_enabled(CoreSource::Claude, false)
        .unwrap();
    assert_eq!(fx.core.tokscale_submission().unwrap().unwrap().days, 0);
}
