use super::*;
use crate::model::UsageEvent;
use crate::store::{EventRecord, Origin, Queries};

const H: i64 = HOUR_MS;
/// 2026-11-01T00:00Z.
const T0: i64 = 1_793_491_200_000;

fn ev(key: &str, ts: i64, input: u64, project: Option<&str>) -> EventRecord {
    EventRecord {
        event: UsageEvent {
            source: SourceKind::Claude,
            dedup_key: key.into(),
            ts_ms: ts,
            model: "claude-sonnet-4-5".into(),
            session_id: Some("s1".into()),
            cwd: None,
            tokens: TokenBreakdown {
                input,
                output: 1,
                ..Default::default()
            },
        },
        project: project.map(Into::into),
        parser_version: 1,
    }
}

fn remote(name: &str, machine: &str, hour_ms: i64, input: u64, cost: f64) -> Rollup {
    Rollup {
        name: name.into(),
        machine_id: machine.into(),
        hour_ms,
        source: SourceKind::Claude,
        model: "claude-sonnet-4-5".into(),
        project: Some("/p".into()),
        tokens: TokenBreakdown {
            input,
            ..Default::default()
        },
        cost_usd: cost,
        unpriced_tokens: 0,
        events: 2,
    }
}

fn names(p: &[PendingRollup]) -> Vec<(String, bool)> {
    p.iter().map(|p| (p.name.clone(), p.delete)).collect()
}

/// Sends every pending change as the app would, successfully.
fn send_all(s: &Store) {
    for p in s.rollup_pending().unwrap() {
        if p.delete {
            s.rollup_deleted(&p.name, p.seq).unwrap();
        } else {
            for l in s.local_rollups(std::slice::from_ref(&p.name)).unwrap() {
                s.rollup_sent(&l.rollup.name, l.seq).unwrap();
            }
        }
    }
}

#[test]
fn record_names_are_stable_and_distinct() {
    let a = rollup_name("m1", T0, "claude", "sonnet", "/p");
    assert_eq!(a, rollup_name("m1", T0, "claude", "sonnet", "/p"));
    assert!(a.starts_with(&format!("m1-{T0}-")));
    assert_ne!(a, rollup_name("m1", T0, "claude", "sonnet", "/q"));
    assert_ne!(a, rollup_name("m2", T0, "claude", "sonnet", "/p"));
    // The separator keeps field boundaries apart.
    assert_ne!(
        rollup_name("m1", T0, "claude", "ab", "c"),
        rollup_name("m1", T0, "claude", "a", "bc")
    );
}

#[test]
fn new_rows_become_one_record_per_hour_and_group() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events(&[
        ev("a", T0 + 10, 100, Some("/p")),
        ev("b", T0 + H - 1, 50, Some("/p")),
        ev("c", T0 + H, 7, Some("/p")),
        ev("d", T0 + 20, 3, None),
    ])
    .unwrap();
    let pending = s.rollup_pending().unwrap();
    assert_eq!(pending.len(), 3);
    assert!(pending.iter().all(|p| !p.delete));
    let built = s
        .local_rollups(&pending.iter().map(|p| p.name.clone()).collect::<Vec<_>>())
        .unwrap();
    let first = built
        .iter()
        .find(|l| l.rollup.hour_ms == T0 && l.rollup.project.is_some())
        .unwrap();
    assert_eq!(first.rollup.tokens.input, 150);
    assert_eq!(first.rollup.tokens.output, 2);
    assert_eq!(first.rollup.events, 2);
    assert_eq!(first.rollup.machine_id, s.machine_id());
    // Unpriced rows count as unpriced tokens.
    assert_eq!(first.rollup.unpriced_tokens, 152);
    let none = built.iter().find(|l| l.rollup.project.is_none()).unwrap();
    assert_eq!(none.rollup.tokens.input, 3);
    // Pending is idempotent until sent.
    assert_eq!(names(&s.rollup_pending().unwrap()), names(&pending));
    send_all(&s);
    assert!(s.rollup_pending().unwrap().is_empty());
    assert_eq!(s.pending_rollup_count().unwrap(), 0);
}

