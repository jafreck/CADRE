use cadre_runtime::{
    Action, CheckFailure, Completion, Durable, Input, Outcome, Recovery, Scheduler, Snapshot,
    State, Task, Verification, VerificationLoop, schema::Schema,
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
        id: id.into(),
        dependencies: deps.into_iter().map(String::from).collect(),
        output_schema: None,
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
    let State::Running { attempt } = &mut forged.snapshot.as_mut().unwrap().state else {
        panic!()
    };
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
    assert!(matches!(rejected.state, State::Failed { .. }));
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
        let failed = save(&mut s, respond(1, value));
        assert!(failed.outputs.is_empty());
        assert!(matches!(failed.state, State::Failed { task, message }
            if task == "publish" && message == code));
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

fn checked(invocation: u32, value: Value, failures: Vec<CheckFailure>) -> Input {
    response(invocation, value, Some(Verification { failures }))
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
fn launch_result_and_terminal_are_commit_barriers() {
    let mut s = Scheduler::default();
    let first = save(&mut s, start(config(None)));
    assert!(matches!(first.state, State::Running { .. }));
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
        assert_eq!(snapshot.state == State::Completed, revision == 5);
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
    let State::Running { attempt: original } = snapshot.state.clone() else {
        panic!()
    };
    d.snapshot = Some(snapshot);
    d.writer = "replacement".into();
    let next = save(&mut Scheduler::default(), start(d));
    let State::Running { attempt } = next.state else {
        panic!()
    };
    assert_ne!(original.attempt_id, attempt.attempt_id);
    assert_eq!(original.operation_key, attempt.operation_key);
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
        |d: &mut Durable| d.snapshot.as_mut().unwrap().state = State::Completed,
        |d: &mut Durable| {
            d.snapshot
                .as_mut()
                .unwrap()
                .outputs
                .insert("use".into(), json!(5));
        },
        |d: &mut Durable| d.recovery = Some(Recovery::Reset { revision: 1 }),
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
    let invalidated = save(&mut fresh, start(restore.clone()));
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
    restore.recovery = Some(Recovery::Reset { revision: 6 });
    let reset = save(&mut Scheduler::default(), start(restore));
    assert!(reset.outputs.is_empty() && reset.metadata.is_empty());
}
