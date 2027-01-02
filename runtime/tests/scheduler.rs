use cadre_runtime::{
    Action, CheckFailure, Completion, Control, Decision, Input, Limits, Outcome, PROCESS_LIMIT,
    Reason, RetryPolicy, Scheduler, Task, Verification, VerificationLoop,
    schema::{Schema, decode},
};
use serde_json::json;
use std::collections::BTreeMap;

fn task(id: &str, dependencies: &[&str]) -> Task {
    Task {
        id: id.into(),
        expand: false,
        scoped: false,
        control: None,
        dependencies: dependencies.iter().map(|s| s.to_string()).collect(),
        lane: "default".into(),
        weight: 1,
        output_schema: None,
        retry: None,
    }
}

fn weighted(id: &str, dependencies: &[&str], weight: u32) -> Task {
    Task {
        weight,
        ..task(id, dependencies)
    }
}

fn repeat(recover: bool) -> Task {
    Task {
        control: Some(Control::Loop {
            max_iterations: 2,
            require_convergence: true,
            recover,
        }),
        ..task("repeat", &[])
    }
}

fn decide(decision: Decision, tasks: Vec<Task>) -> Input {
    Input::Built {
        run: 1,
        expansion: "repeat".into(),
        decision: Some(decision),
        tasks,
        error: None,
    }
}

#[test]
fn loop_scopes_keep_retries_local_and_pause_between_bodies() {
    let mut s = Scheduler::default();
    s.advance(0, start(0, vec![repeat(false), task("plan", &["repeat"])]))
        .unwrap();
    let body = || decide(Decision::Run, vec![planner()]);
    let actions = s.advance(1, body()).unwrap().actions;
    assert!(matches!(
        &actions[..],
        [(
            1,
            Action::Invoke {
                scope: Some(1),
                iteration: 1,
                ..
            }
        )]
    ));
    s.advance(2, agent_failed(1, "RATE_LIMITED", None)).unwrap();
    assert!(matches!(
        &s.advance(12, Input::Tick).unwrap().actions[..],
        [(
            1,
            Action::Invoke {
                scope: Some(1),
                iteration: 1,
                retry: Some(_),
                ..
            }
        )]
    ));
    s.advance(13, Input::Pause(1)).unwrap();
    assert!(s.advance(14, done(1, 2)).unwrap().actions.is_empty());
    assert!(
        matches!(&s.advance(15, Input::Resume(1)).unwrap().actions[..],
            [(1, Action::Decide { iteration: 1, previous: Some(entries), .. })] if entries["plan"] == 2)
    );
    assert!(matches!(
        &s.advance(15, decide(Decision::Continue, vec![]))
            .unwrap()
            .actions[..],
        [(
            1,
            Action::Decide {
                iteration: 2,
                previous: None,
                ..
            }
        )]
    ));
    assert!(matches!(
        &s.advance(16, body()).unwrap().actions[..],
        [(
            1,
            Action::Invoke {
                scope: Some(3),
                iteration: 2,
                retry: None,
                ..
            }
        )]
    ));
    assert!(matches!(&s.advance(17, done(1, 3)).unwrap().actions[..],
            [(1, Action::Decide { previous: Some(entries), iteration: 2, .. })] if entries["plan"] == 3));
    assert!(
        matches!(&s.advance(18, decide(Decision::Until, vec![])).unwrap().actions[..],
            [(1, Action::Resolved { reference: 4, reason: Reason::Until, .. }),
             (1, Action::Invoke { scope: None, bindings, .. })] if bindings["repeat"] == 4)
    );
    assert!(matches!(&s.advance(19, done(1, 5)).unwrap().actions[..],
            [(1, Action::Finish { outcome: Outcome::Completed { outputs } })] if outputs.len() == 2 && outputs["plan"] == 5));
}

#[test]
fn recovery_drains_only_failed_scope_before_granting_and_honors_cancel() {
    let mut s = Scheduler::default();
    s.set_lanes(BTreeMap::from([("default".into(), 2)]))
        .unwrap();
    s.advance(0, start(0, vec![repeat(true)])).unwrap();
    s.advance(
        1,
        decide(
            Decision::Run,
            vec![task("bad", &[]), task("busy", &[]), task("never", &["bad"])],
        ),
    )
    .unwrap();
    let mut failed = done(1, 1);
    if let Input::Respond { error, .. } = &mut failed {
        *error = Some("callback failed".into());
    }
    assert_eq!(
        s.advance(2, failed).unwrap().actions,
        [(1, Action::Cancel { invocation: 2 })]
    );
    assert!(!s.is_active(2));
    let other = s.advance(3, start(0, vec![task("other", &[])])).unwrap();
    assert!(matches!(
        &other.actions[..],
        [(2, Action::Invoke { invocation: 3, .. })]
    ));
    assert!(matches!(
        &s.advance(4, done(1, 2)).unwrap().actions[..],
        [(
            1,
            Action::Invoke {
                invocation: 4,
                iteration: 1,
                recovery: Some(recovery),
                ..
            }
        )] if recovery.failure == 1 && recovery.task == "repeat"
    ));
    assert_eq!(
        s.advance(6, Input::Cancel(1)).unwrap().actions,
        [(1, Action::Cancel { invocation: 4 })]
    );
    assert!(matches!(
        &s.advance(7, done(1, 4)).unwrap().actions[..],
        [(
            1,
            Action::Finish {
                outcome: Outcome::Cancelled
            }
        )]
    ));
    assert!(s.is_active(3));
}

#[test]
fn failed_completion_acknowledgement_prevents_sibling_recovery() {
    let mut s = Scheduler::default();
    s.set_lanes(BTreeMap::from([("default".into(), 2)]))
        .unwrap();
    let mut graph = start(0, vec![repeat(true)]);
    if let Input::Start {
        await_completion, ..
    } = &mut graph
    {
        *await_completion = true;
    }
    s.advance(0, graph).unwrap();
    s.advance(
        1,
        decide(Decision::Run, vec![task("record", &[]), task("bad", &[])]),
    )
    .unwrap();
    assert_eq!(
        s.advance(2, done(1, 1)).unwrap().actions,
        [(1, Action::AttemptCompleted { invocation: 1 })]
    );
    let mut failed = done(1, 2);
    if let Input::Respond { error, .. } = &mut failed {
        *error = Some("callback failed".into());
    }
    assert!(s.advance(3, failed).unwrap().actions.is_empty());
    let ack = Input::Acknowledged {
        run: 1,
        invocation: 1,
        success: false,
    };
    assert!(
        matches!(&s.advance(4, ack).unwrap().actions[..], [(1, Action::Finish {
        outcome: Outcome::Failed { invocation: Some(1), message, .. }
    })] if message == "Completion hook failed")
    );
}

