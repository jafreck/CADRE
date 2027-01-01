//! Synchronous N-API bindings for `cadre-graph` (`planDag`, `LanePool`, `RunEngine`,
//! versioned checkpoints, segment validation, and retry policy evaluation).
//!
//! Zero async FFI callbacks: every operation is pure synchronous event-in /
//! action-batch-out so Node.js drives Promises, `AbortSignal`, timers, and
//! arbitrary JS task outputs natively.

#![allow(clippy::needless_pass_by_value)]

use std::collections::{HashMap, HashSet};

use cadre_graph::{
    DagNode, DagPlanOptions, EngineEvent, EngineOptions, GraphCheckpoint, GraphDefinition,
    GraphError, InvalidateCheckpointOptions, LanePool, LanePoolConfig, RetryPolicy, RetryState,
    RunEngine, SlotPriority, SlotRequest, invalidate_checkpoint, is_valid_segment,
    normalize_capacity_f64, plan_dag as core_plan_dag, validate_checkpoint_compatibility,
};
use napi_derive::napi;
use serde_json::Value;

use crate::error::encode_graph_error;

/// Input node specification for `planDag`.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct NativeDagNode {
    /// Unique identifier within the DAG.
    pub id: String,
    /// Upstream dependency node IDs.
    pub depends_on: Option<Vec<String>>,
    /// Scheduling weight (finite non-negative; defaults to `1`).
    pub weight: Option<f64>,
}

/// Options object passed to `planDag`.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct NativeDagPlanOptions {
    /// Nodes comprising the DAG.
    pub nodes: Vec<NativeDagNode>,
    /// Optional label for diagnostic messages (defaults to `"DAG"`).
    pub label: Option<String>,
    /// Already-completed node IDs excluded from `readyOrder`.
    pub completed: Option<Vec<String>>,
}

/// Lane pool initialization options.
#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct NativeLanePoolConfig {
    /// Default lane capacity (`undefined` or `Infinity` = unbounded).
    pub default_concurrency: Option<f64>,
    /// Named lanes mapped to capacities (`Infinity` = unbounded).
    pub lanes: Option<HashMap<String, f64>>,
}

/// Point-in-time lane utilization statistics.
#[napi(object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeLaneStats {
    /// Lane capacity (`None` means unbounded / `Infinity`).
    pub capacity: Option<u32>,
    /// Currently leased slots.
    pub active_slots: u32,
    /// Number of queued waiters.
    pub queued: u32,
}

