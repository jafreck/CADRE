use cadre_runtime::{
    Action, Attempt, CheckFailure, Completion, Durable, Input, Outcome, Recovery, RetryPolicy,
    Scheduler, Snapshot, Task, Verification, VerificationLoop, schema::Schema,
};
use serde_json::{Value, json};

fn graph() -> Vec<Task> {
    [
        ("publish", vec![]),
        ("use", vec!["publish"]),
        ("publish/other", vec![]),
    ]
    .into_iter()
    .map(|(id, deps)| Task {
        expand: false,
        id: id.into(),
        dependencies: deps.into_iter().map(String::from).collect(),
        lane: "default".into(),
        weight: 1,
        output_schema: None,
        retry: None,
    })
    .collect()
}

fn config(snapshot: Option<Snapshot>) -> Durable {
    Durable {
        workflow_id: "release".into(),
        version: "v1".into(),
        run_key: "key".into(),
        writer: "worker".into(),
        replay_safe: vec![],
        snapshot,
        recovery: None,
    }
}

fn looping(d: Durable) -> Input {
    Input::Start {
        priority: 0,
        tasks: graph(),
        loops: vec![VerificationLoop {
            body: "publish".into(),
            repair: "repair".into(),
            max_iterations: 2,
        }],
        durable: Some(Box::new(d)),
    }
}

#[test]
fn only_the_body_is_replay_safe_and_the_final_failure_cannot_schedule_another_repair() {
    let mut d = config(None);
    d.replay_safe.push("publish".into());
    let mut s = Scheduler::default();
    save(&mut s, looping(d.clone()));
    step(&mut s, saved(1));
    let failures = vec![CheckFailure {
        index: 3,
        reason: "lint".into(),
        log: None,
        policy: None,
    }];
    let failed_check = || checked(1, json!({"failures":[]}), failures.clone());
    save(&mut s, failed_check());
    d.snapshot = Some(save(&mut s, saved(2)));
    assert!(matches!(
        &step(&mut Scheduler::default(), looping(d.clone()))[..],
        [(
            1,
            Action::Finish {
                outcome: Outcome::Uncertain { attempt, .. }
            }
        )] if attempt.callback.as_deref() == Some("repair") && attempt.iteration == Some(1)
            && attempt.operation_key == r#"["release","key","publish","repair",1]"#
    ));
    // Changing both the name and key cannot turn the interrupted repair into a safe retry.
    let mut forged = d.clone();
    let attempt = &mut forged.snapshot.as_mut().unwrap().attempts[0];
    attempt.callback = Some("publish".into());
    attempt.operation_key = r#"["release","key","publish","publish",1]"#.into();
    assert!(Scheduler::default().advance(0, looping(forged)).is_err());
    d.recovery = Some(Recovery::Invalidate {
        task: "publish".into(),
        revision: 3,
    });
    assert!(Scheduler::default().advance(0, looping(d.clone())).is_err());
    assert!(matches!(
        &step(&mut s, saved(3))[..],
        [(1, Action::Invoke { callback, failures: reports, iteration: 1, .. })]
            if callback == "repair" && reports == &failures
    ));
    save(&mut s, respond(2, json!(null)));
    d.snapshot = Some(save(&mut s, saved(4)));
    d.recovery = Some(Recovery::Invalidate {
        task: "publish".into(),
        revision: 5,
    });
    let mut s = Scheduler::default();
    let invalidated = save(&mut s, looping(d));
    assert_eq!(invalidated.rounds["publish"].len(), 1);
    save(&mut s, saved(6));
    assert!(matches!(
        &step(&mut s, saved(7))[..],
        [(1, Action::Invoke { callback, iteration: 2, durable: Some(ctx), .. })]
            if callback == "publish" && ctx.attempt.operation_key == r#"["release","key","publish","publish",2]"#
    ));
    let failed = save(&mut s, failed_check());
    assert_eq!(failed.rounds["publish"].len(), 2);
    assert!(matches!(
        &step(&mut s, saved(8))[..],
        [(
            1,
            Action::Finish {
                outcome: Outcome::Failed { .. }
            }
        )]
    ));
    assert!(s.shutdown().is_empty());
}

#[test]
fn only_a_check_can_verify_but_any_portable_value_can_be_restored() {
    let mut s = Scheduler::default();
    let launch = save(&mut s, looping(config(None)));
    let mut d = config(Some(launch));
    d.recovery = Some(Recovery::Complete {
        revision: 1,
        attempt_id: "worker:1".into(),
        value: json!({"failures":[]}),
    });
    assert!(Scheduler::default().advance(0, looping(d)).is_err());
    step(&mut s, saved(1));
    let rejected = save(&mut s, respond(1, json!({"failures":[]})));
    assert!(rejected.failure.is_some());
    assert!(rejected.outputs.is_empty());
    assert!(matches!(
        &step(&mut s, saved(2))[..],
        [(
            1,
            Action::Finish {
                outcome: Outcome::Failed { .. }
            }
        )]
    ));

    let mut s = Scheduler::default();
    save(&mut s, looping(config(None)));
    step(&mut s, saved(1));
    let value = json!({"failures":"just an ordinary result"});
    let verified = save(&mut s, checked(1, value.clone(), vec![]));
    assert_eq!(verified.outputs["publish"], value);
    let mut resumed = Scheduler::default();
    let actions = step(&mut resumed, looping(config(Some(verified))));
    assert!(matches!(
        &actions[..],
        [(1, Action::Restore { values }), (1, Action::SaveCheckpoint { .. })]
            if values[&1] == value
    ));
    assert!(matches!(
        &step(&mut resumed, saved(3))[..],
        [(1, Action::Invoke { callback, bindings, .. })]
            if callback == "use" && bindings["publish"] == 1
    ));
}

fn start(d: Durable) -> Input {
    Input::Start {
        priority: 0,
        tasks: graph(),
        loops: vec![],
        durable: Some(Box::new(d)),
    }
}

fn declared(d: Durable) -> Input {
    let mut input = start(d);
    if let Input::Start { tasks, .. } = &mut input {
        tasks[0].output_schema = Some(Schema(json!({"type": ["integer", "null"]})));
    }
    input
}

#[test]
fn invalid_declared_outputs_commit_failure_not_the_result() {
    for (value, code) in [
        (json!("123"), "INVALID_RESULT"),
        (json!(9007199254740992_u64), "NON_PORTABLE_RESULT"),
    ] {
        let mut s = Scheduler::default();
        save(&mut s, declared(config(None)));
        step(&mut s, saved(1));
        let failed = save(&mut s, receipt(1, value));
        assert!(failed.outputs.is_empty());
        assert!(failed.metadata.is_empty());
        assert!(
            failed
                .failure
                .is_some_and(|f| f.task == "publish" && f.message == code)
        );
        assert!(matches!(
            &step(&mut s, saved(2))[..],
            [(
                1,
                Action::Finish {
                    outcome: Outcome::Failed { .. }
                }
            )]
        ));
    }
}