#[test]
fn repeated_segments_share_the_same_node_budget_even_after_completion() {
    let mut s = Scheduler::with_limits(Limits {
        max_tasks: 3,
        ..Limits::default()
    })
    .unwrap();
    s.advance(0, start(0, vec![repeat(false)])).unwrap();
    s.advance(1, decide(Decision::Run, vec![task("first", &[])]))
        .unwrap();
    s.advance(2, done(1, 1)).unwrap();
    s.advance(2, decide(Decision::Continue, vec![])).unwrap();
    let tasks = vec![task("second", &[]), task("third", &[])];
    let result = s.advance(3, decide(Decision::Run, tasks)).unwrap();
    assert!(matches!(&result.actions[..], [(1, Action::Finish {
            outcome: Outcome::Failed { message, .. }
        })] if message == "expansion limit exceeded"));
}

#[test]
fn expansion_replaces_its_estimate_and_joins_by_key_after_pause() {
    let mut scheduler = Scheduler::default();
    let mut group = task("group", &["discover"]);
    group.expand = true;
    let graph = vec![
        task("discover", &[]),
        group,
        weighted("consumer", &["group"], 100),
        weighted("other", &[], 50),
    ];
    scheduler.advance(0, start(0, graph)).unwrap();
    let next = scheduler.advance(1, done(1, 1)).unwrap();
    assert!(
        matches!(&next.actions[..], [(1, Action::Build { expansion, source: 1, .. })] if expansion == "group")
    );
    let built = Input::Built {
        decision: None,
        run: 1,
        expansion: "group".into(),
        error: None,
        tasks: vec![weighted("a", &[], 10), weighted("b", &["a"], 5)],
    };
    let launched = scheduler.advance(2, built).unwrap();
    assert!(
        matches!(&launched.actions[..], [(1, Action::Invoke {callback, ..})] if callback == "a")
    );
    assert!(
        scheduler
            .advance(3, Input::Pause(1))
            .unwrap()
            .actions
            .is_empty()
    );
    assert!(scheduler.advance(4, done(1, 2)).unwrap().actions.is_empty());
    let resume = scheduler.advance(5, Input::Resume(1)).unwrap();
    assert!(matches!(&resume.actions[..], [(1, Action::Invoke {callback, ..})] if callback == "b"));
    let joined = scheduler.advance(6, done(1, 3)).unwrap();
    assert!(matches!(&joined.actions[..], [
        (1, Action::Assemble {reference:4,entries,..}),
        (1, Action::Invoke {callback,bindings,..})
    ] if entries["a"] == 2 && entries["b"] == 3 && callback == "consumer" && bindings["group"] == 4));
}

#[test]
fn expansion_path_limit_counts_prior_children_but_not_join_estimates_or_unrelated_work() {
    for weight in [2, 3] {
        let mut s = Scheduler::default();
        let mut first = task("first", &["source"]);
        first.expand = true;
        let mut second = task("second", &["first"]);
        second.expand = true;
        let graph = vec![
            weighted("source", &[], u32::MAX - 4),
            first,
            second,
            task("other", &[]),
        ];
        s.advance(0, start(0, graph)).unwrap();
        s.advance(0, done(1, 1)).unwrap();
        let build = |id: &str, key: &str, weight| Input::Built {
            decision: None,
            run: 1,
            expansion: id.into(),
            error: None,
            tasks: vec![weighted(key, &[], weight)],
        };
        s.advance(0, build("first", "a", 2)).unwrap();
        s.advance(0, done(1, 2)).unwrap();
        let actions = s.advance(0, build("second", "b", weight)).unwrap().actions;
        if weight == 2 {
            assert!(
                matches!(&actions[..], [(1, Action::Invoke { callback, .. })] if callback == "b")
            );
        } else {
            assert!(
                matches!(&actions[..], [(1, Action::Finish { outcome: Outcome::Failed { message, .. } })]
                if message == "critical path weight overflow")
            );
        }
    }
}

#[test]
fn invalid_dynamic_graphs_fail_before_dispatch_or_partial_admission() {
    for tasks in [
        vec![task("x", &[]), task("y", &["y"])],
        vec![task("x", &[]), task("x", &[])],
        vec![task("discover", &[])],
        vec![task("x", &["unknown"])],
        vec![weighted("x", &[], u32::MAX)],
    ] {
        let mut scheduler = Scheduler::default();
        let mut group = task("group", &["discover"]);
        group.expand = true;
        scheduler
            .advance(0, start(0, vec![task("discover", &[]), group]))
            .unwrap();
        scheduler.advance(1, done(1, 1)).unwrap();
        let failed = scheduler
            .advance(
                2,
                Input::Built {
                    decision: None,
                    run: 1,
                    expansion: "group".into(),
                    tasks,
                    error: None,
                },
            )
            .unwrap();
        assert!(matches!(
            &failed.actions[..],
            [(
                1,
                Action::Finish {
                    outcome: Outcome::Failed { builder: Some(id), .. }
                }
            )] if id == "group"
        ));
    }
}

fn start(priority: i32, tasks: Vec<Task>) -> Input {
    Input::Start {
        priority,
        tasks,
        loops: vec![],
        await_completion: false,
        observe_attempts: false,
    }
}

fn done(run: u32, invocation: u32) -> Input {
    Input::Respond {
        run,
        invocation,
        error: None,
        output: None,
        verification: None,
    }
}

fn planner() -> Task {
    Task {
        retry: Some(RetryPolicy {
            infrastructure: 1,
            corrections: 1,
            delay_ms: 10,
        }),
        ..task("plan", &[])
    }
}

fn agent_failed(invocation: u32, code: &str, retry_after_ms: Option<u32>) -> Input {
    Input::AgentFailed {
        run: 1,
        invocation,
        code: code.into(),
        retry_after_ms,
    }
}