fn parse_u64_id(value: f64, label: &str) -> Result<u64, GraphError> {
    if !value.is_finite() || value < 0.0 || value.fract() != 0.0 {
        return Err(GraphError::EngineProtocol(format!(
            "{label} must be a non-negative integer (received {value})"
        )));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(value as u64)
}

fn parse_json<T: serde::de::DeserializeOwned>(
    value: Value,
    context: &str,
) -> Result<T, GraphError> {
    serde_json::from_value(value)
        .map_err(|err| GraphError::InvalidDefinition(format!("invalid {context}: {err}")))
}

fn to_json<T: serde::Serialize>(value: &T, context: &str) -> Result<Value, GraphError> {
    serde_json::to_value(value)
        .map_err(|err| GraphError::EngineProtocol(format!("failed to serialize {context}: {err}")))
}

fn plan_dag_impl(options: NativeDagPlanOptions) -> Result<Value, GraphError> {
    let nodes = options
        .nodes
        .into_iter()
        .map(|n| DagNode {
            id: n.id,
            depends_on: n.depends_on.unwrap_or_default(),
            weight: n.weight.unwrap_or(1.0),
        })
        .collect();
    let plan = core_plan_dag(&DagPlanOptions {
        nodes,
        label: options.label,
        completed: options.completed.unwrap_or_default(),
    })?;
    to_json(&plan, "DagPlan")
}

/// Compute exact-decimal critical-path metrics, topological order, and priority-ready order
/// for a weighted DAG.
#[napi]
pub fn plan_dag(options: NativeDagPlanOptions) -> napi::Result<Value> {
    plan_dag_impl(options).map_err(|e| encode_graph_error(&e))
}

/// Validate a graph path segment (`graph.id`, node ID, or control-flow segment).
#[napi]
pub fn is_valid_graph_segment(segment: String) -> bool {
    is_valid_segment(&segment)
}

/// Validate structural compatibility between a `GraphDefinition` and a v1 `GraphCheckpoint`.
#[napi]
pub fn validate_graph_checkpoint(definition: Value, snapshot: Value) -> napi::Result<()> {
    let def: GraphDefinition =
        parse_json(definition, "GraphDefinition").map_err(|e| encode_graph_error(&e))?;
    let cp: GraphCheckpoint = parse_json(snapshot, "GraphCheckpoint")
        .map_err(|e| encode_graph_error(&GraphError::CheckpointMismatch(e.to_string())))?;
    validate_checkpoint_compatibility(&def, &cp).map_err(|e| encode_graph_error(&e))
}

/// Prune checkpoint state whose execution path contains any segment in `segments_to_invalidate`
/// (plus optional metadata keys).
#[napi]
pub fn invalidate_graph_checkpoint(
    snapshot: Value,
    segments_to_invalidate: Vec<String>,
    metadata_keys_to_invalidate: Option<Vec<String>>,
    force_reset_status: Option<bool>,
    updated_at: Option<String>,
) -> napi::Result<Value> {
    let cp: GraphCheckpoint = parse_json(snapshot, "GraphCheckpoint")
        .map_err(|e| encode_graph_error(&GraphError::CheckpointMismatch(e.to_string())))?;
    let seg_set: HashSet<String> = segments_to_invalidate.into_iter().collect();
    let meta_set: Option<HashSet<String>> =
        metadata_keys_to_invalidate.map(|keys| keys.into_iter().collect());

    let pruned = invalidate_checkpoint(
        &cp,
        |seg| seg_set.contains(seg),
        meta_set
            .as_ref()
            .map(|keys| move |k: &str| keys.contains(k)),
        &InvalidateCheckpointOptions {
            force_reset_status: force_reset_status.unwrap_or(false),
            updated_at,
        },
    );
    to_json(&pruned, "GraphCheckpoint").map_err(|e| encode_graph_error(&e))
}

/// Evaluate one step of `RetryPolicy` / `RetryState` synchronously for standalone JS retry callers.
#[napi]
pub fn evaluate_retry_decision(
    policy: Value,
    logical_attempts_completed: u32,
    infra_retries_used: u32,
    is_transient: bool,
    should_retry_logical: bool,
    retry_after_ms: Option<f64>,
) -> napi::Result<Value> {
    let parsed_policy: RetryPolicy =
        parse_json(policy, "RetryPolicy").map_err(|e| encode_graph_error(&e))?;
    parsed_policy
        .validate()
        .map_err(|e| encode_graph_error(&e))?;

    let mut state = RetryState::new(parsed_policy).map_err(|e| encode_graph_error(&e))?;
    // Advance state to match caller's prior retry counts
    for _ in 0..infra_retries_used {
        let _ = state.on_failure(true, true, None);
    }
    for _ in 0..logical_attempts_completed {
        let _ = state.on_failure(false, true, None);
    }

    let hint = match retry_after_ms {
        Some(v) if v.is_finite() && v >= 0.0 =>
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Some(v.floor() as u64)
        }
        _ => None,
    };

    let decision = state.on_failure(is_transient, should_retry_logical, hint);
    to_json(&decision, "RetryDecision").map_err(|e| encode_graph_error(&e))
}

/// Standalone top-level deterministic `LanePool` state machine exposed to Node.js.
#[napi]
#[derive(Debug)]
pub struct NativeLanePool {
    inner: LanePool,
}

