//! Integration tests for the optional Tokio async `Scheduler` driver,
//! porting all core behavioral scenarios from the v0.25 TS test suite.
#![cfg(feature = "tokio")]

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use cadre_graph::tokio_driver::{
    CancellationToken, GraphRunOptions, InMemoryCheckpointStore, NativeOutput, Scheduler,
    TaskError, branch, chain, define_graph, expand, for_each, json_output, loop_dynamic, loop_node,
    task,
};
use cadre_graph::{
    BackoffStrategy, FailurePolicy, GraphRunStatus, InvalidateCheckpointOptions, LanePoolConfig,
    NodeStatus, RetryPolicy, RunCondition, invalidate_checkpoint,
};
use indexmap::IndexMap;
use serde_json::{Value, json};

#[tokio::test]
async fn weighted_critical_path_order_and_typed_node_refs() {
    let started: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let t_small = task("small", {
        let s = Arc::clone(&started);
        move |_| {
            let s = Arc::clone(&s);
            async move {
                s.lock().unwrap().push("small".to_owned());
                json_output(json!(1))
            }
        }
    })
    .weight(1.0);

    let t_chain_a = task("chain-a", {
        let s = Arc::clone(&started);
        move |_| {
            let s = Arc::clone(&s);
            async move {
                s.lock().unwrap().push("chain-a".to_owned());
                Ok(NativeOutput(41u32))
            }
        }
    })
    .weight(2.0);
    let ref_a = t_chain_a.node_ref();

    let t_chain_b = task("chain-b", {
        let s = Arc::clone(&started);
        let ref_a = ref_a.clone();
        move |ctx| {
            let s = Arc::clone(&s);
            let ref_a = ref_a.clone();
            async move {
                s.lock().unwrap().push("chain-b".to_owned());
                let val = ctx.output(&ref_a).expect("typed native u32 output");
                Ok(NativeOutput(val + 1))
            }
        }
    })
    .depends_on(["chain-a"])
    .weight(5.0);
    let ref_b = t_chain_b.node_ref();

    let t_medium = task("medium", {
        let s = Arc::clone(&started);
        move |_| {
            let s = Arc::clone(&s);
            async move {
                s.lock().unwrap().push("medium".to_owned());
                json_output(json!(4))
            }
        }
    })
    .weight(4.0);

    let graph = define_graph(
        "weighted-order",
        vec![
            t_small.build(),
            t_chain_a.build(),
            t_chain_b.build(),
            t_medium.build(),
        ],
    );

    let scheduler = Scheduler::new(LanePoolConfig::with_concurrency(1)).unwrap();
    let res = scheduler
        .run(graph, GraphRunOptions::default())
        .await
        .unwrap();
    assert_eq!(res.status, GraphRunStatus::Completed);
    assert_eq!(
        *started.lock().unwrap(),
        vec!["chain-a", "chain-b", "medium", "small"]
    );
    assert_eq!(res.root_output(&ref_b), Some(42u32));
}