#[test]
fn settlement_observers_distinguish_backoff_from_terminal_failure() {
    use cadre_runtime::AttemptStatus;
    let mut s = Scheduler::default();
    let mut graph = start(0, vec![planner()]);
    if let Input::Start {
        observe_attempts, ..
    } = &mut graph
    {
        *observe_attempts = true;
    }
    s.advance(0, graph).unwrap();
    for (id, status) in [(1, AttemptStatus::Retrying), (2, AttemptStatus::Failed)] {
        let step = s
            .advance(id as u64 * 11, agent_failed(id, "INVALID_RESULT", None))
            .unwrap();
        assert_eq!(
            step.actions[0],
            (
                1,
                Action::AttemptSettled {
                    invocation: id,
                    status,
                    message: Some("INVALID_RESULT".into()),
                }
            )
        );
        if id == 1 {
            s.advance(21, Input::Tick).unwrap();
        }
    }
}

#[test]
fn expanded_task_keeps_its_parent_across_retry_grants() {
    let mut s = Scheduler::default();
    let mut group = task("group/λ", &["source"]);
    group.expand = true;
    s.advance(0, start(0, vec![task("source", &[]), group]))
        .unwrap();
    s.advance(0, done(1, 1)).unwrap();
    let built = Input::Built {
        decision: None,
        run: 1,
        expansion: "group/λ".into(),
        tasks: vec![planner()],
        error: None,
    };
    let first = s.advance(0, built).unwrap();
    s.advance(1, agent_failed(2, "INVALID_RESULT", None))
        .unwrap();
    let retry = s.advance(11, Input::Tick).unwrap();
    for (step, id) in [(first, 2), (retry, 3)] {
        assert!(matches!(&step.actions[..],
            [(1, Action::Invoke { invocation, parent_expansion: Some(parent), .. })]
            if *invocation == id && parent == "group/λ"));
    }
}

#[test]
fn agent_retries_release_the_lane_and_compete_again_under_fresh_grants() {
    let mut s = Scheduler::default();
    let first = s
        .advance(0, start(1, vec![planner(), task("use", &["plan"])]))
        .unwrap();
    let wire = serde_json::to_value(&first.actions[0].1).unwrap();
    assert!(wire.get("retry").is_none());
    s.advance(1, start(0, vec![task("other", &[]), task("later", &[])]))
        .unwrap();
    let released = s
        .advance(5, agent_failed(1, "RATE_LIMITED", Some(25)))
        .unwrap();
    assert!(matches!(
        &released.actions[..],
        [(2, Action::Invoke { invocation: 2, .. })]
    ));
    assert_eq!(s.wake_at(), Some(40));
    assert!(!s.is_active(1));
    assert!(s.advance(6, done(1, 1)).is_err());
    assert!(s.advance(39, Input::Tick).unwrap().actions.is_empty());
    assert!(s.advance(40, Input::Tick).unwrap().actions.is_empty());
    assert_eq!(s.wake_at(), None); // no busy timer while waiting for capacity
    let retry = s.advance(41, done(2, 2)).unwrap();
    assert!(
        matches!(&retry.actions[..], [(1, Action::Invoke { invocation: 3, callback, .. })] if callback == "plan")
    );
    assert_eq!(
        serde_json::to_value(&retry.actions[0].1).unwrap()["retry"],
        json!({"code":"RATE_LIMITED","infrastructure":1,"corrections":0})
    );
    let released = s
        .advance(42, agent_failed(3, "INVALID_JSON", None))
        .unwrap();
    assert!(matches!(
        &released.actions[..],
        [(2, Action::Invoke { invocation: 4, .. })]
    ));
    assert_eq!(s.wake_at(), Some(52));
    s.advance(43, done(2, 4)).unwrap();
    let retry = s.advance(52, Input::Tick).unwrap();
    assert!(
        matches!(&retry.actions[..], [(1, Action::Invoke { invocation: 5, retry: Some(r), .. })]
            if r.infrastructure == 1 && r.corrections == 1 && r.code == "INVALID_JSON")
    );
    let next = s.advance(53, done(1, 5)).unwrap();
    assert!(
        matches!(&next.actions[..], [(1, Action::Invoke { callback, bindings, retry: None, .. })]
            if callback == "use" && bindings["plan"] == 5)
    );
}

#[test]
fn concurrent_retries_wake_once_per_task_even_with_a_zero_delay() {
    let mut s = Scheduler::default();
    s.set_lanes([("default".into(), 2)].into()).unwrap();
    let mut other = planner();
    other.id = "other".into();
    other.retry.as_mut().unwrap().delay_ms = 0;
    s.advance(0, start(0, vec![planner(), other])).unwrap();
    s.advance(0, agent_failed(1, "RATE_LIMITED", Some(20)))
        .unwrap();
    s.advance(0, agent_failed(2, "RATE_LIMITED", Some(10)))
        .unwrap();
    assert_eq!(s.wake_at(), Some(10));
    let first = s.advance(10, Input::Tick).unwrap();
    assert!(
        matches!(&first.actions[..], [(1, Action::Invoke {callback, invocation: 3, ..})]
        if callback == "other")
    );
    let immediate = s
        .advance(10, agent_failed(3, "INVALID_RESULT", None))
        .unwrap();
    assert!(
        matches!(&immediate.actions[..], [(1, Action::Invoke {callback, invocation: 4, ..})]
        if callback == "other")
    );
    assert_eq!(s.wake_at(), Some(30));
    let last = s.advance(30, Input::Tick).unwrap();
    assert!(
        matches!(&last.actions[..], [(1, Action::Invoke {callback, invocation: 5, ..})]
        if callback == "plan")
    );
    assert!(s.advance(30, Input::Tick).unwrap().actions.is_empty());
    assert_eq!(s.wake_at(), None);
}