#[test]
fn a_change_while_sending_keeps_the_group_dirty() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events(&[ev("a", T0, 100, Some("/p"))]).unwrap();
    let name = s.rollup_pending().unwrap()[0].name.clone();
    let built = s.local_rollups(std::slice::from_ref(&name)).unwrap();
    s.upsert_events(&[ev("b", T0 + 5, 1, Some("/p"))]).unwrap();
    s.rollup_sent(&name, built[0].seq).unwrap();
    let again = s.rollup_pending().unwrap();
    assert_eq!(names(&again), vec![(name.clone(), false)]);
    assert_eq!(
        s.local_rollups(std::slice::from_ref(&name)).unwrap()[0]
            .rollup
            .tokens
            .input,
        101
    );
}

#[test]
fn deleted_rows_delete_sent_records_and_drop_unsent_ones() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events(&[ev("a", T0, 100, Some("/p"))]).unwrap();
    send_all(&s);
    s.upsert_events(&[ev("b", T0 + 3 * H, 1, Some("/p"))])
        .unwrap();
    s.delete_source_data(SourceKind::Claude).unwrap();
    let pending = s.rollup_pending().unwrap();
    // The sent group is deleted; the never-sent one is simply forgotten.
    assert_eq!(pending.len(), 1);
    assert!(pending[0].delete);
    assert!(
        s.local_rollups(&[pending[0].name.clone()])
            .unwrap()
            .is_empty()
    );
    send_all(&s);
    assert!(s.rollup_pending().unwrap().is_empty());
}

#[test]
fn repricing_dirties_the_group() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events(&[ev("a", T0, 100, Some("/p"))]).unwrap();
    send_all(&s);
    s.conn()
        .execute(
            "UPDATE usage_event SET cost_usd = 1.5, price_version = 1",
            [],
        )
        .unwrap();
    let pending = s.rollup_pending().unwrap();
    assert_eq!(pending.len(), 1);
    let l = &s.local_rollups(&[pending[0].name.clone()]).unwrap()[0];
    assert_eq!(l.rollup.cost_usd, 1.5);
    assert_eq!(l.rollup.unpriced_tokens, 0);
}

#[test]
fn rows_owned_by_other_machines_are_not_uploaded() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events_from(
        &[ev("a", T0, 100, Some("/p"))],
        &Origin {
            machine: Some("other".into()),
            file: None,
        },
    )
    .unwrap();
    assert!(s.rollup_pending().unwrap().is_empty());
}

