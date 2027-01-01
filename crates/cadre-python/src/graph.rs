//! Synchronous sans-I/O `PyO3` bindings for `cadre-graph` (`plan_dag`, `PyLanePool`,
//! `PyRunEngine`, versioned checkpoints, segment validation, and retry policy evaluation).
//!
//! Zero async FFI callbacks: every operation is pure synchronous event-in /
//! action-batch-out so Python `asyncio` drives coroutines, tasks, timers, and
//! arbitrary Python task outputs natively.

#![allow(clippy::needless_pass_by_value)]

use std::collections::{HashMap, HashSet};

use cadre_graph::{
    DagNode, DagPlanOptions, EngineEvent, EngineOptions, GraphCheckpoint, GraphDefinition,
    GraphError, InvalidateCheckpointOptions, LanePool, LanePoolConfig, RetryPolicy, RetryState,
    RunEngine, SlotPriority, SlotRequest, invalidate_checkpoint, is_valid_segment,
    normalize_capacity_f64, plan_dag as core_plan_dag, validate_checkpoint_compatibility,
};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use serde_json::Value;

use crate::error::encode_graph_error;
use crate::json::{json_to_py, py_to_json};

fn parse_py_json<T: serde::de::DeserializeOwned>(
    obj: &Bound<'_, PyAny>,
    context: &str,
) -> Result<T, GraphError> {
    let val = py_to_json(obj)
        .map_err(|err| GraphError::InvalidDefinition(format!("invalid {context}: {err}")))?;
    serde_json::from_value(val)
        .map_err(|err| GraphError::InvalidDefinition(format!("invalid {context}: {err}")))
}

fn to_py_json<T: serde::Serialize>(
    py: Python<'_>,
    value: &T,
    context: &str,
) -> PyResult<Py<PyAny>> {
    let json = serde_json::to_value(value).map_err(|err| {
        encode_graph_error(&GraphError::EngineProtocol(format!(
            "failed to serialize {context}: {err}"
        )))
    })?;
    Ok(json_to_py(py, &json)?.unbind())
}

fn parse_slot_request_value(value: Value) -> Result<SlotRequest, GraphError> {
    if let Some(slots_val) = value.get("slots") {
        let valid = slots_val.as_u64().is_some_and(|n| u32::try_from(n).is_ok());
        if !valid {
            return Err(GraphError::InvalidSlots(format!(
                "Requested slots must be an integer >= 1 (received {slots_val})"
            )));
        }
    }
    serde_json::from_value(value)
        .map_err(|err| GraphError::InvalidDefinition(format!("invalid SlotRequest: {err}")))
}

fn parse_slot_request_vec_py(obj: &Bound<'_, PyAny>) -> Result<Vec<SlotRequest>, GraphError> {
    let val = py_to_json(obj)
        .map_err(|err| GraphError::InvalidDefinition(format!("invalid SlotRequest list: {err}")))?;
    let arr = val
        .as_array()
        .ok_or_else(|| GraphError::InvalidDefinition("requests must be a list".into()))?;
    arr.iter()
        .cloned()
        .map(parse_slot_request_value)
        .collect::<Result<Vec<_>, _>>()
}

/// Extract `DagPlanOptions` directly from Python dicts so non-finite floats (`nan`/`inf`)
/// reach `cadre_graph::plan_dag` and surface structured `GRAPH_NON_FINITE_VALUE` errors.
fn parse_dag_plan_options(obj: &Bound<'_, PyAny>) -> Result<DagPlanOptions, GraphError> {
    let dict = obj
        .cast::<PyDict>()
        .map_err(|_| GraphError::InvalidDefinition("DagPlanOptions must be a dict".into()))?;

    let nodes_obj = dict
        .get_item("nodes")
        .map_err(|e| GraphError::InvalidDefinition(format!("failed reading nodes: {e}")))?
        .ok_or_else(|| GraphError::InvalidDefinition("DagPlanOptions missing 'nodes'".into()))?;
    let nodes_list = nodes_obj
        .cast::<PyList>()
        .map_err(|_| GraphError::InvalidDefinition("DagPlanOptions.nodes must be a list".into()))?;

    let mut nodes = Vec::with_capacity(nodes_list.len());
    for item in nodes_list.iter() {
        let nd = item
            .cast::<PyDict>()
            .map_err(|_| GraphError::InvalidDefinition("DAG node must be a dict".into()))?;
        let id: String = nd
            .get_item("id")
            .map_err(|e| GraphError::InvalidDefinition(format!("invalid node id: {e}")))?
            .ok_or_else(|| GraphError::InvalidDefinition("DAG node missing 'id'".into()))?
            .extract()
            .map_err(|e| GraphError::InvalidDefinition(format!("invalid node id: {e}")))?;

        let depends_raw = nd
            .get_item("dependsOn")
            .ok()
            .flatten()
            .or_else(|| nd.get_item("depends_on").ok().flatten());
        let depends_on: Vec<String> = match depends_raw {
            Some(v) if !v.is_none() => v.extract().map_err(|e| {
                GraphError::InvalidDefinition(format!("invalid dependsOn on '{id}': {e}"))
            })?,
            _ => Vec::new(),
        };

        let weight: f64 = match nd.get_item("weight").ok().flatten() {
            Some(v) if !v.is_none() => v.extract().map_err(|e| {
                GraphError::InvalidDefinition(format!("invalid weight on '{id}': {e}"))
            })?,
            _ => 1.0,
        };

        nodes.push(DagNode {
            id,
            depends_on,
            weight,
        });
    }

    let label: Option<String> = match dict.get_item("label").ok().flatten() {
        Some(v) if !v.is_none() => Some(
            v.extract()
                .map_err(|e| GraphError::InvalidDefinition(format!("invalid label: {e}")))?,
        ),
        _ => None,
    };

    let completed: Vec<String> = match dict.get_item("completed").ok().flatten() {
        Some(v) if !v.is_none() => v
            .extract()
            .map_err(|e| GraphError::InvalidDefinition(format!("invalid completed: {e}")))?,
        _ => Vec::new(),
    };

    Ok(DagPlanOptions {
        nodes,
        label,
        completed,
    })
}

