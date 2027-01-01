use cadre_runtime::{Action, Input, Outcome, Scheduler, Task};
use std::collections::BTreeMap;

fn task(id: &str, dependencies: &[&str]) -> Task {
    Task {
        id: id.into(),
        dependencies: dependencies.iter().map(|s| s.to_string()).collect(),
    }
}

fn start(priority: i32, tasks: Vec<Task>) -> Input {
    Input::Start {
        priority,
        tasks,
        durable: None,
    }
}

fn done(run: u32, invocation: u32) -> Input {
    Input::Respond {
        run,
        invocation,
        error: None,
        output: None,
    }
}

#[test]
fn review_a() {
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
                    durable: None,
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
    assert_eq!(trace.join("\n"), include_str!("review-a.txt").trim());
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
                    callback: callback.into(),
                    invocation: tick + 1,
                    bindings,
                    durable: None,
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