#[test]
fn remote_rollups_join_every_query() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events(&[ev("a", T0 + 60_000, 100, Some("/p"))])
        .unwrap();
    let mine = rollup_name(s.machine_id(), T0, "claude", "x", "");
    let n = s
        .apply_remote(
            &[
                remote("r1", "m2", T0, 1_000, 2.0),
                remote("r2", "m2", T0 + 2 * H, 10, 0.5),
                // This machine's own record is never applied.
                Rollup {
                    machine_id: s.machine_id().to_string(),
                    ..remote(&mine, "", T0, 5, 1.0)
                },
            ],
            &[],
            &[],
            Some(b"token-1"),
        )
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(
        s.sync_change_token().unwrap().as_deref(),
        Some(&b"token-1"[..])
    );
    let all = SourceKind::ALL;
    let t = s.totals(&all, i64::MIN, i64::MAX).unwrap();
    assert_eq!(t.tokens.input, 1_110);
    assert_eq!(t.cost_usd, 2.5);
    assert_eq!(t.events, 5);
    // Local rows are unpriced; remote rollups report none.
    assert_eq!(t.unpriced_tokens, 101);
    let buckets = s.buckets(&all, i64::MIN, i64::MAX).unwrap();
    let in_first_hour: u64 = buckets
        .iter()
        .filter(|b| (T0..T0 + H).contains(&b.start_ms))
        .map(|b| b.amount.tokens.input)
        .sum();
    assert_eq!(in_first_hour, 1_100);
    let projects = s.project_totals(&all, i64::MIN, i64::MAX).unwrap();
    let p = projects
        .iter()
        .find(|p| p.project.as_deref() == Some("/p"))
        .unwrap();
    assert_eq!(p.amount.tokens.input, 1_110);
    assert_eq!(p.sessions, 1, "only local events carry sessions");
    assert_eq!(p.last_ms, T0 + 2 * H);
    let models = s.model_totals(&all, i64::MIN, i64::MAX).unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].amount.tokens.input, 1_110);
    assert_eq!(
        s.ts_bounds(&all).unwrap(),
        Some((T0, T0 + 2 * H)),
        "bounds include remote hours"
    );
    // Deleting a remote record removes it; replacing one replaces it.
    s.apply_remote(&[remote("r1", "m2", T0, 1, 0.0)], &[], &["r2".into()], None)
        .unwrap();
    // A page without a token keeps the last one.
    assert_eq!(
        s.sync_change_token().unwrap().as_deref(),
        Some(&b"token-1"[..])
    );
    assert_eq!(
        s.totals(&all, i64::MIN, i64::MAX).unwrap().tokens.input,
        101
    );
    let machines = s.sync_machines().unwrap();
    assert_eq!(machines.len(), 1);
    assert_eq!(machines[0].machine_id, "m2");
    assert_eq!(machines[0].rollups, 1);
    assert_eq!(machines[0].info, None);
    let studio = RemoteMachine {
        machine_id: "m2".into(),
        name: "Studio".into(),
        hardware_model: "Mac16,1".into(),
        app_version: "0.1.0".into(),
        updated_ms: 5,
    };
    let me = RemoteMachine {
        machine_id: s.machine_id().to_string(),
        ..studio.clone()
    };
    s.apply_remote(&[], &[studio, me], &[], None).unwrap();
    assert_eq!(
        s.sync_machines().unwrap()[0].info.as_ref().unwrap().name,
        "Studio"
    );
    // A deleted Mac record removes the description, not the rollups.
    s.apply_remote(&[], &[], &["machine-m2".into()], None)
        .unwrap();
    assert_eq!(s.sync_machines().unwrap()[0].info, None);
    // Clearing forgets the token too, so the next download starts over.
    assert_eq!(s.clear_remote().unwrap(), 1);
    assert!(s.sync_machines().unwrap().is_empty());
    assert_eq!(s.sync_change_token().unwrap(), None);
}

#[test]
fn a_machines_rollups_replace_its_rows_from_the_old_archive() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events_from(
        &[ev("a", T0, 100, Some("/p"))],
        &Origin {
            machine: Some("m2".into()),
            file: None,
        },
    )
    .unwrap();
    s.apply_remote(&[remote("r1", "m2", T0, 100, 0.0)], &[], &[], None)
        .unwrap();
    let t = s.totals(&SourceKind::ALL, i64::MIN, i64::MAX).unwrap();
    assert_eq!(t.tokens.input, 100, "counted once");
    assert_eq!(s.event_count(None).unwrap(), 0);
}

#[test]
fn deleting_a_source_drops_its_remote_rollups() {
    let s = Store::open_in_memory().unwrap();
    s.apply_remote(&[remote("r1", "m2", T0, 100, 0.0)], &[], &[], None)
        .unwrap();
    s.delete_source_data(SourceKind::Claude).unwrap();
    assert!(s.sync_machines().unwrap().is_empty());
}

#[test]
fn reset_marks_all_history_for_upload_again() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_events(&[ev("a", T0, 1, None), ev("b", T0 + H, 1, None)])
        .unwrap();
    send_all(&s);
    assert_eq!(s.reset_sync().unwrap(), 2);
    let pending = s.rollup_pending().unwrap();
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|p| !p.delete));
}
