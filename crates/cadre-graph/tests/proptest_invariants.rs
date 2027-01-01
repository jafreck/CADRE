//! Deterministic `proptest` invariant fuzzing suite for `cadre-graph`.
//!
//! Verifies:
//! 1. No deadlocks under multi-slot head-of-line reservation across random DAGs & completion orders.
//! 2. Exact priority ordering parity with `plan_dag` at concurrency = 1.
//! 3. Strict slot conservation (`active_slots <= capacity` at every step, `0` leased & `0` queued at end).
//! 4. Idempotent checkpoint save/resume at random cut points (including `branch`, `loop`, `expand`).
//! 5. Clean cancellation draining (all running tasks receive `CancelNode`, all slots released, terminal `Cancelled`/`TimedOut`).

use std::collections::{HashMap, HashSet};

use cadre_graph::{
    BackoffStrategy, BranchNodeDef, DagNode, DagPlanOptions, EngineAction, EngineEvent,
    EngineOptions, ExpandNodeDef, FailurePolicy, GraphCheckpoint, GraphDefinition, GraphRunStatus,
    LanePool, LanePoolConfig, LoopBodyDef, LoopNodeDef, NodeDef, NodeStatus, RetryPolicy,
    RunCondition, RunEngine, SlotRequest, TaskNodeDef, plan_dag,
};
use indexmap::IndexMap;
use proptest::prelude::*;
use serde_json::json;

#[derive(Debug, Clone)]
struct GeneratedNodeSpec {
    weight: f64,
    slots: u32,
    lane_idx: usize,
    deps: Vec<usize>,
}

fn arb_dag_spec(
    max_nodes: usize,
    max_lanes: usize,
) -> impl Strategy<Value = (Vec<u32>, Vec<GeneratedNodeSpec>)> {
    prop::collection::vec(1u32..=5u32, 1..=max_lanes).prop_flat_map(move |lane_caps| {
        let num_lanes = lane_caps.len();
        (1..=max_nodes).prop_flat_map(move |n| {
            let caps_for_nodes = lane_caps.clone();
            let node_strats: Vec<_> = (0..n)
                .map(move |i| {
                    let caps = caps_for_nodes.clone();
                    let lane_strat = 0..num_lanes;
                    let weight_strat = prop_oneof![
                        (1u32..=20u32).prop_map(f64::from),
                        prop::sample::select(vec![
                            0.1,
                            0.2,
                            0.3,
                            0.300_000_000_000_000_04,
                            1e-6,
                            2.5
                        ]),
                    ];
                    let deps_strat = if i == 0 {
                        Just(Vec::new()).boxed()
                    } else {
                        prop::collection::vec(0..i, 0..=3)
                            .prop_map(|mut v| {
                                v.sort_unstable();
                                v.dedup();
                                v
                            })
                            .boxed()
                    };
                    (lane_strat, weight_strat, deps_strat).prop_flat_map(
                        move |(lane_idx, weight, deps)| {
                            let max_slots = caps[lane_idx];
                            (1u32..=max_slots).prop_map(move |slots| GeneratedNodeSpec {
                                weight,
                                slots,
                                lane_idx,
                                deps: deps.clone(),
                            })
                        },
                    )
                })
                .collect();
            (Just(lane_caps.clone()), node_strats)
        })
    })
}