#[test]
fn agent_failure_exhausts_only_its_own_budget_and_never_retries_an_ordinary_error() {
    for code in [
        "RATE_LIMITED",
        "INVALID_RESULT",
        "MISSING_RESULT",
        "INVALID_JSON",
        "RECORDING_FAILED",
        "CLEANUP_FAILED",
        "TRANSPORT",
        "AUTH",
        "OVERFLOW",
        "CANCELLED",
        "INVALID_SCHEMA",
        "NON_PORTABLE_RESULT",
    ] {
        let mut s = Scheduler::default();
        s.advance(0, start(0, vec![planner(), task("never", &["plan"])]))
            .unwrap();
        let mut terminal = s.advance(1, agent_failed(1, code, None)).unwrap();
        let mut last = 1;
        if matches!(
            code,
            "RATE_LIMITED" | "INVALID_RESULT" | "MISSING_RESULT" | "INVALID_JSON"
        ) {
            assert!(terminal.actions.is_empty());
            assert!(matches!(
                &s.advance(11, Input::Tick).unwrap().actions[..],
                [(1, Action::Invoke { invocation: 2, .. })]
            ));
            last = 2;
            terminal = s.advance(12, agent_failed(last, code, None)).unwrap();
        }
        assert_eq!(
            terminal.actions,
            [(
                1,
                Action::Finish {
                    outcome: Outcome::Failed {
                        invocation: Some(last),
                        builder: None,
                        message: code.into()
                    }
                }
            )]
        );
        assert_eq!(s.wake_at(), None);
    }
    for (t, failure) in [
        (task("plan", &[]), agent_failed(1, "INVALID_RESULT", None)),
        (
            planner(),
            Input::Respond {
                run: 1,
                invocation: 1,
                error: Some("RATE_LIMITED".into()),
                output: None,
                verification: None,
            },
        ),
    ] {
        let mut s = Scheduler::default();
        s.advance(0, start(0, vec![t])).unwrap();
        assert!(matches!(
            &s.advance(1, failure).unwrap().actions[..],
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
fn cancellation_during_backoff_and_pause_never_launch_replacements() {
    let mut s = Scheduler::default();
    s.advance(0, start(0, vec![planner()])).unwrap();
    s.advance(1, agent_failed(1, "RATE_LIMITED", Some(u32::MAX)))
        .unwrap();
    assert_eq!(s.wake_at(), Some(60_001));
    s.advance(2, Input::Pause(1)).unwrap();
    assert_eq!(s.wake_at(), None);
    assert!(s.advance(60_001, Input::Tick).unwrap().actions.is_empty());
    assert!(matches!(
        &s.advance(60_001, Input::Resume(1)).unwrap().actions[..],
        [(1, Action::Invoke { invocation: 2, .. })]
    ));
    s.advance(60_002, agent_failed(2, "INVALID_JSON", None))
        .unwrap();
    assert_eq!(s.wake_at(), Some(60_012));
    assert_eq!(
        s.advance(60_012, Input::Cancel(1)).unwrap().actions,
        [(
            1,
            Action::Finish {
                outcome: Outcome::Cancelled
            }
        )]
    );
    assert_eq!(s.wake_at(), None);
    assert!(s.advance(60_013, Input::Tick).unwrap().actions.is_empty());
}

#[test]
fn application_budgets_preserve_counts_past_the_old_byte_boundary() {
    let mut s = Scheduler::default();
    let mut plan = planner();
    plan.retry = Some(RetryPolicy {
        infrastructure: 0,
        corrections: 300,
        delay_ms: 0,
    });
    s.advance(0, start(0, vec![plan])).unwrap();
    for n in 1..=300 {
        let t = s.advance(0, agent_failed(n, "INVALID_JSON", None)).unwrap();
        assert!(
            matches!(&t.actions[..], [(_, Action::Invoke { retry: Some(retry), .. })] if retry.corrections == n)
        );
    }
    assert!(matches!(
        &s.advance(0, agent_failed(301, "INVALID_JSON", None))
            .unwrap()
            .actions[..],
        [(
            _,
            Action::Finish {
                outcome: Outcome::Failed { .. }
            }
        )]
    ));

    let mut s = Scheduler::default();
    s.advance(0, looping("verify", "edit", 301)).unwrap();
    for n in 1..=300 {
        let failure = CheckFailure {
            index: 0,
            reason: "lint".into(),
            log: None,
            policy: None,
        };
        s.advance(0, checked(2 * n - 1, vec![failure])).unwrap();
        let t = s.advance(0, done(1, 2 * n)).unwrap();
        assert!(
            matches!(&t.actions[..], [(_, Action::Invoke { iteration, .. })] if *iteration == n + 1)
        );
    }
    assert!(
        matches!(&s.advance(0, checked(601, vec![])).unwrap().actions[..],
        [(_, Action::Invoke { callback, .. })] if callback == "publish")
    );
}

#[test]
fn retry_policies_are_bounded_and_only_valid_for_callbacks_outside_loops() {
    let mut s = Scheduler::default();
    let wire = json!({"id":"plan", "dependencies":[], "retry":{
            "infrastructure":1, "corrections":1, "delayMs":10}});
    assert_eq!(serde_json::from_value::<Task>(wire).unwrap(), planner());
    let mut t = planner();
    t.retry.as_mut().unwrap().delay_ms = 60_001;
    assert!(s.plan(vec![t], vec![]).is_err());
    let mut group = planner();
    group.expand = true;
    group.dependencies.push("manifest".into());
    assert!(s.plan(vec![task("manifest", &[]), group], vec![]).is_err());
    let mut graph = looping("verify", "repair", 2);
    if let Input::Start { tasks, .. } = &mut graph {
        tasks[0].retry = planner().retry;
    }
    assert!(s.advance(0, graph).is_err());
}

#[test]
fn planning_and_execution_share_validation_and_checked_dag_tails() {
    let mut s = Scheduler::default();
    let mut separate = task("standalone", &[]);
    separate.lane = "worker".into();
    let jobs = vec![
        weighted("downstream", &["middle", "left"], 100),
        weighted("middle", &["first"], 5),
        weighted("first", &[], 10),
        weighted("left", &["first"], 0),
        separate.clone(),
    ];
    for invalid in [
        vec![separate],
        vec![weighted("x", &[], u32::MAX), task("y", &["x"])],
        vec![task("x", &["y"]), task("y", &["x"])],
    ] {
        let error = s.plan(invalid.clone(), vec![]).unwrap_err();
        assert_eq!(s.advance(0, start(0, invalid)).unwrap_err(), error);
    }
    for (name, width) in [("", 1), (" ", 1), ("default", 0), ("large", u32::MAX)] {
        assert!(s.set_lanes([(name.to_owned(), width)].into()).is_err());
    }
    s.set_lanes([("worker".into(), 1)].into()).unwrap();
    let (order, tails) = s.plan(jobs.clone(), vec![]).unwrap();
    assert_eq!(
        order,
        ["first", "middle", "left", "downstream", "standalone"]
    );
    assert_eq!(
        (tails["first"], tails["middle"], tails["left"]),
        (115, 105, 100)
    );
    let both = s.advance(0, start(0, jobs)).unwrap();
    assert!(matches!(&both.actions[..], [
            (1, Action::Invoke { callback: a, .. }), (1, Action::Invoke { callback: b, .. })
        ] if a == "first" && b == "standalone"));
    assert!(s.set_lanes([("worker".into(), 4)].into()).is_err());
    assert!(
        s.advance(0, start(0, vec![task("wait", &[])]))
            .unwrap()
            .actions
            .is_empty()
    );
    assert_eq!(
        s.shutdown()
            .iter()
            .filter(|(_, a)| matches!(a, Action::Cancel { .. }))
            .count(),
        2
    );
}

#[test]
fn factory_priority_and_weighted_chains_compete_with_direct_calls_at_one_and_four() {
    for width in [1, 4] {
        let mut s = Scheduler::default();
        s.set_lanes([("default".into(), width)].into()).unwrap();
        let occupy = (0..width).map(|i| task(&i.to_string(), &[])).collect();
        assert_eq!(
            s.advance(0, start(0, occupy)).unwrap().actions.len(),
            width as usize
        );
        let direct = start(0, vec![weighted("direct", &[], 50)]);
        let chain = start(
            0,
            vec![
                weighted("first", &[], 10),
                weighted("middle", &["first"], 5),
                weighted("downstream", &["middle"], 100),
            ],
        );
        let urgent = start(1, vec![weighted("urgent", &[], 0)]);
        for request in [direct, chain, urgent] {
            assert!(s.advance(0, request).unwrap().actions.is_empty());
        }
        let mut current = (1, 1);
        for (run, expected) in [
            (4, "urgent"),
            (3, "first"),
            (3, "middle"),
            (3, "downstream"),
            (2, "direct"),
        ] {
            let actions = s.advance(0, done(current.0, current.1)).unwrap().actions;
            let (
                owner,
                Action::Invoke {
                    callback,
                    invocation,
                    ..
                },
            ) = actions.last().unwrap()
            else {
                panic!()
            };
            assert_eq!((*owner, callback.as_str()), (run, expected));
            current = (run, *invocation);
        }
    }
}

#[test]
fn equal_tails_break_by_weight_then_enqueue_without_regranting_live_siblings() {
    let mut s = Scheduler::default();
    s.set_lanes([("default".into(), 2)].into()).unwrap();
    let jobs = vec![
        weighted("light", &[], 1),
        weighted("first", &[], 2),
        weighted("second", &[], 2),
        weighted("join", &["light", "first", "second"], 0),
        weighted("child", &["light"], 1),
    ];
    let pair = s.advance(0, start(0, jobs)).unwrap().actions;
    assert!(matches!(&pair[..], [
            (1, Action::Invoke { callback: a, .. }), (1, Action::Invoke { callback: b, .. })
        ] if a == "first" && b == "second"));
    let next = s.advance(0, done(1, 2)).unwrap().actions;
    assert!(matches!(&next[..], [(1, Action::Invoke { callback, .. })] if callback == "light"));
    assert!(s.advance(0, done(1, 2)).is_err());
    assert!(matches!(&s.advance(0, done(1, 3)).unwrap().actions[..],
            [(1, Action::Invoke { callback, .. })] if callback == "child"));
    assert!(s.advance(0, done(1, 4)).unwrap().actions.is_empty());
    assert!(matches!(&s.advance(0, done(1, 1)).unwrap().actions[..],
            [(1, Action::Invoke { callback, bindings, .. })] if callback == "join" && bindings.len() == 3));
    assert!(matches!(&s.advance(0, done(1, 5)).unwrap().actions[..],
            [(1, Action::Finish { outcome: Outcome::Completed { outputs } })] if outputs.len() == 5));
}

#[test]
fn cancellation_and_failure_signal_all_live_siblings_and_drain_before_finishing() {
    for failure in [false, true] {
        let mut s = Scheduler::default();
        s.set_lanes([("default".into(), 2)].into()).unwrap();
        let jobs = vec![task("a", &[]), task("b", &[]), task("never", &[])];
        s.advance(0, start(0, jobs)).unwrap();
        s.advance(0, start(0, vec![task("other", &[])])).unwrap();
        let mut actions = if failure {
            s.advance(
                0,
                Input::Respond {
                    run: 1,
                    invocation: 2,
                    output: None,
                    verification: None,
                    error: Some("oops".into()),
                },
            )
            .unwrap()
            .actions
        } else {
            let cancelled = s.advance(0, Input::Cancel(1)).unwrap().actions;
            assert_eq!(
                cancelled,
                [
                    (1, Action::Cancel { invocation: 1 }),
                    (1, Action::Cancel { invocation: 2 })
                ]
            );
            s.advance(0, done(1, 2)).unwrap().actions
        };
        if failure {
            assert_eq!(actions.remove(0), (1, Action::Cancel { invocation: 1 }));
        }
        assert!(matches!(
            &actions[..],
            [(2, Action::Invoke { invocation: 3, .. })]
        ));
        assert!(!s.is_active(1) && s.is_active(3));
        assert!(s.advance(0, Input::Cancel(1)).unwrap().actions.is_empty());
        let terminal = s.advance(0, done(1, 1)).unwrap().actions;
        let expected = if failure {
            Outcome::Failed {
                invocation: Some(2),
                builder: None,
                message: "oops".into(),
            }
        } else {
            Outcome::Cancelled
        };
        assert_eq!(terminal, [(1, Action::Finish { outcome: expected })]);
    }
}

#[test]
fn reject_invalid_contracts_before_dispatching_even_an_unconstrained_predecessor() {
    assert!(serde_json::from_str::<Schema>(r#"{"type":"string","type":"null"}"#).is_err());
    let mut scheduler = Scheduler::default();
    for (schema, expected) in [
        (json!({"type": "unknown"}), "INVALID_SCHEMA"),
        (json!({"minLength": -1}), "INVALID_SCHEMA"),
        (json!({"required": [1]}), "INVALID_SCHEMA"),
        (
            json!({"const": {"n": 9007199254740992_u64}}),
            "INVALID_SCHEMA",
        ),
        (json!({"enum": [-9007199254740992_i64]}), "INVALID_SCHEMA"),
        (json!({"const": -0.0}), "INVALID_SCHEMA"),
        (json!({"$ref": "#"}), "UNSUPPORTED_SCHEMA"),
        (json!({"additionalProperties": {}}), "UNSUPPORTED_SCHEMA"),
        (json!({"items": {"default": 1}}), "UNSUPPORTED_SCHEMA"),
        (
            json!({"properties": {"x": {"items": {"typo": 1}}}}),
            "UNSUPPORTED_SCHEMA",
        ),
        (
            json!({"properties": {"x": {"$ref": "https://example.org"}}}),
            "UNSUPPORTED_SCHEMA",
        ),
    ] {
        let mut last = task("last", &["first"]);
        last.output_schema = Some(Schema(schema));
        let input = start(0, vec![task("first", &[]), last]);
        assert_eq!(scheduler.advance(0, input).unwrap_err(), expected);
    }
    assert!(scheduler.shutdown().is_empty());
}

#[test]
fn decode_requires_one_portable_value_without_coercion_or_duplicate_keys() {
    let schema = Schema(json!({
        "type": ["object", "null"],
        "properties": {
            "items": {"type": "array", "items": {"type": "string", "minLength": 2}}
        },
        "required": ["items"],
        "additionalProperties": false
    }));
    let validator = schema.compile().unwrap();
    assert_eq!(decode(b" null\n", &validator), Ok(json!(null)));
    assert_eq!(
        decode(br#"{"items":["ok"]}"#, &validator),
        Ok(json!({"items":["ok"]}))
    );
    for input in ["", "{", "null null", r#"{"items":[{"x":1,"\u0078":2}]}"#] {
        assert_eq!(decode(input.as_bytes(), &validator), Err("INVALID_JSON"));
    }
    for input in [
        "{}",
        r#"{"items":[42]}"#,
        r#"{"items":["x"]}"#,
        r#"{"items":[],"x":0}"#,
    ] {
        assert_eq!(decode(input.as_bytes(), &validator), Err("INVALID_RESULT"));
    }
    let any = Schema(json!({})).compile().unwrap();
    assert_eq!(
        decode(b"1.8248425710452698e-127", &any),
        Ok(json!(1.8248425710452698e-127))
    );
    for input in [
        "[9007199254740992]",
        "-9007199254740992",
        "1e25",
        "-0",
        "-0.0",
    ] {
        assert_eq!(decode(input.as_bytes(), &any), Err("NON_PORTABLE_RESULT"));
    }
    let nested = format!("{}0{}", "[".repeat(49), "]".repeat(49));
    assert_eq!(decode(nested.as_bytes(), &any), Err("NON_PORTABLE_RESULT"));
}

#[test]
fn completion_acknowledgements_are_scoped_and_gate_publication() {
    let mut scheduler = Scheduler::default();
    let graph = Input::Start {
        priority: 0,
        tasks: vec![task("first", &[]), task("consumer", &["first"])],
        loops: vec![],
        await_completion: true,
        observe_attempts: false,
    };
    scheduler.advance(0, graph.clone()).unwrap();
    let acknowledge = |run, invocation, success| Input::Acknowledged {
        run,
        invocation,
        success,
    };
    assert!(scheduler.advance(0, acknowledge(1, 1, true)).is_err());
    assert_eq!(
        scheduler.advance(0, done(1, 1)).unwrap().actions,
        [(1, Action::AttemptCompleted { invocation: 1 })]
    );
    assert!(!scheduler.is_active(1));
    assert!(scheduler.advance(0, done(1, 1)).is_err());
    assert!(scheduler.advance(0, graph).unwrap().actions.is_empty());
    assert!(scheduler.advance(0, acknowledge(2, 1, true)).is_err());
    let failed = scheduler.advance(0, acknowledge(1, 1, false)).unwrap();
    assert!(matches!(&failed.actions[..], [
        (1, Action::Finish { outcome: Outcome::Failed { invocation: Some(1), .. } }),
        (2, Action::Invoke { invocation: 2, callback, .. })
    ] if callback == "first"));
    scheduler.advance(0, done(2, 2)).unwrap();
    let next = scheduler.advance(0, acknowledge(2, 2, true)).unwrap();
    assert!(matches!(&next.actions[..],
        [(2, Action::Invoke { invocation: 3, bindings, .. })] if bindings["first"] == 2));
    assert!(scheduler.advance(0, acknowledge(2, 2, true)).is_err());
    scheduler.advance(0, done(2, 3)).unwrap();
    assert!(
        scheduler
            .advance(0, Input::Cancel(2))
            .unwrap()
            .actions
            .is_empty()
    );
    assert_eq!(
        scheduler
            .advance(0, acknowledge(2, 3, true))
            .unwrap()
            .actions,
        [(
            2,
            Action::Finish {
                outcome: Outcome::Cancelled
            }
        )]
    );
}

#[test]
fn schema_contracts_validate_values_but_bind_only_the_host_reference() {
    let job = || {
        let mut first = task("first", &[]);
        first.output_schema = Some(Schema(json!({"type": "null"})));
        start(0, vec![first, task("last", &["first"])])
    };
    let response = |value| Input::Respond {
        run: 1,
        invocation: 1,
        error: None,
        output: Some(Completion { value }),
        verification: None,
    };
    let mut s = Scheduler::default();
    s.advance(0, job()).unwrap();
    assert!(s.advance(1, done(1, 1)).is_err());
    let result = s.advance(1, response(json!(null))).unwrap();
    assert!(matches!(
        &result.actions[..],
        [(1, Action::Invoke { callback, bindings, .. })]
            if callback == "last" && bindings["first"] == 1
    ));
    s.advance(2, done(1, 2)).unwrap();

    let mut s = Scheduler::default();
    s.advance(0, job()).unwrap();
    let result = s.advance(1, response(json!("null"))).unwrap();
    assert!(matches!(
        &result.actions[..],
        [(1, Action::Finish { outcome: Outcome::Failed { invocation: Some(1), builder: None, message } })]
            if message == "INVALID_RESULT"
    ));
}

#[test]
fn sdk_parity() {
    use Action::*;
    let mut scheduler = Scheduler::default();
    let mut values = BTreeMap::new();
    let mut trace = Vec::new();
    let mut tick = 0;
    let mut step = |input| {
        tick += 1;
        let transition = scheduler.advance(tick, input).unwrap();
        for (run, action) in transition.actions {
            let name = ["", "pipeline", "background", "urgent", "withdrawn"][run as usize];
            match action {
                Invoke {
                    callback,
                    invocation,
                    bindings,
                    ..
                } => {
                    let mut line = format!("invoke {callback}");
                    let value = match callback.as_str() {
                        "build" => 21,
                        "urgent" => 7,
                        "background" => 1,
                        "verify" => {
                            let input = values[&bindings["build"]];
                            line.push_str(&format!(" {input}"));
                            input * 2
                        }
                        _ => panic!("unexpected callback"),
                    };
                    assert!(values.insert(invocation, value).is_none());
                    trace.push(line);
                }
                Finish {
                    outcome: Outcome::Completed { outputs },
                } => {
                    let key = if name == "pipeline" { "verify" } else { name };
                    trace.push(format!("completed {name} {}", values[&outputs[key]]));
                }
                Finish {
                    outcome: Outcome::Cancelled,
                } => trace.push(format!("cancelled {name}")),
                _ => panic!("unexpected action"),
            }
        }
        transition.run
    };
    let pipeline = step(start(
        0,
        vec![task("verify", &["build"]), task("build", &[])],
    ));
    let background = step(start(-1, vec![task("background", &[])]));
    let urgent = step(start(1, vec![task("urgent", &[])]));
    let withdrawn = step(start(2, vec![task("withdrawn", &[])]));
    step(Input::Cancel(withdrawn));
    step(done(pipeline, 1));
    step(done(urgent, 2));
    step(done(pipeline, 3));
    step(done(background, 4));
    assert_eq!(
        trace,
        include_str!("../../tests/integration/sdk-parity/sdk-parity.txt")
            .lines()
            .collect::<Vec<_>>()
    );
}

#[test]
fn equal_priority_prefers_longer_tails_then_enqueue_order_not_run_age() {
    let mut s = Scheduler::default();
    let chain = || start(0, vec![task("a", &[]), task("b", &["a"])]);
    let one = || start(0, vec![task("a", &[])]);
    let first = s.advance(0, chain()).unwrap().run;
    let waiter = s.advance(0, one()).unwrap().run;
    let second = s.advance(0, chain()).unwrap().run;
    // Second's longer tail wins first. Then the waiter predates both ready b's.
    for (tick, owner, next, callback, bindings) in [
        (1, first, second, "a", BTreeMap::new()),
        (2, second, waiter, "a", BTreeMap::new()),
        (3, waiter, first, "b", BTreeMap::from([("a".into(), 1)])),
        (4, first, second, "b", BTreeMap::from([("a".into(), 2)])),
    ] {
        let result = s.advance(tick.into(), done(owner, tick)).unwrap();
        assert_eq!(
            result.actions.last(),
            Some(&(
                next,
                Action::Invoke {
                    scope: None,
                    callback: callback.into(),
                    recovery: None,
                    completion: cadre_runtime::CompletionMode::Native,
                    invocation: tick + 1,
                    bindings,
                    iteration: 1,
                    failures: vec![],
                    retry: None,
                    parent_expansion: None,
                    task: callback.into(),
                }
            ))
        );
    }
    assert_eq!(s.advance(5, done(second, 5)).unwrap().actions.len(), 1);
    assert!(
        s.advance(5, Input::Cancel(second))
            .unwrap()
            .actions
            .is_empty()
    );
    assert!(s.shutdown().is_empty());
}

#[test]
fn cancellation_retains_the_grant_until_settlement_and_rejects_stale_responses() {
    let mut s = Scheduler::default();
    let job = || start(0, vec![task("work", &[])]);
    let first = s.advance(0, job()).unwrap().run;
    let cancel = Input::Cancel(first);
    assert_eq!(
        s.advance(1, cancel.clone()).unwrap().actions,
        [(first, Action::Cancel { invocation: 1 })]
    );
    assert!(s.advance(2, cancel.clone()).unwrap().actions.is_empty());
    assert!(!s.is_active(1));
    assert!(s.check_active(first, 1).is_ok());
    assert!(s.advance(3, job()).unwrap().actions.is_empty());
    assert!(s.advance(4, done(2, 1)).is_err());
    let actions = s.advance(5, done(first, 1)).unwrap().actions;
    assert!(matches!(
        &actions[..],
        [
            (
                1,
                Action::Finish {
                    outcome: Outcome::Cancelled
                }
            ),
            (2, Action::Invoke { invocation: 2, .. })
        ]
    ));
    assert!(s.advance(6, done(first, 1)).is_err());
    assert!(s.advance(7, cancel).unwrap().actions.is_empty());
    assert!(s.advance(8, job()).unwrap().actions.is_empty());
    assert_eq!(s.advance(9, done(2, 2)).unwrap().actions.len(), 2);
    assert_eq!(s.advance(10, done(3, 3)).unwrap().actions.len(), 1);
    assert!(s.advance(11, done(3, 3)).is_err());
}

#[test]
fn validate_before_dispatch_and_fail_without_running_dependents() {
    let mut s = Scheduler::default();
    for graph in [
        vec![],
        vec![task("a", &[]), task("a", &[])],
        vec![task("a", &[]), task("b", &["a", "a"])],
        vec![task("a", &["missing"])],
        vec![task("ok", &[]), task("a", &["b"]), task("b", &["a"])],
    ] {
        assert!(s.advance(0, start(0, graph)).is_err());
    }
    let t = s
        .advance(
            5,
            start(
                0,
                vec![
                    task("short", &[]),
                    task("long", &[]),
                    task("end", &["long"]),
                ],
            ),
        )
        .unwrap();
    assert!(matches!(&t.actions[..], [(1, Action::Invoke { callback, .. })] if callback == "long"));
    assert!(s.advance(4, done(1, 1)).is_err());
    let failed = s
        .advance(
            6,
            Input::Respond {
                run: 1,
                invocation: 1,
                error: Some("oops".into()),
                output: None,
                verification: None,
            },
        )
        .unwrap();
    assert!(matches!(
        &failed.actions[..],
        [(
            1,
            Action::Finish {
                outcome: Outcome::Failed { .. }
            }
        )]
    ));
}

fn looping(body: &str, repair: &str, max_iterations: u32) -> Input {
    Input::Start {
        priority: 0,
        tasks: vec![task("verify", &[]), task("publish", &["verify"])],
        loops: vec![VerificationLoop {
            body: body.into(),
            repair: repair.into(),
            repair_lane: None,
            max_iterations,
        }],
        await_completion: false,
        observe_attempts: false,
    }
}

fn checked(invocation: u32, failures: Vec<CheckFailure>) -> Input {
    Input::Respond {
        run: 1,
        invocation,
        error: None,
        output: None,
        verification: Some(Verification {
            failures,
            ..Default::default()
        }),
    }
}

#[test]
fn raised_limits_admit_large_graphs_and_throttle_grants_not_submissions() {
    let mut s = Scheduler::with_limits(Limits {
        max_callbacks: 300,
        max_tasks: 100_000,
        ..Limits::default()
    })
    .unwrap();
    s.set_lanes([("default".into(), 300)].into()).unwrap();
    let large = (0..70_000).map(|i| task(&i.to_string(), &[])).collect();
    assert_eq!(s.plan(large, vec![]).unwrap().0.len(), 70_000);
    let initial = s.advance(0, start(0, vec![task("busy", &[])])).unwrap();
    assert_eq!(initial.actions.len(), 1);
    let tasks = (0..301).map(|i| task(&i.to_string(), &[])).collect();
    assert_eq!(s.advance(0, start(0, tasks)).unwrap().actions.len(), 299);
    let released = s.advance(1, done(1, 1)).unwrap();
    assert_eq!(released.actions.len(), 2);
    assert!(
        matches!(&s.advance(2, done(2, 2)).unwrap().actions[..], [(2, Action::Invoke { task, .. })] if task == "300")
    );
}

#[test]
fn repair_waits_for_its_own_lane_and_releases_it_before_rechecking() {
    let mut s = Scheduler::default();
    let verification = || {
        let mut input = looping("verify", "edit", 2);
        if let Input::Start { loops, .. } = &mut input {
            loops[0].repair_lane = Some("agent".into());
        }
        input
    };
    assert!(s.advance(0, verification()).is_err());
    let mut s = Scheduler::default();
    s.set_lanes(BTreeMap::from([("agent".into(), 1)])).unwrap();
    let agent = || {
        start(
            0,
            vec![Task {
                lane: "agent".into(),
                ..task("agent", &[])
            }],
        )
    };
    s.advance(0, verification()).unwrap();
    s.advance(0, agent()).unwrap();
    let failure = CheckFailure {
        index: 0,
        reason: "lint".into(),
        log: None,
        policy: None,
    };
    assert!(
        s.advance(1, checked(1, vec![failure]))
            .unwrap()
            .actions
            .is_empty()
    );
    let other = s.advance(2, start(0, vec![task("other", &[])])).unwrap();
    assert!(matches!(
        &other.actions[..],
        [(3, Action::Invoke { invocation: 3, .. })]
    ));
    let repair = s.advance(3, done(2, 2)).unwrap();
    assert!(
        matches!(repair.actions.last(), Some((1, Action::Invoke { callback, invocation: 4, .. })) if callback == "edit")
    );
    assert!(s.advance(4, done(1, 4)).unwrap().actions.is_empty());
    assert!(matches!(
        &s.advance(5, agent()).unwrap().actions[..],
        [(4, Action::Invoke { .. })]
    ));
    assert!(
        matches!(s.advance(6, done(3, 3)).unwrap().actions.last(), Some((1, Action::Invoke { callback, .. })) if callback == "verify")
    );
}

#[test]
fn native_values_follow_the_verified_body_not_the_repair_or_ordinary_checks() {
    let mut s = Scheduler::default();
    let start = s.advance(0, looping("verify", "edit", 2)).unwrap();
    assert!(matches!(
        &start.actions[..],
        [(1, Action::Invoke { callback, iteration: 1, .. })] if callback == "verify"
    ));
    let failures: Vec<_> = [0, 2, 3]
        .into_iter()
        .map(|index| CheckFailure {
            index,
            reason: format!("exit {index}"),
            log: None,
            policy: None,
        })
        .collect();
    let repair = s.advance(1, checked(1, failures.clone())).unwrap();
    assert!(matches!(
        &repair.actions[..],
        [(1, Action::Invoke { task, callback, iteration: 1, failures: reports, .. })]
            if task == "verify" && callback == "edit" && reports == &failures
    ));
    let retry = s.advance(2, done(1, 2)).unwrap();
    assert!(matches!(
        &retry.actions[..],
        [(1, Action::Invoke { callback, iteration: 2, failures, .. })]
            if callback == "verify" && failures.is_empty()
    ));
    let publish = s.advance(3, checked(3, vec![])).unwrap();
    assert!(matches!(
        &publish.actions[..],
        [(1, Action::Invoke { callback, bindings, .. })]
            if callback == "publish" && bindings["verify"] == 3
    ));
    // Outside a verification body a check is data for its caller, not control flow.
    let finish = s.advance(4, checked(4, failures)).unwrap();
    assert!(matches!(
        &finish.actions[..],
        [(1, Action::Finish { outcome: Outcome::Completed { outputs } })]
            if outputs == &BTreeMap::from([("verify".into(), 3), ("publish".into(), 4)])
    ));
}

#[test]
fn invalid_loops_are_rejected_and_missing_or_invalid_checks_fail_only_the_run() {
    let mut s = Scheduler::default();
    for input in [
        looping("unknown", "edit", 2),
        looping("verify", "publish", 2),
        looping("verify", "verify", 2),
        looping("verify", "edit", 0),
        looping("verify", "edit", u32::MAX),
    ] {
        assert!(s.advance(0, input).is_err());
    }
    let failure = |index| CheckFailure {
        index,
        reason: "lint".into(),
        log: None,
        policy: None,
    };
    for (bound, response) in [
        (2, done(1, 1)),
        (2, checked(1, vec![failure(PROCESS_LIMIT as u8)])),
        (2, checked(1, vec![failure(1), failure(0)])),
        (2, checked(1, vec![failure(1), failure(1)])),
        (1, checked(1, vec![failure(0)])),
    ] {
        let mut s = Scheduler::default();
        s.advance(0, looping("verify", "edit", bound)).unwrap();
        s.advance(0, start(0, vec![task("other", &[])])).unwrap();
        assert!(matches!(
            &s.advance(0, response).unwrap().actions[..],
            [
                (
                    1,
                    Action::Finish {
                        outcome: Outcome::Failed {
                            invocation: Some(1),
                            ..
                        }
                    }
                ),
                (2, Action::Invoke { invocation: 2, .. })
            ]
        ));
    }
}