/// Compute exact-decimal critical-path metrics, topological order, and priority-ready order
/// for a weighted DAG.
#[pyfunction]
pub fn plan_dag(py: Python<'_>, options: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let opts = parse_dag_plan_options(options).map_err(|e| encode_graph_error(&e))?;
    let plan = core_plan_dag(&opts).map_err(|e| encode_graph_error(&e))?;
    to_py_json(py, &plan, "DagPlan")
}

/// Validate a graph path segment (`graph.id`, node ID, or control-flow segment).
#[pyfunction]
pub fn is_valid_graph_segment(segment: &str) -> bool {
    is_valid_segment(segment)
}

/// Validate structural compatibility between a `GraphDefinition` and a v1 `GraphCheckpoint`.
#[pyfunction]
pub fn validate_graph_checkpoint(
    definition: &Bound<'_, PyAny>,
    snapshot: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let def: GraphDefinition =
        parse_py_json(definition, "GraphDefinition").map_err(|e| encode_graph_error(&e))?;
    let cp: GraphCheckpoint = parse_py_json(snapshot, "GraphCheckpoint")
        .map_err(|e| encode_graph_error(&GraphError::CheckpointMismatch(e.to_string())))?;
    validate_checkpoint_compatibility(&def, &cp).map_err(|e| encode_graph_error(&e))
}

/// Prune checkpoint state whose execution path contains any segment in `segments_to_invalidate`
/// (plus optional metadata keys).
#[pyfunction]
#[pyo3(signature = (snapshot, segments_to_invalidate, metadata_keys_to_invalidate=None, force_reset_status=None, updated_at=None))]
pub fn invalidate_graph_checkpoint(
    py: Python<'_>,
    snapshot: &Bound<'_, PyAny>,
    segments_to_invalidate: Vec<String>,
    metadata_keys_to_invalidate: Option<Vec<String>>,
    force_reset_status: Option<bool>,
    updated_at: Option<String>,
) -> PyResult<Py<PyAny>> {
    let cp: GraphCheckpoint = parse_py_json(snapshot, "GraphCheckpoint")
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
    to_py_json(py, &pruned, "GraphCheckpoint")
}

/// Evaluate one step of `RetryPolicy` / `RetryState` synchronously.
#[pyfunction]
#[pyo3(signature = (policy, logical_attempts_completed, infra_retries_used, is_transient, should_retry_logical, retry_after_ms=None))]
pub fn evaluate_retry_decision(
    py: Python<'_>,
    policy: &Bound<'_, PyAny>,
    logical_attempts_completed: u32,
    infra_retries_used: u32,
    is_transient: bool,
    should_retry_logical: bool,
    retry_after_ms: Option<f64>,
) -> PyResult<Py<PyAny>> {
    let parsed_policy: RetryPolicy =
        parse_py_json(policy, "RetryPolicy").map_err(|e| encode_graph_error(&e))?;
    let mut state = RetryState::from_counts(
        parsed_policy,
        logical_attempts_completed,
        infra_retries_used,
    )
    .map_err(|e| encode_graph_error(&e))?;

    let hint = match retry_after_ms {
        Some(v) if v.is_finite() && v >= 0.0 =>
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Some(v.floor() as u64)
        }
        _ => None,
    };

    let decision = state.on_failure(is_transient, should_retry_logical, hint);
    to_py_json(py, &decision, "RetryDecision")
}