#[napi]
impl NativeLanePool {
    /// Construct a new `NativeLanePool` with validated lane capacities.
    #[napi(constructor)]
    pub fn new(config: Option<NativeLanePoolConfig>) -> napi::Result<Self> {
        let cfg = config.unwrap_or_default();
        let default_concurrency =
            normalize_capacity_f64(cfg.default_concurrency).map_err(|e| encode_graph_error(&e))?;
        let mut lanes = indexmap::IndexMap::new();
        if let Some(raw_lanes) = cfg.lanes {
            let mut entries: Vec<(String, f64)> = raw_lanes.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, cap) in entries {
                let norm = normalize_capacity_f64(Some(cap)).map_err(|e| encode_graph_error(&e))?;
                lanes.insert(name, norm);
            }
        }
        let inner = LanePool::new(LanePoolConfig {
            default_concurrency,
            lanes,
        })
        .map_err(|e| encode_graph_error(&e))?;
        Ok(Self { inner })
    }

    /// Configured lane names.
    #[napi]
    pub fn lane_names(&self) -> Vec<String> {
        self.inner
            .lane_names()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    /// Capacity of `lane` (`null` means unbounded / `Infinity`).
    #[napi]
    pub fn lane_capacity(&self, lane: String) -> napi::Result<Option<u32>> {
        self.inner
            .lane_capacity(&lane)
            .map_err(|e| encode_graph_error(&e))
    }

    /// Remaining available slots in `lane` (`null` means unbounded).
    #[napi]
    pub fn available_slots(&self, lane: String) -> napi::Result<Option<u32>> {
        self.inner
            .available_slots(&lane)
            .map_err(|e| encode_graph_error(&e))
    }

    /// Utilization statistics for `lane`.
    #[napi]
    pub fn lane_stats(&self, lane: String) -> napi::Result<NativeLaneStats> {
        let stats = self
            .inner
            .lane_stats(&lane)
            .map_err(|e| encode_graph_error(&e))?;
        Ok(NativeLaneStats {
            capacity: stats.capacity,
            active_slots: stats.active_slots,
            queued: u32::try_from(stats.queued).unwrap_or(u32::MAX),
        })
    }

    /// Request slots from a lane; returns `{ status: "granted", lease }` or `{ status: "queued", waiterId }`.
    #[napi]
    pub fn request_slot(&mut self, request: Value) -> napi::Result<Value> {
        let req = parse_slot_request(request).map_err(|e| encode_graph_error(&e))?;
        let outcome = self
            .inner
            .request_slot(req)
            .map_err(|e| encode_graph_error(&e))?;
        to_json(&outcome, "SlotRequestOutcome").map_err(|e| encode_graph_error(&e))
    }

    /// Atomically submit a batch of slot requests before draining affected lanes.
    #[napi]
    pub fn submit_batch(&mut self, requests: Value) -> napi::Result<Value> {
        let parsed = parse_slot_request_vec(requests).map_err(|e| encode_graph_error(&e))?;
        let batch = self
            .inner
            .submit_batch(parsed)
            .map_err(|e| encode_graph_error(&e))?;
        to_json(&batch, "BatchSubmitResult").map_err(|e| encode_graph_error(&e))
    }

    /// Release an active lease (idempotent) and return any newly granted leases.
    #[napi]
    pub fn release_slot(&mut self, lease_id: f64) -> napi::Result<Value> {
        let lid = parse_u64_id(lease_id, "leaseId").map_err(|e| encode_graph_error(&e))?;
        let granted = self.inner.release_slot(lid);
        to_json(&granted, "Vec<SlotLease>").map_err(|e| encode_graph_error(&e))
    }

    /// Atomic frontier handoff: enqueue newly ready requests before releasing `lease_id`.
    #[napi]
    pub fn release_and_submit(&mut self, lease_id: f64, requests: Value) -> napi::Result<Value> {
        let lid = parse_u64_id(lease_id, "leaseId").map_err(|e| encode_graph_error(&e))?;
        let parsed = parse_slot_request_vec(requests).map_err(|e| encode_graph_error(&e))?;
        let batch = self
            .inner
            .release_and_submit(lid, parsed)
            .map_err(|e| encode_graph_error(&e))?;
        to_json(&batch, "BatchSubmitResult").map_err(|e| encode_graph_error(&e))
    }

    /// Cancel a queued waiter and return `{ cancelled, granted }`.
    #[napi]
    pub fn cancel_waiter(&mut self, waiter_id: f64) -> napi::Result<Value> {
        let wid = parse_u64_id(waiter_id, "waiterId").map_err(|e| encode_graph_error(&e))?;
        let res = self.inner.cancel_waiter(wid);
        to_json(&res, "CancelWaiterResult").map_err(|e| encode_graph_error(&e))
    }

    /// Update a queued waiter's priority and drain its lane.
    #[napi]
    pub fn update_waiter_priority(
        &mut self,
        waiter_id: f64,
        priority: Value,
    ) -> napi::Result<Value> {
        let wid = parse_u64_id(waiter_id, "waiterId").map_err(|e| encode_graph_error(&e))?;
        let prio: SlotPriority =
            parse_json(priority, "SlotPriority").map_err(|e| encode_graph_error(&e))?;
        let granted = self
            .inner
            .update_waiter_priority(wid, &prio)
            .map_err(|e| encode_graph_error(&e))?;
        to_json(&granted, "Vec<SlotLease>").map_err(|e| encode_graph_error(&e))
    }
}