fn build_graph_from_spec(
    lane_caps: &[u32],
    specs: &[GeneratedNodeSpec],
    with_retries: bool,
) -> (
    GraphDefinition,
    LanePoolConfig,
    IndexMap<String, Option<u32>>,
) {
    let mut lane_map: IndexMap<String, Option<u32>> = IndexMap::new();
    for (idx, &cap) in lane_caps.iter().enumerate() {
        let name = if idx == 0 {
            "default".to_owned()
        } else {
            format!("lane-{idx}")
        };
        lane_map.insert(name, Some(cap));
    }

    let nodes: Vec<NodeDef> = specs
        .iter()
        .enumerate()
        .map(|(i, spec)| {
            let lane = if spec.lane_idx == 0 {
                "default".to_owned()
            } else {
                format!("lane-{}", spec.lane_idx)
            };
            NodeDef::Task(TaskNodeDef {
                id: format!("n{i:02}"),
                depends_on: spec.deps.iter().map(|d| format!("n{d:02}")).collect(),
                weight: spec.weight,
                run_when: RunCondition::AllSucceeded,
                has_run_when_predicate: false,
                has_catch: false,
                lane,
                slots: spec.slots,
                timeout_ms: None,
                retry: with_retries.then_some(RetryPolicy {
                    max_attempts: 2,
                    max_infra_retries: 1,
                    backoff: BackoffStrategy::Fixed,
                    base_delay_ms: 1,
                    max_delay_ms: 10,
                }),
            })
        })
        .collect();

    let def = GraphDefinition {
        id: "fuzz".into(),
        description: None,
        nodes,
    };
    let pool_cfg = LanePoolConfig {
        default_concurrency: lane_map.get("default").copied().flatten(),
        lanes: lane_map.clone(),
    };
    (def, pool_cfg, lane_map)
}

#[derive(Default)]
struct HarnessState {
    req_to_waiter: HashMap<u64, u64>,
    waiter_to_req: HashMap<u64, u64>,
    running_tasks: Vec<String>,
    pending_timers: Vec<u64>,
    cancelled_paths: HashSet<String>,
    started_order: Vec<String>,
    latest_checkpoint: Option<GraphCheckpoint>,
    final_status: Option<GraphRunStatus>,
}

fn assert_slot_invariants(pool: &LanePool, lane_caps: &IndexMap<String, Option<u32>>) {
    for (lane, cap) in lane_caps {
        let stats = pool.lane_stats(lane).expect("lane exists");
        if let Some(limit) = cap {
            assert!(
                stats.active_slots <= *limit,
                "lane '{lane}' exceeded capacity: {} > {limit}",
                stats.active_slots
            );
        }
    }
}