/// Standalone top-level deterministic `LanePool` state machine exposed to Python.
#[pyclass(name = "PyLanePool")]
#[derive(Debug)]
pub struct PyLanePool {
    inner: LanePool,
}

#[pymethods]
impl PyLanePool {
    /// Construct a new `PyLanePool` with validated lane capacities.
    #[new]
    #[pyo3(signature = (default_concurrency=None, lanes=None))]
    pub fn new(
        default_concurrency: Option<f64>,
        lanes: Option<HashMap<String, f64>>,
    ) -> PyResult<Self> {
        let norm_default =
            normalize_capacity_f64(default_concurrency).map_err(|e| encode_graph_error(&e))?;
        let mut lane_map = indexmap::IndexMap::new();
        if let Some(raw_lanes) = lanes {
            let mut entries: Vec<(String, f64)> = raw_lanes.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, cap) in entries {
                let norm = normalize_capacity_f64(Some(cap)).map_err(|e| encode_graph_error(&e))?;
                lane_map.insert(name, norm);
            }
        }
        let inner = LanePool::new(LanePoolConfig {
            default_concurrency: norm_default,
            lanes: lane_map,
        })
        .map_err(|e| encode_graph_error(&e))?;
        Ok(Self { inner })
    }

    /// Configured lane names.
    pub fn lane_names(&self) -> Vec<String> {
        self.inner
            .lane_names()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    /// Capacity of `lane` (`None` means unbounded / `float('inf')`).
    pub fn lane_capacity(&self, lane: &str) -> PyResult<Option<u32>> {
        self.inner
            .lane_capacity(lane)
            .map_err(|e| encode_graph_error(&e))
    }

    /// Remaining available slots in `lane` (`None` means unbounded).
    pub fn available_slots(&self, lane: &str) -> PyResult<Option<u32>> {
        self.inner
            .available_slots(lane)
            .map_err(|e| encode_graph_error(&e))
    }

    /// Utilization statistics for `lane` (`{"capacity", "activeSlots", "queued"}`).
    pub fn lane_stats(&self, py: Python<'_>, lane: &str) -> PyResult<Py<PyDict>> {
        let stats = self
            .inner
            .lane_stats(lane)
            .map_err(|e| encode_graph_error(&e))?;
        let dict = PyDict::new(py);
        dict.set_item("capacity", stats.capacity)?;
        dict.set_item("activeSlots", stats.active_slots)?;
        dict.set_item("queued", stats.queued)?;
        Ok(dict.unbind())
    }

    /// Request slots from a lane; returns `{"status": "granted", "lease": ...}` or `{"status": "queued", "waiterId": ...}`.
    pub fn request_slot(
        &mut self,
        py: Python<'_>,
        request: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let val = py_to_json(request).map_err(|e| {
            encode_graph_error(&GraphError::InvalidDefinition(format!(
                "invalid SlotRequest: {e}"
            )))
        })?;
        let req = parse_slot_request_value(val).map_err(|e| encode_graph_error(&e))?;
        let outcome = self
            .inner
            .request_slot(req)
            .map_err(|e| encode_graph_error(&e))?;
        to_py_json(py, &outcome, "SlotRequestOutcome")
    }

    /// Atomically submit a batch of slot requests before draining affected lanes.
    pub fn submit_batch(
        &mut self,
        py: Python<'_>,
        requests: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let parsed = parse_slot_request_vec_py(requests).map_err(|e| encode_graph_error(&e))?;
        let batch = self
            .inner
            .submit_batch(parsed)
            .map_err(|e| encode_graph_error(&e))?;
        to_py_json(py, &batch, "BatchSubmitResult")
    }

    /// Release an active lease (idempotent) and return any newly granted leases.
    pub fn release_slot(&mut self, py: Python<'_>, lease_id: u64) -> PyResult<Py<PyAny>> {
        let granted = self.inner.release_slot(lease_id);
        to_py_json(py, &granted, "Vec<SlotLease>")
    }

    /// Atomic frontier handoff: enqueue newly ready requests before releasing `lease_id`.
    pub fn release_and_submit(
        &mut self,
        py: Python<'_>,
        lease_id: u64,
        requests: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let parsed = parse_slot_request_vec_py(requests).map_err(|e| encode_graph_error(&e))?;
        let batch = self
            .inner
            .release_and_submit(lease_id, parsed)
            .map_err(|e| encode_graph_error(&e))?;
        to_py_json(py, &batch, "BatchSubmitResult")
    }

    /// Cancel a queued waiter and return `{"cancelled": bool, "granted": [...]}`.
    pub fn cancel_waiter(&mut self, py: Python<'_>, waiter_id: u64) -> PyResult<Py<PyAny>> {
        let res = self.inner.cancel_waiter(waiter_id);
        to_py_json(py, &res, "CancelWaiterResult")
    }

    /// Update a queued waiter's priority and drain its lane.
    pub fn update_waiter_priority(
        &mut self,
        py: Python<'_>,
        waiter_id: u64,
        priority: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let prio: SlotPriority =
            parse_py_json(priority, "SlotPriority").map_err(|e| encode_graph_error(&e))?;
        let granted = self
            .inner
            .update_waiter_priority(waiter_id, &prio)
            .map_err(|e| encode_graph_error(&e))?;
        to_py_json(py, &granted, "Vec<SlotLease>")
    }
}