fn parse_slot_request(value: Value) -> Result<SlotRequest, GraphError> {
    if let Some(slots_val) = value.get("slots") {
        let valid = slots_val.as_u64().is_some_and(|n| u32::try_from(n).is_ok());
        if !valid {
            return Err(GraphError::InvalidSlots(format!(
                "Requested slots must be an integer >= 1 (received {slots_val})"
            )));
        }
    }
    parse_json(value, "SlotRequest")
}

fn parse_slot_request_vec(value: Value) -> Result<Vec<SlotRequest>, GraphError> {
    let arr = value
        .as_array()
        .ok_or_else(|| GraphError::InvalidDefinition("requests must be an array".into()))?;
    arr.iter()
        .cloned()
        .map(parse_slot_request)
        .collect::<Result<Vec<_>, _>>()
}

/// Pure synchronous per-run `RunEngine` state machine exposed to Node.js.
#[napi]
#[derive(Debug)]
pub struct NativeRunEngine {
    inner: RunEngine,
}

#[napi]
impl NativeRunEngine {
    /// Construct a fresh `NativeRunEngine` validating the root graph definition upfront.
    #[napi(constructor)]
    pub fn new(definition: Value, options: Option<Value>) -> napi::Result<Self> {
        let def: GraphDefinition =
            parse_json(definition, "GraphDefinition").map_err(|e| encode_graph_error(&e))?;
        let opts: EngineOptions = match options {
            Some(v) if !v.is_null() => {
                parse_json(v, "EngineOptions").map_err(|e| encode_graph_error(&e))?
            }
            _ => EngineOptions::default(),
        };
        let inner = RunEngine::new(def, opts).map_err(|e| encode_graph_error(&e))?;
        Ok(Self { inner })
    }

    /// Construct a `NativeRunEngine` resuming from a versioned `GraphCheckpoint`
    /// with upfront structural compatibility validation (`GRAPH_CHECKPOINT_MISMATCH`).
    #[napi(factory)]
    pub fn from_checkpoint(
        definition: Value,
        snapshot: Value,
        options: Option<Value>,
    ) -> napi::Result<Self> {
        let def: GraphDefinition =
            parse_json(definition, "GraphDefinition").map_err(|e| encode_graph_error(&e))?;
        let cp: GraphCheckpoint = parse_json(snapshot, "GraphCheckpoint")
            .map_err(|e| encode_graph_error(&GraphError::CheckpointMismatch(e.to_string())))?;
        let opts: EngineOptions = match options {
            Some(v) if !v.is_null() => {
                parse_json(v, "EngineOptions").map_err(|e| encode_graph_error(&e))?
            }
            _ => EngineOptions::default(),
        };
        let inner =
            RunEngine::from_checkpoint(def, opts, cp).map_err(|e| encode_graph_error(&e))?;
        Ok(Self { inner })
    }

    /// Advance the state machine with one `EngineEvent` and return the batch of `EngineAction`s.
    #[napi]
    pub fn step(&mut self, event: Value) -> napi::Result<Value> {
        let ev: EngineEvent =
            parse_json(event, "EngineEvent").map_err(|e| encode_graph_error(&e))?;
        let actions = self.inner.step(ev).map_err(|e| encode_graph_error(&e))?;
        to_json(&actions, "Vec<EngineAction>").map_err(|e| encode_graph_error(&e))
    }

