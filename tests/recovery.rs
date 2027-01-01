use cadre_runtime::{
    Action, Completion, Durable, Input, Outcome, Recovery, Scheduler, Snapshot, State, Task,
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
        loops: vec![],
        snapshot,
        recovery: None,
    }
}

#[test]
fn only_the_body_is_replay_safe_and_the_final_failure_cannot_schedule_another_repair() {
    let mut d = config(None);
    d.replay_safe.push("publish".into());
    d.loops.push(cadre_runtime::VerificationLoop {
        body: "publish".into(),
        repair: "repair".into(),
        max_iterations: 2,
    });
    let mut s = Scheduler::default();
    save(&mut s, start(d.clone()));
    step(&mut s, saved(1));
    let failures = json!({"failures":[{"index":0,"reason":"lint"},{"index":1,"reason":"test"}]});
    save(&mut s, respond(1, failures.clone()));
    d.snapshot = Some(save(&mut s, saved(2)));
    assert!(matches!(
        &step(&mut Scheduler::default(), start(d.clone()))[..],
        [(
            1,
            Action::Finish {
                outcome: Outcome::Uncertain { attempt, .. }
            }
        )] if attempt.callback.as_deref() == Some("repair") && attempt.iteration == Some(1)
    ));
    d.recovery = Some(Recovery::Invalidate {
        task: "publish".into(),
        revision: 3,
    });
    assert!(Scheduler::default().advance(0, start(d.clone())).is_err());
    assert!(matches!(&step(&mut s,saved(3))[..],
            [(1,Action::Invoke{callback,durable:Some(ctx),..})] if callback=="repair" && ctx.failures.len()==2));
    save(&mut s, respond(2, json!(null)));
    d.snapshot = Some(save(&mut s, saved(4)));
    d.recovery = Some(Recovery::Invalidate {
        task: "publish".into(),
        revision: 5,
    });
    let mut s = Scheduler::default();
    let invalidated = save(&mut s, start(d));
    assert_eq!(invalidated.rounds["publish"].len(), 1);
    save(&mut s, saved(6));
    assert!(matches!(&step(&mut s,saved(7))[..],
            [(1,Action::Invoke{callback,durable:Some(ctx),..})] if callback=="publish" && ctx.iteration==2));
    let failed = save(&mut s, respond(1, failures));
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

fn start(d: Durable) -> Input {
    Input::Start {
        priority: 0,
        tasks: graph(),
        durable: Some(Box::new(d)),
    }
}

fn saved(revision: u32) -> Input {
    Input::Saved {
        run: 1,
        revision,
        committed: Some(revision),
    }
}

fn respond(invocation: u32, value: Value) -> Input {
    Input::Respond {
        run: 1,
        invocation,
        error: None,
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