/// Pure synchronous per-run `RunEngine` state machine exposed to Python.
#[pyclass(name = "PyRunEngine")]
#[derive(Debug)]
pub struct PyRunEngine {
    inner: RunEngine,
}

#[pymethods]
impl PyRunEngine {
    /// Construct a fresh `PyRunEngine` validating the root graph definition upfront.
    #[new]
    #[pyo3(signature = (definition, options=None))]
    pub fn new(
        definition: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let def: GraphDefinition =
            parse_py_json(definition, "GraphDefinition").map_err(|e| encode_graph_error(&e))?;
        let opts: EngineOptions = match options {
            Some(v) if !v.is_none() => {
                parse_py_json(v, "EngineOptions").map_err(|e| encode_graph_error(&e))?
            }
            _ => EngineOptions::default(),
        };
        let inner = RunEngine::new(def, opts).map_err(|e| encode_graph_error(&e))?;
        Ok(Self { inner })
    }

    /// Construct a `PyRunEngine` resuming from a versioned `GraphCheckpoint`
    /// with upfront structural compatibility validation (`GRAPH_CHECKPOINT_MISMATCH`).
    #[staticmethod]
    #[pyo3(signature = (definition, snapshot, options=None))]
    pub fn from_checkpoint(
        definition: &Bound<'_, PyAny>,
        snapshot: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let def: GraphDefinition =
            parse_py_json(definition, "GraphDefinition").map_err(|e| encode_graph_error(&e))?;
        let cp: GraphCheckpoint = parse_py_json(snapshot, "GraphCheckpoint")
            .map_err(|e| encode_graph_error(&GraphError::CheckpointMismatch(e.to_string())))?;
        let opts: EngineOptions = match options {
            Some(v) if !v.is_none() => {
                parse_py_json(v, "EngineOptions").map_err(|e| encode_graph_error(&e))?
            }
            _ => EngineOptions::default(),
        };
        let inner =
            RunEngine::from_checkpoint(def, opts, cp).map_err(|e| encode_graph_error(&e))?;
        Ok(Self { inner })
    }

    /// Advance the state machine with one `EngineEvent` and return the batch of `EngineAction`s.
    pub fn step(&mut self, py: Python<'_>, event: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        let ev: EngineEvent =
            parse_py_json(event, "EngineEvent").map_err(|e| encode_graph_error(&e))?;
        let actions = self.inner.step(ev).map_err(|e| encode_graph_error(&e))?;
        to_py_json(py, &actions, "Vec<EngineAction>")
    }

    /// Return the current versioned `GraphCheckpoint` snapshot.
    pub fn snapshot(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_py_json(py, &self.inner.snapshot(), "GraphCheckpoint")
    }

    /// Whether the engine has reached its terminal `Finished` state.
    #[getter]
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    /// Return the status of a specific execution path (or `None` if unknown).
    pub fn status_at(&self, execution_path: &str) -> Option<String> {
        self.inner.status_at(execution_path).and_then(|status| {
            serde_json::to_value(status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
        })
    }

    /// Return a dict of all registered execution paths to their current `NodeStatus`.
    pub fn statuses(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_py_json(py, &self.inner.statuses(), "Statuses")
    }

    /// Resolve a node ID lexically from `scope_path` upward (including previous loop iterations).
    pub fn resolve_lexical_path(&self, scope_path: Vec<String>, target_id: &str) -> Option<String> {
        self.inner.resolve_lexical_path(&scope_path, target_id)
    }
}

/// Register graph classes and functions on the `_native` module.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyLanePool>()?;
    m.add_class::<PyRunEngine>()?;
    m.add_function(wrap_pyfunction!(plan_dag, m)?)?;
    m.add_function(wrap_pyfunction!(is_valid_graph_segment, m)?)?;
    m.add_function(wrap_pyfunction!(validate_graph_checkpoint, m)?)?;
    m.add_function(wrap_pyfunction!(invalidate_graph_checkpoint, m)?)?;
    m.add_function(wrap_pyfunction!(evaluate_retry_decision, m)?)?;
    Ok(())
}