#[test]
fn reconciliation_and_restore_enforce_the_original_declared_contract() {
    let launch = save(&mut Scheduler::default(), declared(config(None)));
    let reconcile = |value| {
        let mut d = config(Some(launch.clone()));
        d.recovery = Some(Recovery::Complete {
            revision: 1,
            attempt_id: "worker:1".into(),
            value,
        });
        declared(d)
    };
    let mut s = Scheduler::default();
    let snapshot = save(&mut s, reconcile(json!(null)));
    assert_eq!(snapshot.outputs.get("publish"), Some(&Value::Null));
    assert!(matches!(
        &step(&mut s, saved(2))[..],
        [(1, Action::Restore { values }), (1, Action::SaveCheckpoint { .. })]
            if values.get(&1) == Some(&Value::Null)
    ));
    let mut fresh = Scheduler::default();
    let wire = serde_json::to_string(&snapshot).unwrap();
    let duplicate = wire.replace(r#""publish":null"#, r#""publish":false,"publish":null"#);
    assert!(serde_json::from_str::<Snapshot>(&duplicate).is_err());
    let restored = config(Some(serde_json::from_str(&wire).unwrap()));
    assert_eq!(
        fresh.advance(0, start(restored.clone())).unwrap_err(),
        "workflow structure or policy mismatch"
    );
    for (value, code) in [
        (json!(false), "INVALID_RESULT"),
        (json!(9007199254740992_u64), "NON_PORTABLE_RESULT"),
    ] {
        let mut corrupted = snapshot.clone();
        corrupted.outputs.insert("publish".into(), value.clone());
        let input = declared(config(Some(corrupted)));
        assert_eq!(fresh.advance(0, input).unwrap_err(), code);
        assert_eq!(fresh.advance(0, reconcile(value)).unwrap_err(), code);
    }
    assert!(matches!(
        &step(&mut fresh, declared(restored))[..],
        [(1, Action::Restore { values }), (1, Action::SaveCheckpoint { .. })]
            if values.get(&1) == Some(&Value::Null)
    ));
}

#[test]
fn snapshot_size_limit_applies_to_the_whole_snapshot_not_one_frame() {
    let mut s = Scheduler::default();
    save(&mut s, start(config(None)));
    step(&mut s, saved(1));
    let value = Value::String("x".repeat(100_000));
    let snapshot = save(&mut s, respond(1, value.clone()));
    let mut fresh = Scheduler::with_snapshot_budget(150_000);
    assert!(matches!(
        &step(&mut fresh, start(config(Some(snapshot))))[..],
        [(1, Action::Restore { values }), (1, Action::SaveCheckpoint { .. })]
            if values[&1] == value
    ));
    step(&mut fresh, saved(3));
    let too_large = Value::String("x".repeat(60_000));
    assert!(matches!(
        &step(&mut fresh, respond(2, too_large))[..],
        [(1, Action::Finish { outcome: Outcome::PersistenceError { message } })]
            if message == "SNAPSHOT_TOO_LARGE"
    ));
}

fn saved(revision: u32) -> Input {
    Input::Saved {
        run: 1,
        revision,
        committed: Some(revision),
    }
}

fn respond(invocation: u32, value: Value) -> Input {
    response(invocation, value, None)
}

fn receipt(invocation: u32, value: Value) -> Input {
    let mut input = respond(invocation, value);
    if let Input::Respond {
        output: Some(out), ..
    } = &mut input
    {
        out.changes
            .insert(format!("receipt-{invocation}"), json!(true));
    }
    input
}

fn checked(invocation: u32, value: Value, failures: Vec<CheckFailure>) -> Input {
    response(
        invocation,
        value,
        Some(Verification {
            failures,
            ..Default::default()
        }),
    )
}

fn response(invocation: u32, value: Value, verification: Option<Verification>) -> Input {
    Input::Respond {
        run: 1,
        invocation,
        error: None,
        verification,
        output: Some(Completion {
            value,
            changes: Default::default(),
        }),
    }
}

fn step(s: &mut Scheduler, input: Input) -> Vec<(u32, Action)> {
    s.advance(0, input).unwrap().actions
}

fn save(s: &mut Scheduler, input: Input) -> Snapshot {
    let actions = step(s, input);
    let [
        (
            1,
            Action::SaveCheckpoint {
                expected_revision,
                snapshot,
            },
        ),
    ] = &actions[..]
    else {
        panic!("expected only a persistence barrier, got {actions:?}");
    };
    assert_eq!(*expected_revision + 1, snapshot.revision);
    *snapshot.clone()
}

#[test]
fn restoring_a_complete_graph_waits_for_every_builder_even_when_paused() {
    let start_run = |snapshot| {
        let mut tasks = graph();
        for task in &mut tasks[1..] {
            task.expand = true;
            task.dependencies = vec!["publish".into()];
        }
        Input::Start {
            priority: 0,
            tasks,
            loops: vec![],
            durable: Some(Box::new(config(snapshot))),
        }
    };
    let built = |id: &str| Input::Built {
        run: 1,
        expansion: id.into(),
        tasks: vec![],
        error: None,
    };
    let mut s = Scheduler::default();
    save(&mut s, start_run(None));
    step(&mut s, saved(1));
    save(&mut s, respond(1, json!([])));
    step(&mut s, saved(2));
    step(&mut s, built("use"));
    let actions = step(&mut s, built("publish/other"));
    let Some((_, Action::SaveCheckpoint { snapshot, .. })) = actions.last() else {
        panic!("missing joined snapshot")
    };
    assert_eq!(snapshot.outputs.len(), 1);
    assert_eq!(snapshot.expansions.len(), 2);

    let mut forged = *snapshot.clone();
    forged.failure = Some(cadre_runtime::Failure {
        task: "use".into(),
        message: "already installed".into(),
        invocation: None,
    });
    assert!(
        Scheduler::default()
            .advance(0, start_run(Some(forged)))
            .is_err()
    );

    let mut fresh = Scheduler::default();
    step(&mut fresh, start_run(Some(*snapshot.clone())));
    step(&mut fresh, Input::Pause(1));
    assert!(step(&mut fresh, built("use")).is_empty());
    assert!(matches!(&step(&mut fresh, Input::Resume(1))[..],
        [(1,Action::Build{expansion,..})] if expansion == "publish/other"));
    assert!(matches!(
        &step(&mut fresh, Input::Cancel(1))[..],
        [(
            1,
            Action::Finish {
                outcome: Outcome::Cancelled
            }
        )]
    ));
    assert!(step(&mut fresh, built("publish/other")).is_empty());

    let different = Input::Built {
        run: 1,
        expansion: "use".into(),
        tasks: vec![Task {
            id: "different".into(),
            ..graph().remove(0)
        }],
        error: None,
    };
    let error = Input::Built {
        run: 1,
        expansion: "use".into(),
        tasks: vec![],
        error: Some("local cause".into()),
    };
    for rejected in [different, error] {
        let mut changed = Scheduler::default();
        step(&mut changed, start_run(Some(*snapshot.clone())));
        assert!(matches!(&step(&mut changed, rejected)[..],
            [(1, Action::Finish { outcome: Outcome::Failed { builder: Some(id), .. } })]
            if id == "use"));
    }
}

fn expanding(d: Durable) -> Input {
    let mut input = start(d);
    if let Input::Start { tasks, .. } = &mut input {
        tasks[1].expand = true;
        for id in ["queued", "unconfirmed"] {
            tasks.push(Task {
                id: id.into(),
                ..graph().remove(0)
            });
        }
    }
    input
}

#[test]
fn builder_failure_commits_queued_and_late_receipts_and_reloads_after_reconciliation() {
    let mut s = Scheduler::default();
    s.set_lanes([("default".into(), 4)].into()).unwrap();
    save(&mut s, expanding(config(None)));
    for revision in 1..=4 {
        step(&mut s, saved(revision));
    }
    save(&mut s, respond(1, json!([])));
    assert!(matches!(&step(&mut s, saved(5))[..],
        [(1, Action::Build { expansion, .. })] if expansion == "use"));
    save(&mut s, flush(2));
    assert!(step(&mut s, receipt(3, json!(3))).is_empty());
    let failed = Input::Built {
        run: 1,
        expansion: "use".into(),
        tasks: vec![],
        error: Some("local cause".into()),
    };
    assert_eq!(
        step(&mut s, failed),
        [
            (1, Action::Cancel { invocation: 2 }),
            (1, Action::Cancel { invocation: 4 }),
        ]
    );
    assert!(matches!(
        &step(&mut s, saved(6))[..],
        [(
            1,
            Action::Flushed {
                invocation: 2,
                committed: true,
                ..
            }
        )]
    ));
    assert!(step(&mut s, receipt(2, json!(2))).is_empty());
    let checkpoint = save(&mut s, limited(4));
    assert_eq!(checkpoint.failure.as_ref().unwrap().task, "use");
    assert_eq!(checkpoint.outputs["publish/other"], 2);
    assert_eq!(checkpoint.outputs["queued"], 3);
    assert_eq!(checkpoint.metadata["receipt-2"], true);
    assert_eq!(checkpoint.metadata["receipt-3"], true);
    assert!(matches!(&checkpoint.attempts[..], [a] if a.task == "unconfirmed"));
    let terminal = step(&mut s, saved(7));
    assert!(matches!(&terminal[..],
        [(1, Action::Finish { outcome: Outcome::Failed { invocation: None, builder: Some(id), .. } })]
        if id == "use"));

    let wire = serde_json::to_vec(&checkpoint).unwrap();
    let mut d = config(Some(serde_json::from_slice(&wire).unwrap()));
    assert!(
        matches!(&step(&mut Scheduler::default(), expanding(d.clone()))[..],
        [(1, Action::Finish { outcome: Outcome::Uncertain { revision: 7, attempt, .. } })]
        if attempt == &checkpoint.attempts[0])
    );
    d.recovery = Some(Recovery::Complete {
        attempt_id: checkpoint.attempts[0].attempt_id.clone(),
        revision: 7,
        value: json!(4),
    });
    let mut restart = Scheduler::default();
    let settled = save(&mut restart, expanding(d));
    assert_eq!(step(&mut restart, saved(8)), terminal);
    assert_eq!(
        step(
            &mut Scheduler::default(),
            expanding(config(Some(settled.clone())))
        ),
        terminal
    );

    let mut missing = settled.clone();
    missing.outputs.remove("publish");
    assert!(
        Scheduler::default()
            .advance(0, expanding(config(Some(missing))))
            .is_err()
    );
    let mut retry = config(Some(settled));
    retry.recovery = Some(Recovery::Invalidate {
        task: "use".into(),
        revision: 8,
    });
    let mut restart = Scheduler::default();
    let snapshot = save(&mut restart, expanding(retry));
    assert!(snapshot.failure.is_none());
    assert!(matches!(&step(&mut restart, saved(9))[..], [
        (1, Action::Restore { .. }), (1, Action::Build { expansion, .. })
    ] if expansion == "use"));
}

fn retrying(d: Durable) -> Input {
    let mut tasks = graph();
    tasks.truncate(2);
    tasks[0].retry = Some(RetryPolicy {
        infrastructure: 1,
        corrections: 1,
        delay_ms: 10,
    });
    Input::Start {
        priority: 0,
        tasks,
        loops: vec![],
        durable: Some(Box::new(d)),
    }
}

fn limited(invocation: u32) -> Input {
    Input::AgentFailed {
        run: 1,
        invocation,
        code: "RATE_LIMITED".into(),
        retry_after_ms: Some(20),
    }
}

fn backoff(d: Durable) -> Snapshot {
    let mut s = Scheduler::default();
    save(&mut s, retrying(d));
    step(&mut s, saved(1));
    save(&mut s, limited(1))
}

#[test]
fn restart_rearms_the_full_delay_and_never_replays_an_uncertain_retry() {
    let pending = backoff(config(None));
    assert!(pending.attempts.is_empty() && pending.failure.is_none());
    let wire = serde_json::to_vec(&pending).unwrap();
    let mut d = config(Some(serde_json::from_slice(&wire).unwrap()));
    d.writer = "next".into();
    let mut s = Scheduler::default();
    assert!(s.advance(100, retrying(d)).unwrap().actions.is_empty());
    assert_eq!(s.wake_at(), Some(130));
    assert!(s.advance(129, Input::Tick).unwrap().actions.is_empty());
    let launch = s.advance(130, Input::Tick).unwrap();
    let [
        (
            1,
            Action::SaveCheckpoint {
                expected_revision: 2,
                snapshot,
            },
        ),
    ] = &launch.actions[..]
    else {
        panic!("expected retry intent only: {launch:?}")
    };
    let attempt = &attempts(snapshot)[0];
    assert_eq!(attempt.attempt_id, "next:3");
    assert_eq!(attempt.operation_key, r#"["release","key","publish"]"#);
    assert_eq!(snapshot.retries, pending.retries);
    let restart = retrying(config(Some(*snapshot.clone())));
    assert!(matches!(&step(&mut Scheduler::default(), restart)[..],
        [(1, Action::Finish {outcome: Outcome::Uncertain {attempt: interrupted, ..}})]
        if interrupted == attempt));
    assert!(s.advance(130, Input::Tick).unwrap().actions.is_empty());
    let invoked = s.advance(131, saved(3)).unwrap();
    assert!(matches!(&invoked.actions[..],
        [(1, Action::Invoke {invocation: 1, retry: Some(r), durable: Some(ctx), ..})]
        if r.code == "RATE_LIMITED" && r.infrastructure == 1 && r.corrections == 0
        && &ctx.attempt == attempt));
    let failed = s.advance(132, limited(1)).unwrap();
    assert!(
        matches!(&failed.actions[..], [(1, Action::SaveCheckpoint {snapshot, ..})]
        if snapshot.outputs.is_empty() && snapshot.failure.as_ref().is_some_and(|f| f.message == "RATE_LIMITED"))
    );
    assert!(matches!(&s.advance(133, saved(4)).unwrap().actions[..],
        [(1, Action::Finish {outcome: Outcome::Failed {invocation: Some(1), builder: None, message}})]
        if message == "RATE_LIMITED"));
    assert_eq!(s.wake_at(), None);
}

#[test]
fn retry_history_is_validated_before_dispatch_and_cannot_exceed_store_limits() {
    let pending = backoff(config(None));
    for (task, revision, code, count, delay) in [
        ("publish", 1, "RATE_LIMITED", 1, 30),
        ("publish", 4, "RATE_LIMITED", 2, 30),
        ("publish", 2, "RATE_LIMITED", 0, 30),
        ("publish", 2, "INVALID_JSON", 1, 10),
        ("publish", 2, "CANCELLED", 1, 30),
        ("publish", 2, "RATE_LIMITED", 1, 60_001),
        ("use", 2, "RATE_LIMITED", 1, 30),
    ] {
        let mut bad = pending.clone();
        bad.revision = revision;
        let mut retry = bad.retries.remove("publish").unwrap();
        retry.feedback.infrastructure = count;
        retry.feedback.code = code.into();
        retry.delay_ms = delay;
        bad.retries.insert(task.into(), retry);
        assert!(
            Scheduler::default()
                .advance(0, retrying(config(Some(bad))))
                .is_err()
        );
    }
    let mut changed = retrying(config(Some(pending.clone())));
    if let Input::Start { tasks, .. } = &mut changed {
        tasks[0].retry.as_mut().unwrap().corrections += 1;
    }
    assert_eq!(
        Scheduler::default().advance(0, changed).unwrap_err(),
        "workflow structure or policy mismatch"
    );

    for (revision, budget, error) in [
        (u32::MAX, usize::MAX, "revision exhausted"),
        (
            2,
            serde_json::to_vec(&pending).unwrap().len(),
            "SNAPSHOT_TOO_LARGE",
        ),
    ] {
        let mut saved = pending.clone();
        saved.revision = revision;
        let mut s = Scheduler::with_snapshot_budget(budget);
        assert!(step(&mut s, retrying(config(Some(saved)))).is_empty());
        assert!(matches!(&s.advance(30, Input::Tick).unwrap().actions[..],
            [(1, Action::Finish {outcome: Outcome::PersistenceError {message}})] if message == error));
        assert!(s.shutdown().is_empty());
    }
}

#[test]
fn invalidation_drops_affected_retries_but_cannot_refund_a_replay_safe_attempt() {
    let mut d = config(None);
    d.replay_safe.push("publish".into());
    let pending = backoff(d.clone());
    d.snapshot = Some(pending.clone());
    for (recovery, kept) in [
        (
            Recovery::Invalidate {
                task: "use".into(),
                revision: 2,
            },
            true,
        ),
        (
            Recovery::Invalidate {
                task: "publish".into(),
                revision: 2,
            },
            false,
        ),
    ] {
        let mut change = d.clone();
        change.recovery = Some(recovery);
        let snapshot = save(&mut Scheduler::default(), retrying(change));
        assert_eq!(snapshot.retries.contains_key("publish"), kept);
    }
    let mut s = Scheduler::default();
    step(&mut s, retrying(d.clone()));
    let launch = s.advance(30, Input::Tick).unwrap();
    let [(1, Action::SaveCheckpoint { snapshot, .. })] = &launch.actions[..] else {
        panic!()
    };
    d.snapshot = Some(*snapshot.clone());
    d.recovery = Some(Recovery::Invalidate {
        task: "publish".into(),
        revision: 3,
    });
    let invalidated = save(&mut Scheduler::default(), retrying(d));
    assert_eq!(invalidated.retries, pending.retries);
}

#[test]
fn agent_settlement_waits_for_its_flush_and_cannot_overtake_a_sibling_save() {
    let mut input = retrying(config(None));
    if let Input::Start { tasks, .. } = &mut input {
        tasks.push(graph().remove(2));
    }
    let mut s = Scheduler::default();
    s.set_lanes([("default".into(), 2)].into()).unwrap();
    save(&mut s, input);
    step(&mut s, saved(1));
    assert!(step(&mut s, flush(1)).is_empty());
    assert!(s.advance(0, limited(1)).is_err());
    step(&mut s, saved(2));
    assert!(s.advance(0, limited(1)).is_err());
    step(&mut s, saved(3));
    let sibling = save(&mut s, flush(2));
    assert!(step(&mut s, limited(1)).is_empty());
    assert!(!s.is_active(1));
    assert!(sibling.retries.is_empty());
    assert_eq!(attempts(&sibling).len(), 2);
    assert!(matches!(&step(&mut s, saved(4))[..], [
        (1, Action::Flushed {invocation: 2, committed: true, ..}),
        (1, Action::SaveCheckpoint {snapshot, ..})
    ] if snapshot.retries["publish"].feedback.infrastructure == 1
        && attempts(snapshot) == &attempts(&sibling)[1..]));
    assert!(s.advance(30, Input::Tick).unwrap().actions.is_empty());
    assert_eq!(
        s.advance(30, Input::Cancel(1)).unwrap().actions,
        [(1, Action::Cancel { invocation: 2 })]
    );
    assert!(s.advance(30, saved(5)).unwrap().actions.is_empty());
    let actions = s.advance(30, respond(2, json!(null))).unwrap().actions;
    assert!(
        matches!(&actions[..], [(1, Action::SaveCheckpoint { snapshot, .. })]
        if snapshot.attempts.is_empty() && snapshot.outputs["publish/other"].is_null())
    );
    assert_eq!(
        s.advance(30, saved(6)).unwrap().actions,
        [(
            1,
            Action::Finish {
                outcome: Outcome::Cancelled
            }
        )]
    );
    assert_eq!(s.wake_at(), None);
}

#[test]
fn launch_result_and_terminal_are_commit_barriers() {
    let mut s = Scheduler::default();
    let first = save(&mut s, start(config(None)));
    assert_eq!(first.attempts.len(), 1);
    assert!(s.advance(0, respond(1, json!(0))).is_err());
    assert!(s.advance(0, saved(2)).is_err());
    assert!(matches!(
        &step(&mut s, saved(1))[..],
        [(1, Action::Invoke { invocation: 1, .. })]
    ));
    assert!(s.advance(0, saved(1)).is_err());
    let result = save(&mut s, respond(1, Value::Null));
    assert_eq!(result.outputs.get("publish"), Some(&Value::Null));
    // The other ready task in this run cannot bypass the outstanding save.
    // A different run can use the released slot.
    let other = Input::Start {
        priority: -1,
        tasks: vec![graph().remove(0)],
        loops: vec![],
        durable: None,
    };
    assert!(matches!(
        &step(&mut s, other)[..],
        [(2, Action::Invoke { invocation: 2, .. })]
    ));
    assert!(step(&mut s, saved(2)).is_empty());
    let actions = step(
        &mut s,
        Input::Respond {
            run: 2,
            invocation: 2,
            error: None,
            output: None,
            verification: None,
        },
    );
    assert!(matches!(
        &actions[..],
        [
            (2, Action::Finish { .. }),
            (1, Action::SaveCheckpoint { .. })
        ]
    ));
    for (revision, invocation) in [(3, 3), (5, 4)] {
        assert!(matches!(
            &step(&mut s, saved(revision))[..],
            [(1, Action::Invoke { .. })]
        ));
        let snapshot = save(&mut s, respond(invocation, json!(42)));
        assert_eq!(snapshot.outputs.len() == 3, revision == 5);
        if revision == 3 {
            assert_eq!(save(&mut s, saved(4)).revision, 5);
        }
    }
    let failed = step(
        &mut s,
        Input::Saved {
            run: 1,
            revision: 6,
            committed: Some(5),
        },
    );
    assert!(matches!(
        &failed[..],
        [(
            1,
            Action::Finish {
                outcome: Outcome::PersistenceError { .. }
            }
        )]
    ));
    assert!(s.shutdown().is_empty());
}

#[test]
fn failed_flush_rejects_then_drains_active_work_before_releasing() {
    let mut s = Scheduler::default();
    save(&mut s, start(config(None)));
    step(&mut s, saved(1));
    let snapshot = save(
        &mut s,
        Input::Flush {
            run: 1,
            invocation: 1,
            changes: [("head".to_owned(), json!("abc"))].into(),
        },
    );
    assert_eq!(snapshot.metadata["head"], "abc");
    assert!(s.advance(0, respond(1, json!(0))).is_err());
    let actions = step(
        &mut s,
        Input::Saved {
            run: 1,
            revision: 2,
            committed: None,
        },
    );
    assert!(matches!(
        &actions[..],
        [
            (
                1,
                Action::Flushed {
                    committed: false,
                    ..
                }
            ),
            (1, Action::Cancel { invocation: 1 })
        ]
    ));
    assert!(step(&mut s, start(config(None))).is_empty());
    assert!(matches!(
        &step(&mut s, respond(1, json!(42)))[..],
        [
            (
                1,
                Action::Finish {
                    outcome: Outcome::PersistenceError { .. }
                }
            ),
            (2, Action::SaveCheckpoint { .. })
        ]
    ));
}

#[test]
fn replay_safe_attempt_gets_a_new_identity_but_keeps_its_operation_key() {
    let mut d = config(None);
    d.replay_safe.push("publish".into());
    let snapshot = save(&mut Scheduler::default(), start(d.clone()));
    let original = snapshot.attempts.clone();
    d.snapshot = Some(snapshot);
    d.writer = "replacement".into();
    let next = save(&mut Scheduler::default(), start(d));
    let attempts = next.attempts;
    assert_ne!(original[0].attempt_id, attempts[0].attempt_id);
    assert_eq!(original[0].operation_key, attempts[0].operation_key);
}

#[test]
fn uncertain_work_cannot_be_bypassed_by_stale_decisions_or_corrupt_snapshots() {
    let snapshot = save(&mut Scheduler::default(), start(config(None)));
    let original = config(Some(snapshot));
    let mut s = Scheduler::default();
    assert!(matches!(
        &step(&mut s, start(original.clone()))[..],
        [(
            1,
            Action::Finish {
                outcome: Outcome::Uncertain { revision: 1, .. }
            }
        )]
    ));
    for mutate in [
        |d: &mut Durable| d.version = "v2".into(),
        |d: &mut Durable| d.replay_safe.push("publish".into()),
        |d: &mut Durable| d.run_key = "other".into(),
        |d: &mut Durable| d.snapshot.as_mut().unwrap().schema_version = 99,
        |d: &mut Durable| d.snapshot.as_mut().unwrap().attempts[0].task = "use".into(),
        |d: &mut Durable| {
            d.snapshot
                .as_mut()
                .unwrap()
                .outputs
                .insert("use".into(), json!(5));
        },
        |d: &mut Durable| {
            d.recovery = Some(Recovery::Retry {
                revision: 1,
                attempt_id: "old".into(),
            })
        },
        |d: &mut Durable| {
            d.recovery = Some(Recovery::Complete {
                revision: 2,
                attempt_id: "worker:1".into(),
                value: json!(42),
            })
        },
    ] {
        let mut d = original.clone();
        mutate(&mut d);
        assert!(s.advance(0, start(d)).is_err());
    }
    assert!(s.shutdown().is_empty());
}

#[test]
fn invalidate_only_transitive_consumers_and_commit_before_resuming() {
    let mut s = Scheduler::default();
    let mut snapshot = save(&mut s, start(config(None)));
    for n in 1..=3 {
        step(&mut s, saved(2 * n - 1));
        snapshot = save(&mut s, respond(n, json!(n)));
        step(&mut s, saved(2 * n));
    }
    let mut restore = config(Some(snapshot));
    restore.recovery = Some(Recovery::Invalidate {
        task: "publish".into(),
        revision: 6,
    });
    let mut fresh = Scheduler::default();
    let invalidated = save(&mut fresh, start(restore));
    assert_eq!(
        invalidated.outputs.keys().collect::<Vec<_>>(),
        ["publish/other"]
    );
    let actions = step(&mut fresh, saved(7));
    assert!(matches!(
        &actions[..],
        [
            (1, Action::Restore { .. }),
            (
                1,
                Action::SaveCheckpoint {
                    expected_revision: 7,
                    ..
                }
            )
        ]
    ));
}

fn attempts(snapshot: &Snapshot) -> &[Attempt] {
    &snapshot.attempts
}

fn siblings(d: Durable) -> (Scheduler, Snapshot) {
    let mut s = Scheduler::default();
    s.set_lanes([("default".into(), 2)].into()).unwrap();
    let first = save(&mut s, start(d));
    let actions = step(&mut s, saved(1));
    let [
        (1, Action::Invoke { invocation: 1, .. }),
        (1, Action::SaveCheckpoint { snapshot, .. }),
    ] = &actions[..]
    else {
        panic!("expected first launch and second intent: {actions:?}")
    };
    let both = attempts(snapshot);
    assert_eq!(both.len(), 2);
    assert_eq!(both[0], attempts(&first)[0]);
    assert_ne!(both[0].attempt_id, both[1].attempt_id);
    assert!(s.is_active(1) && !s.is_active(2));
    assert!(s.advance(0, respond(2, json!(null))).is_err());
    (s, *snapshot.clone())
}

fn flush(invocation: u32) -> Input {
    Input::Flush {
        run: 1,
        invocation,
        changes: [("last".into(), json!(invocation))].into(),
    }
}

fn parallel(budget: usize) -> Scheduler {
    let mut s = Scheduler::with_snapshot_budget(budget);
    s.set_lanes([("default".into(), 3)].into()).unwrap();
    let mut input = start(config(None));
    if let Input::Start { tasks, .. } = &mut input {
        tasks[1].dependencies.clear();
    }
    save(&mut s, input);
    for revision in 1..=3 {
        step(&mut s, saved(revision));
    }
    s
}

#[test]
fn queued_completions_share_one_revision_after_a_flush() {
    let mut s = parallel(4096);
    save(&mut s, flush(1));
    assert!(step(&mut s, receipt(2, json!(2))).is_empty());
    assert!(step(&mut s, receipt(3, json!(3))).is_empty());
    assert!(matches!(&step(&mut s, saved(4))[..], [
        (1, Action::Flushed { invocation: 1, revision: 4, committed: true }),
        (1, Action::SaveCheckpoint { expected_revision: 4, snapshot }),
    ] if snapshot.outputs["use"] == 2 && snapshot.outputs["publish/other"] == 3
        && snapshot.metadata.len() == 3 && snapshot.attempts.len() == 1));
    assert!(step(&mut s, saved(5)).is_empty());
}

#[test]
fn pending_overflow_preserves_outstanding_intent_and_acknowledges_each_flush_once() {
    for overflow_flush in [false, true] {
        let mut s = parallel(4096);
        let committed = save(&mut s, flush(1));
        let large = || json!("x".repeat(2200));
        assert!(step(&mut s, respond(2, large())).is_empty());
        let overflow = if overflow_flush {
            Input::Flush {
                run: 1,
                invocation: 3,
                changes: [("large".into(), large())].into(),
            }
        } else {
            respond(3, large())
        };
        let mut expected = vec![(1, Action::Cancel { invocation: 1 })];
        if overflow_flush {
            expected.insert(
                0,
                (
                    1,
                    Action::Flushed {
                        invocation: 3,
                        revision: 4,
                        committed: false,
                    },
                ),
            );
            expected.push((1, Action::Cancel { invocation: 3 }));
        }
        assert_eq!(step(&mut s, overflow), expected);
        assert_eq!(
            step(&mut s, saved(4)),
            [(
                1,
                Action::Flushed {
                    invocation: 1,
                    revision: 4,
                    committed: true
                }
            )]
        );
        if overflow_flush {
            assert!(step(&mut s, respond(3, json!(null))).is_empty());
        }
        assert!(matches!(&step(&mut s, respond(1, json!(null)))[..],
            [(1, Action::Finish { outcome: Outcome::PersistenceError { message } })]
            if message == "PENDING_RESULTS_TOO_LARGE"));
        assert!(committed.outputs.is_empty() && committed.attempts.len() == 3);
    }
}

#[test]
fn draining_accepts_ordinary_reports_but_never_starts_a_repair_round() {
    let mut s = Scheduler::default();
    s.set_lanes([("default".into(), 2)].into()).unwrap();
    save(&mut s, looping(config(None)));
    step(&mut s, saved(1));
    step(&mut s, saved(2));
    step(&mut s, Input::Cancel(1));
    let report = |invocation| {
        checked(
            invocation,
            json!(invocation),
            vec![CheckFailure {
                index: 0,
                reason: "lint".into(),
                log: None,
                policy: None,
            }],
        )
    };
    assert!(step(&mut s, report(1)).is_empty());
    let snapshot = save(&mut s, report(2));
    assert!(snapshot.rounds.is_empty());
    assert_eq!(snapshot.outputs["publish/other"], 2);
    assert!(matches!(&snapshot.attempts[..], [a] if a.task == "publish"));
}

#[test]
fn retried_siblings_can_share_a_terminal_receipt_revision_and_reload() {
    let begin = |snapshot| {
        let mut input = start(config(snapshot));
        if let Input::Start { tasks, .. } = &mut input {
            tasks.remove(1);
            for task in tasks {
                task.retry = Some(RetryPolicy {
                    infrastructure: 1,
                    corrections: 0,
                    delay_ms: 0,
                });
            }
        }
        input
    };
    let mut s = Scheduler::default();
    s.set_lanes([("default".into(), 2)].into()).unwrap();
    save(&mut s, begin(None));
    step(&mut s, saved(1));
    step(&mut s, saved(2));
    for invocation in [1, 2] {
        step(
            &mut s,
            Input::AgentFailed {
                run: 1,
                invocation,
                code: "RATE_LIMITED".into(),
                retry_after_ms: None,
            },
        );
    }
    for revision in 3..=6 {
        step(&mut s, saved(revision));
    }
    step(&mut s, Input::Cancel(1));
    step(&mut s, respond(3, json!(3)));
    let mut snapshot = save(&mut s, respond(4, json!(4)));
    assert_eq!(snapshot.revision, 7);
    assert!(matches!(
        &step(&mut Scheduler::default(), begin(Some(snapshot.clone())))[..],
        [
            (1, Action::Restore { .. }),
            (
                1,
                Action::Finish {
                    outcome: Outcome::Completed { .. }
                }
            ),
        ]
    ));
    snapshot.revision -= 1;
    assert!(
        Scheduler::default()
            .advance(0, begin(Some(snapshot)))
            .is_err()
    );
}

#[test]
fn sibling_flushes_and_responses_wait_for_their_own_commit_in_arrival_order() {
    let (mut s, launch) = siblings(config(None));
    assert!(step(&mut s, flush(1)).is_empty());
    let mut actions = step(&mut s, saved(2));
    assert!(matches!(&actions[..], [
        (1, Action::Invoke { invocation: 2, durable: Some(ctx), .. }),
        (1, Action::SaveCheckpoint { snapshot, .. })
    ] if ctx.metadata.is_empty() && snapshot.metadata["last"] == 1 && attempts(snapshot) == attempts(&launch)));
    assert!(step(&mut s, flush(2)).is_empty());
    assert!(s.advance(0, flush(2)).is_err());
    actions = step(&mut s, saved(3));
    assert!(matches!(&actions[..], [
        (1, Action::Flushed { invocation: 1, revision: 3, committed: true }),
        (1, Action::SaveCheckpoint { snapshot, .. })
    ] if snapshot.metadata["last"] == 2 && snapshot.outputs.is_empty()));
    assert!(step(&mut s, respond(1, json!(41))).is_empty());
    assert!(s.advance(0, respond(1, json!(42))).is_err());
    actions = step(&mut s, saved(4));
    assert!(matches!(&actions[..], [
        (1, Action::Flushed { invocation: 2, revision: 4, committed: true }),
        (1, Action::SaveCheckpoint { snapshot, .. })
    ] if snapshot.outputs["publish"] == 41 && attempts(snapshot) == &attempts(&launch)[1..]));
    assert!(step(&mut s, respond(2, json!(null))).is_empty());
    let results = save(&mut s, saved(5));
    assert!(results.attempts.is_empty() && results.failure.is_none());
    assert_eq!(results.outputs.len(), 2);
    assert_eq!(attempts(&save(&mut s, saved(6)))[0].task, "use");
    assert!(matches!(&step(&mut s, saved(7))[..],
        [(1, Action::Invoke { bindings, .. })] if bindings["publish"] == 1));
    assert_eq!(save(&mut s, respond(3, json!(42))).outputs.len(), 3);
    assert!(matches!(&step(&mut s, saved(8))[..],
        [(1, Action::Finish { outcome: Outcome::Completed { outputs } })] if outputs.len() == 3));
}

#[test]
fn failed_save_rejects_both_flushes_and_only_finishes_when_both_callbacks_settle() {
    let (mut s, _) = siblings(config(None));
    step(&mut s, saved(2));
    save(&mut s, flush(1));
    assert!(step(&mut s, flush(2)).is_empty());
    let failure = Input::Saved {
        run: 1,
        revision: 3,
        committed: None,
    };
    assert!(matches!(
        &step(&mut s, failure)[..],
        [
            (
                1,
                Action::Flushed {
                    invocation: 1,
                    committed: false,
                    ..
                }
            ),
            (
                1,
                Action::Flushed {
                    invocation: 2,
                    committed: false,
                    ..
                }
            ),
            (1, Action::Cancel { invocation: 1 }),
            (1, Action::Cancel { invocation: 2 })
        ]
    ));
    assert!(step(&mut s, respond(2, json!(null))).is_empty());
    assert!(matches!(
        &step(&mut s, respond(1, json!(null)))[..],
        [(
            1,
            Action::Finish {
                outcome: Outcome::PersistenceError { .. }
            }
        )]
    ));
}

#[test]
fn a_failed_sibling_cannot_erase_an_effect_that_settled_during_cancellation() {
    let (mut s, _) = siblings(config(None));
    step(&mut s, saved(2));
    step(
        &mut s,
        Input::Respond {
            run: 1,
            invocation: 1,
            output: None,
            error: Some("failed".into()),
            verification: None,
        },
    );
    let failed = save(&mut s, respond(2, json!({"receipt": 42})));
    assert_eq!(
        failed.outputs.get("publish/other"),
        Some(&json!({"receipt":42}))
    );
    let mut restart = config(Some(failed));
    restart.recovery = Some(Recovery::Invalidate {
        task: "publish".into(),
        revision: 3,
    });
    let mut resumed = Scheduler::default();
    let retained = save(&mut resumed, start(restart));
    assert_eq!(retained.outputs["publish/other"]["receipt"], 42);
    let actions = step(&mut resumed, saved(4));
    assert!(
        matches!(&actions[..], [(1, Action::Restore{ values }), (1, Action::SaveCheckpoint{snapshot,..})]
        if values[&1]["receipt"] == 42 && attempts(snapshot)[0].task == "publish")
    );
}

#[test]
fn a_queued_receipt_survives_failure_but_a_reserved_launch_is_not_uncertain() {
    let mut input = start(config(None));
    if let Input::Start { tasks, .. } = &mut input {
        tasks.push(Task {
            id: "reserved".into(),
            ..graph().remove(0)
        });
    }
    let mut s = Scheduler::default();
    s.set_lanes([("default".into(), 3)].into()).unwrap();
    save(&mut s, input);
    step(&mut s, saved(1));
    let actions = step(&mut s, saved(2));
    assert!(
        matches!(&actions[..], [(1, Action::Invoke{invocation:2,..}),
        (1, Action::SaveCheckpoint{snapshot,..})] if snapshot.attempts.len() == 3)
    );
    assert!(
        step(
            &mut s,
            Input::Respond {
                run: 1,
                invocation: 1,
                error: Some("failed".into()),
                output: None,
                verification: None,
            }
        )
        .is_empty()
    );
    assert!(step(&mut s, respond(2, json!(42))).is_empty());
    let failed = save(&mut s, saved(3));
    assert_eq!(failed.failure.unwrap().task, "publish");
    assert_eq!(failed.outputs["publish/other"], 42);
    assert!(failed.attempts.is_empty());
}

#[test]
fn an_unsettled_sibling_requires_reconciliation_even_when_the_run_failed() {
    let (mut s, launch) = siblings(config(None));
    step(&mut s, saved(2));
    let fail = |invocation| Input::Respond {
        run: 1,
        invocation,
        output: None,
        verification: None,
        error: Some("stopped".into()),
    };
    step(&mut s, fail(1));
    let failed = save(&mut s, fail(2));
    assert_eq!(failed.failure.as_ref().unwrap().task, "publish");
    assert_eq!(failed.attempts, launch.attempts[1..]);
    let mut d = config(Some(failed));
    let mut fresh = Scheduler::default();
    assert!(matches!(&step(&mut fresh,start(d.clone()))[..],
        [(1,Action::Finish{outcome:Outcome::Uncertain{attempt,revision:3,..}})]
        if attempt == &launch.attempts[1]));
    d.recovery = Some(Recovery::Invalidate {
        task: "publish".into(),
        revision: 3,
    });
    assert!(Scheduler::default().advance(0, start(d.clone())).is_err());
    d.recovery = Some(Recovery::Complete {
        attempt_id: launch.attempts[1].attempt_id.clone(),
        revision: 3,
        value: json!(42),
    });
    let mut restart = Scheduler::default();
    let reconciled = save(&mut restart, start(d));
    assert!(reconciled.attempts.is_empty() && reconciled.failure.is_some());
    assert_eq!(reconciled.outputs["publish/other"], 42);
    assert!(matches!(&step(&mut restart, saved(4))[..],
        [(1, Action::Finish { outcome: Outcome::Failed { invocation: None, builder: None, message } })]
        if message == "stopped"));
}

#[test]
fn durable_joins_reassemble_from_leaf_references_without_spending_the_budget_twice() {
    let begin = |snapshot| {
        let mut tasks = graph();
        tasks.truncate(2);
        tasks[1].expand = true;
        Input::Start {
            priority: 0,
            tasks,
            loops: vec![],
            durable: Some(Box::new(config(snapshot))),
        }
    };
    let build = || Input::Built {
        run: 1,
        expansion: "use".into(),
        tasks: vec![graph().remove(2)],
        error: None,
    };
    let mut s = Scheduler::with_snapshot_budget(4096);
    save(&mut s, begin(None));
    step(&mut s, saved(1));
    save(&mut s, respond(1, json!(["publish/other"])));
    step(&mut s, saved(2));
    save(&mut s, build());
    save(&mut s, saved(3));
    step(&mut s, saved(4));
    let value = json!("x".repeat(2048));
    let leaf = save(&mut s, respond(2, value.clone()));
    let actions = step(&mut s, saved(leaf.revision));
    assert!(
        matches!(
            &actions[..],
            [
                (1, Action::Assemble { .. }),
                (
                    1,
                    Action::Finish {
                        outcome: Outcome::Completed { .. }
                    }
                )
            ]
        ),
        "{actions:?}"
    );
    let mut restart = Scheduler::with_snapshot_budget(4096);
    let mut actions = step(&mut restart, begin(Some(leaf)));
    actions.extend(step(&mut restart, build()));
    let [(1, Action::Restore { values }), ..] = &actions[..] else {
        panic!()
    };
    let id = values.iter().find(|(_, v)| **v == value).unwrap().0;
    assert!(
        actions.iter().any(
            |(_, a)| matches!(a,Action::Assemble{entries,..} if entries["publish/other"] == *id)
        )
    );
    assert!(matches!(
        actions.last(),
        Some((
            1,
            Action::Finish {
                outcome: Outcome::Completed { .. }
            }
        ))
    ));
}

#[test]
fn failed_sibling_stops_reserved_or_live_work_and_only_local_errors_reference_invocations() {
    for launched in [false, true] {
        let (mut s, _) = siblings(config(None));
        if launched {
            step(&mut s, saved(2));
        }
        let error = Input::Respond {
            run: 1,
            invocation: 1,
            error: Some("failed".into()),
            output: None,
            verification: None,
        };
        let actions = step(&mut s, error);
        let failed = if launched {
            assert_eq!(actions, [(1, Action::Cancel { invocation: 2 })]);
            save(&mut s, respond(2, json!(null)))
        } else {
            assert!(actions.is_empty());
            save(&mut s, saved(2))
        };
        assert!(failed.failure.is_some());
        assert_eq!(failed.outputs.contains_key("publish/other"), launched);
        assert!(failed.attempts.is_empty());
        assert!(matches!(
            &step(&mut s, saved(3))[..],
            [(
                1,
                Action::Finish {
                    outcome: Outcome::Failed {
                        invocation: Some(1),
                        ..
                    }
                }
            )]
        ));
        assert!(matches!(
            &step(&mut Scheduler::default(), start(config(Some(failed))))[..],
            [(
                1,
                Action::Finish {
                    outcome: Outcome::Failed {
                        invocation: None,
                        ..
                    }
                }
            )]
        ));
    }
}

#[test]
fn reconcile_each_interruption_once_before_an_authorized_retry_or_dependent_can_launch() {
    let (_, head) = siblings(config(None));
    let original = attempts(&head);
    let mut d = config(Some(head.clone()));
    d.writer = "second".into();
    assert!(
        matches!(&step(&mut Scheduler::default(), start(d.clone()))[..],
        [(1, Action::Finish { outcome: Outcome::Uncertain { attempt, revision: 2, .. } })]
        if attempt == &original[0])
    );
    for decision in [
        Recovery::Retry {
            revision: 2,
            attempt_id: original[1].attempt_id.clone(),
        },
        Recovery::Invalidate {
            revision: 2,
            task: original[0].task.clone(),
        },
    ] {
        d.recovery = Some(decision);
        assert!(Scheduler::default().advance(0, start(d.clone())).is_err());
    }
    d.recovery = Some(Recovery::Retry {
        revision: 2,
        attempt_id: original[0].attempt_id.clone(),
    });
    let mut s = Scheduler::default();
    let partial = save(&mut s, start(d));
    assert_eq!(partial.writer, "second");
    assert_eq!(attempts(&partial), &original[1..]);
    let uncertain = step(&mut s, saved(3));
    assert!(matches!(&uncertain[..],
        [(1, Action::Finish { outcome: Outcome::Uncertain { attempt, revision: 3, .. } })]
        if attempt == &original[1]));
    let mut d = config(Some(partial));
    d.writer = "third".into();
    assert_eq!(step(&mut Scheduler::default(), start(d.clone())), uncertain);
    let reconcile = |revision, index: usize| {
        let mut d = d.clone();
        d.recovery = Some(Recovery::Complete {
            revision,
            attempt_id: original[index].attempt_id.clone(),
            value: json!(5),
        });
        start(d)
    };
    let mut s = Scheduler::default();
    assert!(s.advance(0, reconcile(2, 1)).is_err());
    assert!(s.advance(0, reconcile(3, 0)).is_err());
    let reconciled = save(&mut s, reconcile(3, 1));
    assert_eq!(reconciled.outputs[&original[1].task], 5);
    let actions = step(&mut s, saved(4));
    let [
        (1, Action::Restore { .. }),
        (1, Action::SaveCheckpoint { snapshot, .. }),
    ] = &actions[..]
    else {
        panic!("unexpected actions: {actions:?}")
    };
    let next = &attempts(snapshot)[0];
    assert_eq!(next.operation_key, original[0].operation_key);
    assert_ne!(next.attempt_id, original[0].attempt_id);
}

#[test]
fn safe_sibling_cannot_hide_an_uncertain_effect_or_make_a_corrupt_snapshot_valid() {
    let mut d = config(None);
    d.replay_safe.push("publish".into());
    let (_, snapshot) = siblings(d.clone());
    d.snapshot = Some(snapshot);
    assert!(
        matches!(&step(&mut Scheduler::default(), start(d.clone()))[..],
        [(1, Action::Finish { outcome: Outcome::Uncertain { attempt, .. } })] if attempt.task == "publish/other")
    );
    for corrupt in [
        |a: &mut Vec<Attempt>| a[0].attempt_id.clear(),
        |a: &mut Vec<Attempt>| a[1].attempt_id = a[0].attempt_id.clone(),
        |a: &mut Vec<Attempt>| a.swap(0, 1),
        |a: &mut Vec<Attempt>| a[1].operation_key = a[0].operation_key.clone(),
    ] {
        let mut broken = d.clone();
        corrupt(&mut broken.snapshot.as_mut().unwrap().attempts);
        assert!(Scheduler::default().advance(0, start(broken)).is_err());
    }
    d.recovery = Some(Recovery::Invalidate {
        task: "publish".into(),
        revision: 2,
    });
    assert!(Scheduler::default().advance(0, start(d)).is_err());
}