    /// Return the current versioned `GraphCheckpoint` snapshot.
    #[napi]
    pub fn snapshot(&self) -> napi::Result<Value> {
        to_json(&self.inner.snapshot(), "GraphCheckpoint").map_err(|e| encode_graph_error(&e))
    }

    /// Whether the engine has reached its terminal `Finished` state.
    #[napi(getter)]
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    /// Return the status of a specific execution path (or `null` if unknown).
    #[napi]
    pub fn status_at(&self, execution_path: String) -> napi::Result<Option<String>> {
        match self.inner.status_at(&execution_path) {
            Some(status) => {
                let s = serde_json::to_value(status)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned));
                Ok(s)
            }
            None => Ok(None),
        }
    }

    /// Return a map of all registered execution paths to their current `NodeStatus`.
    #[napi]
    pub fn statuses(&self) -> napi::Result<Value> {
        to_json(&self.inner.statuses(), "Statuses").map_err(|e| encode_graph_error(&e))
    }

    /// Resolve a node ID lexically from `scope_path` upward (including previous loop iterations).
    #[napi]
    pub fn resolve_lexical_path(
        &self,
        scope_path: Vec<String>,
        target_id: String,
    ) -> Option<String> {
        self.inner.resolve_lexical_path(&scope_path, &target_id)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::error::{decode_structured_error, format_structured_error, graph_error_payload};

    #[test]
    fn plan_dag_and_segment_conversions_work() {
        assert!(is_valid_graph_segment("valid-1".into()));
        assert!(!is_valid_graph_segment("..".into()));
        assert!(!is_valid_graph_segment("__proto__".into()));

        let plan = plan_dag_impl(NativeDagPlanOptions {
            nodes: vec![
                NativeDagNode {
                    id: "a".into(),
                    depends_on: None,
                    weight: Some(0.1),
                },
                NativeDagNode {
                    id: "b".into(),
                    depends_on: Some(vec!["a".into()]),
                    weight: Some(0.2),
                },
            ],
            label: None,
            completed: None,
        })
        .expect("planDag succeeds");
        assert_eq!(plan["readyOrder"], json!(["a", "b"]));
        assert_eq!(plan["nodes"]["a"]["criticalPathTail"], json!(0.3));

        // Cycle error preserves structured GRAPH_CYCLE code
        let err = plan_dag_impl(NativeDagPlanOptions {
            nodes: vec![
                NativeDagNode {
                    id: "a".into(),
                    depends_on: Some(vec!["b".into()]),
                    weight: None,
                },
                NativeDagNode {
                    id: "b".into(),
                    depends_on: Some(vec!["a".into()]),
                    weight: None,
                },
            ],
            label: None,
            completed: None,
        })
        .unwrap_err();
        let encoded = format_structured_error(&graph_error_payload(&err));
        let decoded = decode_structured_error(&encoded).expect("structured error");
        assert_eq!(decoded.domain, "graph");
        assert_eq!(decoded.code, "GRAPH_CYCLE");
    }

    #[test]
    fn slot_request_and_u64_id_parsers_validate_edge_cases() {
        assert_eq!(parse_u64_id(42.0, "leaseId").unwrap(), 42);
        assert_eq!(
            parse_u64_id(-1.0, "leaseId").unwrap_err().code(),
            "GRAPH_ENGINE_PROTOCOL"
        );
        assert_eq!(
            parse_u64_id(1.5, "leaseId").unwrap_err().code(),
            "GRAPH_ENGINE_PROTOCOL"
        );
        assert_eq!(
            parse_u64_id(f64::NAN, "leaseId").unwrap_err().code(),
            "GRAPH_ENGINE_PROTOCOL"
        );

        assert_eq!(
            parse_slot_request(json!({ "lane": "default", "slots": -2 }))
                .unwrap_err()
                .code(),
            "GRAPH_INVALID_SLOTS"
        );
        assert_eq!(
            parse_slot_request(json!({ "lane": "default", "slots": 1.5 }))
                .unwrap_err()
                .code(),
            "GRAPH_INVALID_SLOTS"
        );
    }
}