#[tokio::test]
async fn named_lanes_multi_slot_reservation_and_shared_run_slot() {
    let scheduler = Scheduler::new(LanePoolConfig::with_lanes([
        ("compute", Some(2)),
        ("verify", Some(1)),
    ]))
    .unwrap();

    // Hold 1 of 2 slots on `compute`, queue high-priority 2-slot & low-priority 1-slot
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut hold = scheduler
        .acquire_slot("compute", 1, 1.0, None)
        .await
        .unwrap();
    assert_eq!(scheduler.lane_stats("compute").unwrap().active_slots, 1);

    let s1 = scheduler.clone();
    let o1 = Arc::clone(&order);
    let heavy = tokio::spawn(async move {
        s1.run_slot("compute", 2, 10.0, None, || async move {
            o1.lock().unwrap().push("heavy-2slot");
        })
        .await
        .unwrap();
    });

    // Give heavy a moment to enqueue first
    tokio::time::sleep(Duration::from_millis(15)).await;

    let s2 = scheduler.clone();
    let o2 = Arc::clone(&order);
    let light = tokio::spawn(async move {
        s2.run_slot("compute", 1, 1.0, None, || async move {
            o2.lock().unwrap().push("light-1slot");
        })
        .await
        .unwrap();
    });

    tokio::time::sleep(Duration::from_millis(15)).await;
    // Light 1-slot must NOT starve heavy 2-slot!
    assert_eq!(*order.lock().unwrap(), Vec::<&str>::new());

    hold.release();
    heavy.await.unwrap();
    light.await.unwrap();
    assert_eq!(*order.lock().unwrap(), vec!["heavy-2slot", "light-1slot"]);
    assert_eq!(scheduler.lane_stats("compute").unwrap().active_slots, 0);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn branch_loop_expand_for_each_and_checkpoint_resume() {
    let store = Arc::new(InMemoryCheckpointStore::default());
    let discover_calls = Arc::new(AtomicUsize::new(0));
    let a_calls = Arc::new(AtomicUsize::new(0));
    let b_calls = Arc::new(AtomicUsize::new(0));
    let fail_b = Arc::new(Mutex::new(true));

    let make_graph = || {
        let discover_calls = Arc::clone(&discover_calls);
        let a_calls = Arc::clone(&a_calls);
        let b_calls = Arc::clone(&b_calls);
        let fail_b = Arc::clone(&fail_b);
        define_graph(
            "resume-workflow",
            vec![
                expand("group", move |manifest, _ctx| {
                    let a_calls = Arc::clone(&a_calls);
                    let b_calls = Arc::clone(&b_calls);
                    let fail_b = Arc::clone(&fail_b);
                    async move {
                        let keys: Vec<String> = serde_json::from_value(manifest.unwrap()).unwrap();
                        let nodes = keys
                            .into_iter()
                            .map(|key| {
                                let mut builder = task(key.clone(), {
                                    let a_calls = Arc::clone(&a_calls);
                                    let b_calls = Arc::clone(&b_calls);
                                    let fail_b = Arc::clone(&fail_b);
                                    let key = key.clone();
                                    move |_| {
                                        let a_calls = Arc::clone(&a_calls);
                                        let b_calls = Arc::clone(&b_calls);
                                        let fail_b = Arc::clone(&fail_b);
                                        let key = key.clone();
                                        async move {
                                            if key == "a" {
                                                a_calls.fetch_add(1, Ordering::SeqCst);
                                                return json_output(json!("A-out"));
                                            }
                                            b_calls.fetch_add(1, Ordering::SeqCst);
                                            if *fail_b.lock().unwrap() {
                                                return Err(TaskError::new("transient-b"));
                                            }
                                            json_output(json!("B-out"))
                                        }
                                    }
                                });
                                if key == "b" {
                                    builder = builder.depends_on(["a"]);
                                }
                                builder.build()
                            })
                            .collect();
                        Ok(nodes)
                    }
                })
                .discover(move |_| {
                    let discover_calls = Arc::clone(&discover_calls);
                    async move {
                        discover_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(json!(["a", "b"]))
                    }
                })
                .build(),
                branch(
                    "gate",
                    |_| async { Ok(Some("yes".to_owned())) },
                    IndexMap::from([(
                        "yes".to_owned(),
                        chain(vec![
                            task("s1", |_| async { json_output(json!(1)) }).build(),
                            task("s2", |ctx| async move {
                                let prev = ctx.output_by_id::<Value>("s1").unwrap();
                                json_output(json!({ "prev": prev }))
                            })
                            .build(),
                        ]),
                    )]),
                )
                .depends_on(["group"])
                .build(),
                for_each(
                    "items",
                    |_| async { Ok(vec!["x", "y"]) },
                    |item, _idx, _ctx| {
                        task(format!("item-{item}"), move |_| async move {
                            json_output(json!(item))
                        })
                        .build()
                    },
                )
                .depends_on(["gate"])
                .build(),
            ],
        )
    };

    let scheduler = Scheduler::new(LanePoolConfig::with_concurrency(1)).unwrap();

    // First run fails at 'b'
    let err = scheduler
        .run(
            make_graph(),
            GraphRunOptions {
                checkpoint: Some(store.clone()),
                ..GraphRunOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "GRAPH_NODE_FAILED");
    assert_eq!(discover_calls.load(Ordering::SeqCst), 1);
    assert_eq!(a_calls.load(Ordering::SeqCst), 1);
    assert_eq!(b_calls.load(Ordering::SeqCst), 1);

    // Resume: discover and 'a' MUST NOT rerun!
    *fail_b.lock().unwrap() = false;
    let resumed = scheduler
        .run(
            make_graph(),
            GraphRunOptions {
                checkpoint: Some(store.clone()),
                ..GraphRunOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(resumed.status, GraphRunStatus::Completed);
    assert_eq!(discover_calls.load(Ordering::SeqCst), 1);
    assert_eq!(a_calls.load(Ordering::SeqCst), 1);
    assert_eq!(b_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        resumed.checkpoint.outputs.get("resume-workflow/group"),
        Some(&json!({ "a": "A-out", "b": "B-out" }))
    );

    // Invalidate 'group' and verify pruning
    let saved = store.get("resume-workflow").unwrap();
    let pruned = invalidate_checkpoint(
        &saved,
        |seg| seg == "group",
        None::<fn(&str) -> bool>,
        &InvalidateCheckpointOptions::default(),
    );
    assert_eq!(pruned.status, GraphRunStatus::Running);
    assert!(!pruned.outputs.contains_key("resume-workflow/group"));
    assert!(!pruned.manifests.contains_key("resume-workflow/group"));
}

#[tokio::test]
async fn loop_convergence_exhaustion_catch_and_fail_fast_cleanup() {
    let scheduler = Scheduler::new(LanePoolConfig::with_concurrency(2)).unwrap();

    // 1. Loop require_convergence fails with GRAPH_CONVERGENCE_FAILED
    let g_exhaust = define_graph(
        "exhaust",
        vec![
            loop_node(
                "retry",
                2,
                vec![task("step", |_| async { json_output(json!("nope")) }).build()],
            )
            .until_cond(|_, _| async { Ok(false) })
            .require_convergence(true)
            .build(),
        ],
    );
    let err = scheduler
        .run(g_exhaust, GraphRunOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "GRAPH_CONVERGENCE_FAILED");

    // 2. Dynamic loop body with previous-iteration lexical lookup + catch on failure
    let g_catch = define_graph(
        "loop-catch",
        vec![
            loop_dynamic("iter", 2, |i, _| async move {
                Ok(vec![
                    task("step", move |ctx| async move {
                        let prev = ctx.output_by_id::<Value>("step");
                        if i == 0 {
                            json_output(json!("first"))
                        } else {
                            Err(TaskError::new(format!("boom-after-{prev:?}")))
                        }
                    })
                    .build(),
                ])
            })
            .catch(|_, err| async move {
                Ok(vec![
                    task("recover", move |_| {
                        let msg = err.causes[0].message.clone();
                        async move { json_output(json!(format!("caught:{msg}"))) }
                    })
                    .build(),
                ])
            })
            .build(),
        ],
    );
    let catch_res = scheduler
        .run(g_catch, GraphRunOptions::default())
        .await
        .unwrap();
    assert_eq!(catch_res.status, GraphRunStatus::Completed);
    assert_eq!(
        catch_res.checkpoint.outputs.get("loop-catch/iter"),
        Some(&json!({ "recover": "caught:boom-after-Some(String(\"first\"))" }))
    );

    // 3. Fail-fast aborts unrelated siblings while still running `any-failed` & `always` cleanup handlers
    let cleanup_ran = Arc::new(AtomicUsize::new(0));
    let cleanup_c = Arc::clone(&cleanup_ran);
    let g_cleanup = define_graph(
        "fail-fast-cleanup",
        vec![
            task("boom", |_| async {
                Err::<Value, _>(TaskError::new("primary"))
            })
            .build(),
            task("after-boom", |_| async { json_output(json!("never")) })
                .depends_on(["boom"])
                .build(),
            task("cleanup", move |ctx| {
                let cleanup_c = Arc::clone(&cleanup_c);
                async move {
                    cleanup_c.fetch_add(1, Ordering::SeqCst);
                    let err_msg = ctx.error("boom").map(|e| e.message).unwrap_or_default();
                    json_output(json!(err_msg))
                }
            })
            .depends_on(["boom"])
            .run_when(RunCondition::AnyFailed)
            .build(),
        ],
    );
    let err = scheduler
        .run(g_cleanup, GraphRunOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "GRAPH_NODE_FAILED");
    assert_eq!(cleanup_ran.load(Ordering::SeqCst), 1);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn retry_budgets_timeout_cancellation_and_continue_policy() {
    let scheduler = Scheduler::new(LanePoolConfig::with_concurrency(2)).unwrap();

    // 1. Independent infra vs logical retry budget
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let g_retry = define_graph(
        "retry-test",
        vec![
            task("flaky", move |ctx| {
                let calls_c = Arc::clone(&calls_c);
                async move {
                    let n = calls_c.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        return Err(TaskError::transient("503").with_retry_after_ms(1));
                    }
                    if n == 2 {
                        return Err(TaskError::new("logical-1"));
                    }
                    json_output(json!({ "attempt": ctx.attempt(), "calls": n }))
                }
            })
            .retry(RetryPolicy {
                max_attempts: 2,
                max_infra_retries: 2,
                backoff: BackoffStrategy::Fixed,
                base_delay_ms: 1,
                max_delay_ms: 10,
            })
            .build(),
        ],
    );
    let retry_res = scheduler
        .run(g_retry, GraphRunOptions::default())
        .await
        .unwrap();
    assert_eq!(
        retry_res.checkpoint.outputs.get("retry-test/flaky"),
        Some(&json!({ "attempt": 2, "calls": 3 }))
    );

    // 2. Task timeout returns GRAPH_TIMEOUT
    let g_timeout = define_graph(
        "task-timeout",
        vec![
            task("hang", |_| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                json_output(json!("never"))
            })
            .timeout_ms(25)
            .build(),
        ],
    );
    let err = scheduler
        .run(g_timeout, GraphRunOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "GRAPH_TIMEOUT");

    // 3. External CancellationToken drains cleanly and frees slots
    let cancel = CancellationToken::new();
    let cancel_c = cancel.clone();
    let g_cancel = define_graph(
        "cancel-drain",
        vec![
            task("wait", move |ctx| {
                let cancel_c = cancel_c.clone();
                async move {
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        cancel_c.cancel("user-abort");
                    });
                    let reason = ctx.cancel_token().cancelled().await;
                    Err::<Value, _>(TaskError::new(reason))
                }
            })
            .build(),
        ],
    );
    let cancel_res = scheduler
        .run(
            g_cancel,
            GraphRunOptions {
                cancel: Some(cancel),
                ..GraphRunOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(cancel_res.status, GraphRunStatus::Cancelled);
    assert_eq!(scheduler.lane_stats("default").unwrap().active_slots, 0);

    // 4. Continue policy runs independent branches and returns status: Failed instead of Err
    let g_cont = define_graph(
        "continue-policy",
        vec![
            task("ok", |_| async { json_output(json!("fine")) }).build(),
            task("bad", |_| async { Err::<Value, _>(TaskError::new("err")) }).build(),
        ],
    );
    let cont_res = scheduler
        .run(
            g_cont,
            GraphRunOptions {
                on_failure: FailurePolicy::Continue,
                ..GraphRunOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(cont_res.status, GraphRunStatus::Failed);
    assert_eq!(
        cont_res.statuses.get("continue-policy/ok"),
        Some(&NodeStatus::Completed)
    );
    assert_eq!(
        cont_res.statuses.get("continue-policy/bad"),
        Some(&NodeStatus::Failed)
    );
}

#[tokio::test]
async fn pre_cancelled_token_cancels_without_launching_root_tasks() {
    let scheduler = Scheduler::new(LanePoolConfig::with_concurrency(2)).unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    let ran_c = Arc::clone(&ran);

    let cancel = CancellationToken::new();
    cancel.cancel("already-cancelled");

    let graph = define_graph(
        "pre-cancelled",
        vec![
            task("root", move |_| {
                let ran_c = Arc::clone(&ran_c);
                async move {
                    ran_c.fetch_add(1, Ordering::SeqCst);
                    json_output(json!("should-not-run"))
                }
            })
            .build(),
        ],
    );

    let res = scheduler
        .run(
            graph,
            GraphRunOptions {
                cancel: Some(cancel),
                ..GraphRunOptions::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(res.status, GraphRunStatus::Cancelled);
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    assert_eq!(
        res.statuses.get("pre-cancelled/root"),
        Some(&NodeStatus::Skipped)
    );
    assert_eq!(scheduler.lane_stats("default").unwrap().active_slots, 0);
    assert_eq!(scheduler.lane_stats("default").unwrap().queued, 0);
}

#[tokio::test]
async fn per_attempt_timeout_does_not_poison_catch_and_honors_retry() {
    let scheduler = Scheduler::new(LanePoolConfig::with_concurrency(2)).unwrap();

    // 1. timeout_ms + .catch(...): catch callback MUST receive an uncancelled token!
    let catch_saw_cancelled = Arc::new(Mutex::new(None::<bool>));
    let catch_flag = Arc::clone(&catch_saw_cancelled);
    let g_catch = define_graph(
        "timeout-catch",
        vec![
            task("slow", |ctx| async move {
                // Wait for per-attempt timeout cancellation
                let _ =
                    tokio::time::timeout(Duration::from_secs(2), ctx.cancel_token().cancelled())
                        .await;
                json_output(json!("late"))
            })
            .timeout_ms(20)
            .catch(move |ctx, err| {
                let catch_flag = Arc::clone(&catch_flag);
                async move {
                    *catch_flag.lock().unwrap() = Some(ctx.cancel_token().is_cancelled());
                    assert_eq!(err.code, "GRAPH_TIMEOUT");
                    Ok(vec![
                        task("fallback", |c| async move {
                            assert!(!c.cancel_token().is_cancelled());
                            json_output(json!("recovered-after-timeout"))
                        })
                        .build(),
                    ])
                }
            })
            .build(),
        ],
    );
    let res = scheduler
        .run(g_catch, GraphRunOptions::default())
        .await
        .unwrap();
    assert_eq!(res.status, GraphRunStatus::Completed);
    assert_eq!(*catch_saw_cancelled.lock().unwrap(), Some(false));
    assert_eq!(
        res.checkpoint.outputs.get("timeout-catch/slow"),
        Some(&json!({ "fallback": "recovered-after-timeout" }))
    );

    // 2. timeout_ms + retry: first attempt times out, second attempt sees uncancelled token & succeeds!
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_c = Arc::clone(&attempts);
    let g_retry = define_graph(
        "timeout-retry",
        vec![
            task("flaky-timeout", move |ctx| {
                let attempts_c = Arc::clone(&attempts_c);
                async move {
                    assert!(
                        !ctx.cancel_token().is_cancelled(),
                        "retry attempt {} received poisoned cancellation token",
                        ctx.attempt()
                    );
                    let n = attempts_c.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    json_output(json!({ "attempt": ctx.attempt(), "calls": n }))
                }
            })
            .timeout_ms(20)
            .retry(RetryPolicy {
                max_attempts: 2,
                max_infra_retries: 0,
                backoff: BackoffStrategy::Fixed,
                base_delay_ms: 1,
                max_delay_ms: 10,
            })
            .build(),
        ],
    );
    let retry_res = scheduler
        .run(g_retry, GraphRunOptions::default())
        .await
        .unwrap();
    assert_eq!(retry_res.status, GraphRunStatus::Completed);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        retry_res
            .checkpoint
            .outputs
            .get("timeout-retry/flaky-timeout"),
        Some(&json!({ "attempt": 2, "calls": 2 }))
    );
    assert_eq!(scheduler.lane_stats("default").unwrap().active_slots, 0);
}

#[tokio::test]
async fn slot_conservation_on_dropped_or_cancelled_acquire_slot_and_early_run_exit() {
    use cadre_graph::tokio_driver::{BoxFuture, CheckpointStore};
    use cadre_graph::{GraphCheckpoint, GraphError, GraphResult};

    struct FailingStore;
    impl CheckpointStore for FailingStore {
        fn load(&self, _graph_id: &str) -> BoxFuture<'_, GraphResult<Option<GraphCheckpoint>>> {
            Box::pin(async { Ok(None) })
        }
        fn save(&self, _snapshot: GraphCheckpoint) -> BoxFuture<'_, GraphResult<()>> {
            Box::pin(async { Err(GraphError::EngineProtocol("disk full".into())) })
        }
    }

    // 1. Dropping a queued acquire_slot future cancels its waiter and unblocks head-of-line!
    let scheduler = Scheduler::new(LanePoolConfig::with_lanes([("compute", Some(2))])).unwrap();
    let mut hold = scheduler
        .acquire_slot("compute", 1, 1.0, None)
        .await
        .unwrap();
    assert_eq!(scheduler.lane_stats("compute").unwrap().active_slots, 1);

    // Enqueue a high-priority 2-slot waiter and drop its future via timeout
    let timed = tokio::time::timeout(
        Duration::from_millis(20),
        scheduler.acquire_slot("compute", 2, 10.0, None),
    )
    .await;
    assert!(timed.is_err(), "2-slot waiter should time out and drop");
    assert_eq!(scheduler.lane_stats("compute").unwrap().queued, 0);

    // A 1-slot waiter can now acquire immediately (proving the dropped 2-slot waiter didn't block HOL)
    let mut second = scheduler
        .acquire_slot("compute", 1, 1.0, None)
        .await
        .unwrap();
    assert_eq!(scheduler.lane_stats("compute").unwrap().active_slots, 2);

    // Cancel a queued waiter via CancellationToken racing with release
    let tok = CancellationToken::new();
    let s_c = scheduler.clone();
    let tok_c = tok.clone();
    let cancelled_waiter =
        tokio::spawn(async move { s_c.acquire_slot("compute", 1, 5.0, Some(&tok_c)).await });
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert_eq!(scheduler.lane_stats("compute").unwrap().queued, 1);
    tok.cancel("abort-waiter");
    hold.release();
    let _ = cancelled_waiter.await.unwrap();
    second.release();
    assert_eq!(scheduler.lane_stats("compute").unwrap().active_slots, 0);
    assert_eq!(scheduler.lane_stats("compute").unwrap().queued, 0);

    // 2. Early exit when CheckpointStore::save fails releases all active leases & queued waiters!
    let run_sched = Scheduler::new(LanePoolConfig::with_concurrency(2)).unwrap();
    let g_early = define_graph(
        "early-exit",
        vec![
            task("fast", |_| async { json_output(json!("done")) }).build(),
            task("slow-1", |_| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                json_output(json!("slow"))
            })
            .build(),
            task("queued-1", |_| async { json_output(json!("queued")) }).build(),
        ],
    );
    let err = run_sched
        .run(
            g_early,
            GraphRunOptions {
                checkpoint: Some(Arc::new(FailingStore)),
                ..GraphRunOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "GRAPH_ENGINE_PROTOCOL");
    assert_eq!(run_sched.lane_stats("default").unwrap().active_slots, 0);
    assert_eq!(run_sched.lane_stats("default").unwrap().queued, 0);

    // 3. Dropping a running Scheduler::run future mid-execution releases all active leases & waiters!
    let drop_sched = Scheduler::new(LanePoolConfig::with_concurrency(1)).unwrap();
    let g_drop = define_graph(
        "drop-run",
        vec![
            task("hold-slot", |_| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                json_output(json!("never"))
            })
            .build(),
            task("wait-slot", |_| async { json_output(json!("never")) }).build(),
        ],
    );
    let timed_run = tokio::time::timeout(
        Duration::from_millis(30),
        drop_sched.run(g_drop, GraphRunOptions::default()),
    )
    .await;
    assert!(timed_run.is_err());
    // Allow any spawned waiter tasks a tick to observe channel closure
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(drop_sched.lane_stats("default").unwrap().active_slots, 0);
    assert_eq!(drop_sched.lane_stats("default").unwrap().queued, 0);
}

#[tokio::test]
async fn high_max_iterations_static_loop_registers_lazily_and_emits_rfc3339_timestamps() {
    let scheduler = Scheduler::new(LanePoolConfig::with_concurrency(2)).unwrap();
    let g = define_graph(
        "lazy-loop",
        vec![
            loop_node(
                "huge",
                1_000_000,
                vec![task("step", |_| async { json_output(json!(1)) }).build()],
            )
            .until_cond(|_, iter| async move { Ok(iter >= 2) })
            .build(),
        ],
    );
    let res = scheduler.run(g, GraphRunOptions::default()).await.unwrap();
    assert_eq!(res.status, GraphRunStatus::Completed);
    assert_eq!(
        res.checkpoint.outputs["lazy-loop/huge"]["iterations"],
        json!(2)
    );
    assert!(res.checkpoint.started_at.ends_with('Z'));
    assert!(res.checkpoint.updated_at.ends_with('Z'));
    assert_eq!(&res.checkpoint.started_at[10..11], "T");
}