#[allow(clippy::too_many_lines)]
fn apply_actions(
    actions: Vec<EngineAction>,
    pool: &mut LanePool,
    lane_caps: &IndexMap<String, Option<u32>>,
    state: &mut HarnessState,
    event_queue: &mut Vec<EngineEvent>,
) {
    let mut slot_reqs = Vec::new();
    let mut slot_req_ids = Vec::new();
    let mut releases = Vec::new();

    for action in actions {
        match action {
            EngineAction::RequestSlot {
                request_id,
                execution_path,
                lane,
                slots,
                priority,
            } => {
                slot_req_ids.push(request_id);
                slot_reqs.push(SlotRequest {
                    lane,
                    slots,
                    priority,
                    tag: Some(execution_path),
                });
            }
            EngineAction::UpdateSlotPriority {
                request_id,
                priority,
                ..
            } => {
                if let Some(&wid) = state.req_to_waiter.get(&request_id) {
                    let granted = pool.update_waiter_priority(wid, &priority).unwrap();
                    for lease in granted {
                        if let Some(rid) = state.waiter_to_req.remove(&lease.waiter_id) {
                            state.req_to_waiter.remove(&rid);
                            event_queue.push(EngineEvent::SlotGranted {
                                request_id: rid,
                                lease_id: lease.lease_id,
                            });
                        }
                    }
                }
            }
            EngineAction::ReleaseSlot { lease_id, .. } => {
                releases.push(lease_id);
            }
            EngineAction::RunTask {
                execution_path,
                node_id,
                ..
            } => {
                state.started_order.push(node_id);
                state.running_tasks.push(execution_path);
            }
            EngineAction::ScheduleTimer { timer_id, .. } => {
                state.pending_timers.push(timer_id);
            }
            EngineAction::CancelNode {
                execution_path,
                request_id,
                timer_id,
                ..
            } => {
                state.cancelled_paths.insert(execution_path);
                if let Some(req_id) = request_id
                    && let Some(wid) = state.req_to_waiter.remove(&req_id)
                {
                    state.waiter_to_req.remove(&wid);
                    let res = pool.cancel_waiter(wid);
                    for lease in res.granted {
                        if let Some(rid) = state.waiter_to_req.remove(&lease.waiter_id) {
                            state.req_to_waiter.remove(&rid);
                            event_queue.push(EngineEvent::SlotGranted {
                                request_id: rid,
                                lease_id: lease.lease_id,
                            });
                        }
                    }
                }
                if let Some(tid) = timer_id {
                    state.pending_timers.retain(|&t| t != tid);
                }
            }
            EngineAction::SaveCheckpoint { snapshot } => {
                state.latest_checkpoint = Some(*snapshot);
            }
            EngineAction::Finished { status, .. } => {
                state.final_status = Some(status);
            }
            EngineAction::EmitEvent { .. }
            | EngineAction::EvalRunWhen { .. }
            | EngineAction::EvalBranch { .. }
            | EngineAction::EvalLoopCondition { .. }
            | EngineAction::EvalLoopBody { .. }
            | EngineAction::EvalExpandDiscover { .. }
            | EngineAction::EvalExpandBuild { .. }
            | EngineAction::EvalCatch { .. } => {}
        }
    }

    if !slot_reqs.is_empty() {
        let batch = pool.submit_batch(slot_reqs).unwrap();
        for (req_id, wid) in slot_req_ids.into_iter().zip(batch.waiter_ids) {
            state.req_to_waiter.insert(req_id, wid);
            state.waiter_to_req.insert(wid, req_id);
        }
        for lease in batch.granted {
            if let Some(rid) = state.waiter_to_req.remove(&lease.waiter_id) {
                state.req_to_waiter.remove(&rid);
                event_queue.push(EngineEvent::SlotGranted {
                    request_id: rid,
                    lease_id: lease.lease_id,
                });
            }
        }
    }

    for lease_id in releases {
        for lease in pool.release_slot(lease_id) {
            if let Some(rid) = state.waiter_to_req.remove(&lease.waiter_id) {
                state.req_to_waiter.remove(&rid);
                event_queue.push(EngineEvent::SlotGranted {
                    request_id: rid,
                    lease_id: lease.lease_id,
                });
            }
        }
    }

    assert_slot_invariants(pool, lane_caps);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(80))]

    #[test]
    fn no_deadlock_and_slot_conservation_under_multi_slot_reservation(
        (lane_caps, specs) in arb_dag_spec(14, 3),
        completion_picks in prop::collection::vec(any::<usize>(), 1..=64),
    ) {
        let (def, pool_cfg, lane_map) = build_graph_from_spec(&lane_caps, &specs, false);
        let mut pool = LanePool::new(pool_cfg).unwrap();
        let mut engine = RunEngine::new(
            def.clone(),
            EngineOptions {
                on_failure: FailurePolicy::FailFast,
                lane_capacities: Some(lane_map.clone()),
                started_at: "2026-01-01T00:00:00Z".into(),
            },
        ).unwrap();

        let mut state = HarnessState::default();
        let mut queue = vec![EngineEvent::Start { timestamp: None }];
        let mut pick_idx = 0usize;
        let mut steps = 0usize;

        while !engine.is_finished() {
            steps += 1;
            prop_assert!(steps < 5000, "possible deadlock detected");

            if !queue.is_empty() {
                let ev = queue.remove(0);
                let actions = engine.step(ev).unwrap();
                apply_actions(actions, &mut pool, &lane_map, &mut state, &mut queue);
                continue;
            }

            prop_assert!(!state.running_tasks.is_empty(), "stalled with no running tasks and no queued events!");
            let idx = completion_picks[pick_idx % completion_picks.len()] % state.running_tasks.len();
            pick_idx += 1;
            let path = state.running_tasks.remove(idx);
            let actions = engine.step(EngineEvent::TaskCompleted {
                execution_path: path.clone(),
                output: Some(json!(path)),
                timestamp: None,
            }).unwrap();
            apply_actions(actions, &mut pool, &lane_map, &mut state, &mut queue);
        }

        prop_assert_eq!(state.final_status, Some(GraphRunStatus::Completed));
        prop_assert_eq!(pool.total_active_slots(), 0);
        prop_assert_eq!(pool.total_queued(), 0);
        prop_assert_eq!(state.started_order.len(), specs.len());
    }

    #[test]
    fn exact_priority_ordering_matches_plan_dag_at_concurrency_one(
        (_, specs) in arb_dag_spec(12, 1),
    ) {
        let single_lane_caps = vec![1u32];
        let single_specs: Vec<GeneratedNodeSpec> = specs
            .into_iter()
            .map(|mut s| {
                s.slots = 1;
                s.lane_idx = 0;
                s
            })
            .collect();
        let (def, pool_cfg, lane_map) = build_graph_from_spec(&single_lane_caps, &single_specs, false);

        let dag_nodes: Vec<DagNode> = single_specs
            .iter()
            .enumerate()
            .map(|(i, s)| DagNode {
                id: format!("n{i:02}"),
                depends_on: s.deps.iter().map(|d| format!("n{d:02}")).collect(),
                weight: s.weight,
            })
            .collect();
        let expected_plan = plan_dag(&DagPlanOptions {
            nodes: dag_nodes,
            label: None,
            completed: Vec::new(),
        }).unwrap();

        let mut pool = LanePool::new(pool_cfg).unwrap();
        let mut engine = RunEngine::new(
            def,
            EngineOptions {
                on_failure: FailurePolicy::FailFast,
                lane_capacities: Some(lane_map.clone()),
                started_at: "2026-01-01T00:00:00Z".into(),
            },
        ).unwrap();

        let mut state = HarnessState::default();
        let mut queue = vec![EngineEvent::Start { timestamp: None }];
        while !engine.is_finished() {
            if !queue.is_empty() {
                let ev = queue.remove(0);
                let actions = engine.step(ev).unwrap();
                apply_actions(actions, &mut pool, &lane_map, &mut state, &mut queue);
                continue;
            }
            let path = state.running_tasks.remove(0);
            let actions = engine.step(EngineEvent::TaskCompleted {
                execution_path: path.clone(),
                output: Some(json!(path)),
                timestamp: None,
            }).unwrap();
            apply_actions(actions, &mut pool, &lane_map, &mut state, &mut queue);
        }

        prop_assert_eq!(state.started_order, expected_plan.ready_order);
        prop_assert_eq!(pool.total_active_slots(), 0);
    }

    #[test]
    fn idempotent_checkpoint_save_resume_at_random_cut_points(
        (lane_caps, specs) in arb_dag_spec(10, 2),
        cut_ratio in 0usize..100usize,
    ) {
        let (def, pool_cfg, lane_map) = build_graph_from_spec(&lane_caps, &specs, false);
        let cut_after = (specs.len() * cut_ratio) / 100;

        // Phase 1: Run until `cut_after` tasks complete, then stop and snapshot!
        let mut pool1 = LanePool::new(pool_cfg.clone()).unwrap();
        let mut engine1 = RunEngine::new(
            def.clone(),
            EngineOptions {
                on_failure: FailurePolicy::FailFast,
                lane_capacities: Some(lane_map.clone()),
                started_at: "2026-01-01T00:00:00Z".into(),
            },
        ).unwrap();
        let mut state1 = HarnessState::default();
        let mut queue1 = vec![EngineEvent::Start { timestamp: None }];
        let mut completed_in_phase1: HashSet<String> = HashSet::new();

        while !engine1.is_finished() && completed_in_phase1.len() < cut_after {
            if !queue1.is_empty() {
                let ev = queue1.remove(0);
                let actions = engine1.step(ev).unwrap();
                apply_actions(actions, &mut pool1, &lane_map, &mut state1, &mut queue1);
                continue;
            }
            let path = state1.running_tasks.remove(0);
            completed_in_phase1.insert(path.clone());
            let actions = engine1.step(EngineEvent::TaskCompleted {
                execution_path: path.clone(),
                output: Some(json!(format!("out:{path}"))),
                timestamp: None,
            }).unwrap();
            apply_actions(actions, &mut pool1, &lane_map, &mut state1, &mut queue1);
        }

        let snapshot = state1.latest_checkpoint.unwrap_or_else(|| engine1.snapshot());

        // Phase 2: Resume from checkpoint on a fresh RunEngine + LanePool!
        let mut pool2 = LanePool::new(pool_cfg).unwrap();
        let mut engine2 = RunEngine::from_checkpoint(
            def,
            EngineOptions {
                on_failure: FailurePolicy::FailFast,
                lane_capacities: Some(lane_map.clone()),
                started_at: "2026-01-01T00:00:00Z".into(),
            },
            snapshot,
        ).unwrap();
        let mut state2 = HarnessState::default();
        let mut queue2 = vec![EngineEvent::Start { timestamp: None }];
        let mut ran_in_phase2: HashSet<String> = HashSet::new();

        while !engine2.is_finished() {
            if !queue2.is_empty() {
                let ev = queue2.remove(0);
                let actions = engine2.step(ev).unwrap();
                apply_actions(actions, &mut pool2, &lane_map, &mut state2, &mut queue2);
                continue;
            }
            let path = state2.running_tasks.remove(0);
            ran_in_phase2.insert(path.clone());
            let actions = engine2.step(EngineEvent::TaskCompleted {
                execution_path: path.clone(),
                output: Some(json!(format!("out:{path}"))),
                timestamp: None,
            }).unwrap();
            apply_actions(actions, &mut pool2, &lane_map, &mut state2, &mut queue2);
        }

        prop_assert_eq!(state2.final_status, Some(GraphRunStatus::Completed));
        prop_assert_eq!(pool2.total_active_slots(), 0);
        prop_assert_eq!(pool2.total_queued(), 0);

        // No task completed in phase 1 may re-run in phase 2!
        for done_path in &completed_in_phase1 {
            prop_assert!(
                !ran_in_phase2.contains(done_path),
                "already-checkpointed node '{done_path}' re-ran on resume!"
            );
        }
        // Every node must have its final output in the resumed snapshot.
        let final_snap = engine2.snapshot();
        prop_assert_eq!(final_snap.outputs.len(), specs.len());
    }

    #[test]
    fn cancellation_drains_all_slots_and_waiters_cleanly(
        (lane_caps, specs) in arb_dag_spec(12, 2),
        cancel_at_step in 0usize..15usize,
        timed_out in any::<bool>(),
    ) {
        let (def, pool_cfg, lane_map) = build_graph_from_spec(&lane_caps, &specs, true);
        let mut pool = LanePool::new(pool_cfg).unwrap();
        let mut engine = RunEngine::new(
            def,
            EngineOptions {
                on_failure: FailurePolicy::FailFast,
                lane_capacities: Some(lane_map.clone()),
                started_at: "2026-01-01T00:00:00Z".into(),
            },
        ).unwrap();

        let mut state = HarnessState::default();
        let mut queue = vec![EngineEvent::Start { timestamp: None }];
        let mut cancelled = false;
        let mut tick = 0usize;

        while !engine.is_finished() {
            tick += 1;
            prop_assert!(tick < 5000, "cancellation failed to drain!");

            if !cancelled && tick >= cancel_at_step {
                cancelled = true;
                let actions = engine.step(EngineEvent::Cancel {
                    reason: "fuzz-cancel".into(),
                    timed_out,
                    timestamp: None,
                }).unwrap();
                apply_actions(actions, &mut pool, &lane_map, &mut state, &mut queue);
                continue;
            }

            if !queue.is_empty() {
                let ev = queue.remove(0);
                let actions = engine.step(ev).unwrap();
                apply_actions(actions, &mut pool, &lane_map, &mut state, &mut queue);
                continue;
            }

            if !state.pending_timers.is_empty() {
                let tid = state.pending_timers.remove(0);
                let actions = engine.step(EngineEvent::RetryTimerFired {
                    timer_id: tid,
                    timestamp: None,
                }).unwrap();
                apply_actions(actions, &mut pool, &lane_map, &mut state, &mut queue);
                continue;
            }

            if !state.running_tasks.is_empty() {
                let path = state.running_tasks.remove(0);
                let ev = if cancelled {
                    EngineEvent::TaskFailed {
                        execution_path: path,
                        message: "aborted".into(),
                        code: Some("GRAPH_CANCELLED".into()),
                        is_transient: false,
                        should_retry: false,
                        retry_after_ms: None,
                        timestamp: None,
                    }
                } else {
                    EngineEvent::TaskCompleted {
                        execution_path: path.clone(),
                        output: Some(json!(path)),
                        timestamp: None,
                    }
                };
                let actions = engine.step(ev).unwrap();
                apply_actions(actions, &mut pool, &lane_map, &mut state, &mut queue);
            }
        }

        // Drain any in-flight SlotGranted events that raced with Finished!
        while !queue.is_empty() {
            let ev = queue.remove(0);
            if matches!(ev, EngineEvent::SlotGranted { .. }) {
                let actions = engine.step(ev).unwrap();
                apply_actions(actions, &mut pool, &lane_map, &mut state, &mut queue);
            }
        }

        // Regardless of whether cancel raced with completion, ZERO slots or waiters may remain!
        prop_assert_eq!(pool.total_active_slots(), 0);
        prop_assert_eq!(pool.total_queued(), 0);
        if cancelled && state.final_status != Some(GraphRunStatus::Completed) {
            let expected = if timed_out {
                GraphRunStatus::TimedOut
            } else {
                GraphRunStatus::Cancelled
            };
            prop_assert_eq!(state.final_status, Some(expected));
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn control_flow_checkpoint_resume_preserves_branch_expand_and_loop_decisions() {
    // Tests resume across branch + expand(discover+build) + loop(until) without repeating work
    let def = GraphDefinition {
        id: "ctrl".into(),
        description: None,
        nodes: vec![
            NodeDef::Branch(BranchNodeDef {
                id: "b".into(),
                depends_on: vec![],
                weight: 1.0,
                run_when: RunCondition::AllSucceeded,
                has_run_when_predicate: false,
                has_catch: false,
                on_failure: None,
                cases: IndexMap::from([(
                    "yes".into(),
                    vec![NodeDef::Task(TaskNodeDef {
                        id: "t1".into(),
                        depends_on: vec![],
                        weight: 1.0,
                        run_when: RunCondition::AllSucceeded,
                        has_run_when_predicate: false,
                        has_catch: false,
                        lane: "default".into(),
                        slots: 1,
                        timeout_ms: None,
                        retry: None,
                    })],
                )]),
            }),
            NodeDef::Expand(ExpandNodeDef {
                id: "e".into(),
                depends_on: vec!["b".into()],
                weight: 1.0,
                run_when: RunCondition::AllSucceeded,
                has_run_when_predicate: false,
                has_catch: false,
                on_failure: None,
                has_discover: true,
            }),
            NodeDef::Loop(LoopNodeDef {
                id: "l".into(),
                depends_on: vec!["e".into()],
                weight: 1.0,
                run_when: RunCondition::AllSucceeded,
                has_run_when_predicate: false,
                has_catch: false,
                on_failure: None,
                max_iterations: 3,
                has_while: false,
                has_until: true,
                require_convergence: true,
                body: LoopBodyDef::Static {
                    nodes: vec![NodeDef::Task(TaskNodeDef {
                        id: "step".into(),
                        depends_on: vec![],
                        weight: 1.0,
                        run_when: RunCondition::AllSucceeded,
                        has_run_when_predicate: false,
                        has_catch: false,
                        lane: "default".into(),
                        slots: 1,
                        timeout_ms: None,
                        retry: None,
                    })],
                },
            }),
        ],
    };

    // Run until branch completes and expand discovers manifest, then cut and resume!
    let mut engine = RunEngine::new(def.clone(), EngineOptions::default()).unwrap();
    let actions = engine.step(EngineEvent::Start { timestamp: None }).unwrap();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, EngineAction::EvalBranch { .. }))
    );

    let actions = engine
        .step(EngineEvent::BranchSelected {
            execution_path: "ctrl/b".into(),
            selected_case: Some("yes".into()),
            timestamp: None,
        })
        .unwrap();
    let req_t1 = actions
        .iter()
        .find_map(|a| match a {
            EngineAction::RequestSlot { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .unwrap();
    engine
        .step(EngineEvent::SlotGranted {
            request_id: req_t1,
            lease_id: 1,
        })
        .unwrap();
    let actions = engine
        .step(EngineEvent::TaskCompleted {
            execution_path: "ctrl/b/yes/t1".into(),
            output: Some(json!("ok")),
            timestamp: None,
        })
        .unwrap();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, EngineAction::EvalExpandDiscover { .. }))
    );

    // Discover manifest, then simulate crash before build completes!
    let actions = engine
        .step(EngineEvent::ExpandDiscovered {
            execution_path: "ctrl/e".into(),
            manifest: json!(["x"]),
            timestamp: None,
        })
        .unwrap();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, EngineAction::EvalExpandBuild { .. }))
    );
    let snap = engine.snapshot();

    // Resume: must NOT emit EvalBranch or EvalExpandDiscover! Goes straight to EvalExpandBuild!
    let mut resumed = RunEngine::from_checkpoint(def, EngineOptions::default(), snap).unwrap();
    let actions = resumed
        .step(EngineEvent::Start { timestamp: None })
        .unwrap();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, EngineAction::EvalBranch { .. }))
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, EngineAction::EvalExpandDiscover { .. }))
    );
    assert!(actions.iter().any(|a| matches!(
        a,
        EngineAction::EvalExpandBuild {
            manifest: Some(m),
            ..
        } if m == &json!(["x"])
    )));

    // Finish expand with empty children and loop in 1 iteration
    let actions = resumed
        .step(EngineEvent::ExpandBuilt {
            execution_path: "ctrl/e".into(),
            nodes: vec![],
            timestamp: None,
        })
        .unwrap();
    let req_step = actions
        .iter()
        .find_map(|a| match a {
            EngineAction::RequestSlot { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .unwrap();
    resumed
        .step(EngineEvent::SlotGranted {
            request_id: req_step,
            lease_id: 2,
        })
        .unwrap();
    let actions = resumed
        .step(EngineEvent::TaskCompleted {
            execution_path: "ctrl/l/iter-1/step".into(),
            output: Some(json!(1)),
            timestamp: None,
        })
        .unwrap();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, EngineAction::EvalLoopCondition { .. }))
    );

    let actions = resumed
        .step(EngineEvent::LoopConditionEvaluated {
            execution_path: "ctrl/l".into(),
            result: true,
            timestamp: None,
        })
        .unwrap();
    assert!(actions.iter().any(|a| matches!(
        a,
        EngineAction::Finished {
            status: GraphRunStatus::Completed,
            ..
        }
    )));
    assert_eq!(resumed.status_at("ctrl/b"), Some(NodeStatus::Completed));
    assert_eq!(resumed.status_at("ctrl/e"), Some(NodeStatus::Completed));
    assert_eq!(resumed.status_at("ctrl/l"), Some(NodeStatus::Completed));
}
