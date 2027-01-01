//! Sans-I/O per-run graph execution state machine (`RunEngine`).
//!
//! `RunEngine` contains zero async runtime, zero timers, zero wall-clock I/O,
//! and stores no user closures or arbitrary host objects. The host feeds
//! [`EngineEvent`] inputs into [`RunEngine::step`] and executes the resulting
//! [`EngineAction`] commands (driving a shared [`crate::lane_pool::LanePool`],
//! task runners, timers, and checkpoint persistence).

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::checkpoint::{
    CHECKPOINT_SCHEMA_VERSION, CheckpointDecision, GraphCheckpoint, assert_valid_segment,
    is_valid_segment, validate_checkpoint_compatibility, validate_finite_json,
};
use crate::dag::{DagNode, DagNodeMetrics, DagPlanOptions, ExactDecimal, analyze_weighted_dag};
use crate::error::{FailureDetail, GraphError, GraphResult};
use crate::lane_pool::{DEFAULT_LANE, ExactDecimalWire, LeaseId, SlotPriority};
use crate::retry::{RetryDecision, RetryState};
use crate::types::{
    FailurePolicy, GraphDefinition, GraphRunStatus, LoopBodyDef, LoopNodeDef, LoopSummary,
    LoopTermination, NodeDef, NodeKind, NodeStatus, RunCondition, TaskNodeDef,
};

/// Configuration passed to [`RunEngine::new`] and [`RunEngine::from_checkpoint`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineOptions {
    /// Root scope sibling failure policy (default: `fail-fast`).
    #[serde(default)]
    pub on_failure: FailurePolicy,
    /// Optional map of configured lane capacities (`None` capacity = unbounded) for
    /// upfront lane and slot-bound validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_capacities: Option<IndexMap<String, Option<u32>>>,
    /// Deterministic ISO-8601 timestamp supplied by the host for checkpoint `startedAt`.
    #[serde(default)]
    pub started_at: String,
}

/// Which loop condition is being evaluated by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LoopConditionKind {
    /// Pre-iteration `while(ctx, iteration)` check (0-based `iteration`).
    While,
    /// Post-iteration `until(ctx, iteration)` check (1-based completed `iteration`).
    Until,
}

/// Reason a node was skipped or cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkipReason {
    /// Node output was restored from a persisted checkpoint.
    Checkpoint,
    /// Node `run_when` condition or custom predicate evaluated to false.
    RunCondition,
    /// Node was cancelled by external abort or scope fail-fast.
    Cancelled,
    /// Graph exceeded its top-level timeout.
    TimedOut,
}

/// Structured lifecycle events emitted via [`EngineAction::EmitEvent`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum GraphEvent {
    /// Node execution began.
    NodeStart {
        /// Graph ID.
        #[serde(rename = "graphId")]
        graph_id: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Node primitive kind.
        #[serde(rename = "nodeKind")]
        node_kind: NodeKind,
        /// Full execution path.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// 1-based attempt number.
        attempt: u32,
    },
    /// Node completed successfully.
    NodeComplete {
        /// Graph ID.
        #[serde(rename = "graphId")]
        graph_id: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Node primitive kind.
        #[serde(rename = "nodeKind")]
        node_kind: NodeKind,
        /// Full execution path.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Final 1-based attempt number.
        attempt: u32,
    },
    /// Node failed terminally.
    NodeFailed {
        /// Graph ID.
        #[serde(rename = "graphId")]
        graph_id: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Node primitive kind.
        #[serde(rename = "nodeKind")]
        node_kind: NodeKind,
        /// Full execution path.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Final 1-based attempt number.
        attempt: u32,
        /// Structured error detail.
        error: FailureDetail,
    },
    /// Node was skipped without executing.
    NodeSkipped {
        /// Graph ID.
        #[serde(rename = "graphId")]
        graph_id: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Node primitive kind.
        #[serde(rename = "nodeKind")]
        node_kind: NodeKind,
        /// Full execution path.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Skip reason.
        reason: SkipReason,
    },
    /// Running or queued node was cancelled.
    NodeCancelled {
        /// Graph ID.
        #[serde(rename = "graphId")]
        graph_id: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Node primitive kind.
        #[serde(rename = "nodeKind")]
        node_kind: NodeKind,
        /// Full execution path.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Attempt number when cancelled (0 if never started).
        attempt: u32,
        /// Cancellation reason (`Cancelled` or `TimedOut`).
        reason: SkipReason,
    },
}

/// Input events fed by the host driver into [`RunEngine::step`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum EngineEvent {
    /// Start executing the graph (must be sent once).
    Start {
        /// Optional ISO-8601 timestamp for checkpoint updates.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Host granted a lane slot for a prior `RequestSlot` action.
    SlotGranted {
        /// Engine-assigned request ID from `EngineAction::RequestSlot`.
        #[serde(rename = "requestId")]
        request_id: u64,
        /// Pool-assigned lease ID to be returned in `ReleaseSlot`.
        #[serde(rename = "leaseId")]
        lease_id: LeaseId,
    },
    /// Leaf task finished executing successfully.
    TaskCompleted {
        /// Full execution path of the task.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Optional JSON output to persist into checkpoint `outputs`.
        /// Hosts storing non-JSON native values may pass `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<Value>,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Leaf task (or control evaluation callback) failed.
    TaskFailed {
        /// Full execution path of the node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Error message.
        message: String,
        /// Optional machine-readable error code (defaults to `"GRAPH_NODE_FAILED"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        /// Whether the host classified this error as transient/infra.
        #[serde(default, rename = "isTransient")]
        is_transient: bool,
        /// Whether logical retry is permitted by host `shouldRetry` (defaults to `true`).
        #[serde(default = "default_true", rename = "shouldRetry")]
        should_retry: bool,
        /// Optional server-hinted retry delay in milliseconds.
        #[serde(
            default,
            rename = "retryAfterMs",
            skip_serializing_if = "Option::is_none"
        )]
        retry_after_ms: Option<u64>,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Host completed evaluating a custom `run_when` predicate.
    RunWhenEvaluated {
        /// Full execution path of the node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Whether the node should execute.
        #[serde(rename = "shouldRun")]
        should_run: bool,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Host completed evaluating `branch.select(ctx)`.
    BranchSelected {
        /// Full execution path of the branch node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Selected case key, or `None` to skip the branch cleanly.
        #[serde(default, rename = "selectedCase")]
        selected_case: Option<String>,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Host completed evaluating `expand.discover(ctx)` returning a JSON manifest.
    ExpandDiscovered {
        /// Full execution path of the expand node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Finite JSON manifest persisted into checkpoint `manifests`.
        manifest: Value,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Host completed evaluating `expand.build(manifest, ctx)` returning child node definitions.
    ExpandBuilt {
        /// Full execution path of the expand node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Child nodes to splice under the expand node.
        nodes: Vec<NodeDef>,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Host completed evaluating `loop.while` or `loop.until`.
    LoopConditionEvaluated {
        /// Full execution path of the loop node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Boolean condition outcome.
        result: bool,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Host completed evaluating a dynamic `loop.body(iteration, ctx)` factory.
    LoopBodyBuilt {
        /// Full execution path of the loop node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Child nodes for the current iteration.
        nodes: Vec<NodeDef>,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Host completed evaluating `node.catch(ctx, error)`.
    CatchCompleted {
        /// Full execution path of the caught node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Recovery subgraph nodes spliced under `<path>/catch/...` (if empty, completes immediately).
        #[serde(default)]
        nodes: Vec<NodeDef>,
        /// Optional JSON output when `nodes` is empty.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<Value>,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Host failed while evaluating `node.catch(ctx, error)`.
    CatchFailed {
        /// Full execution path of the caught node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Error message.
        message: String,
        /// Optional machine-readable error code.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// A previously scheduled retry timer expired.
    RetryTimerFired {
        /// Timer ID from `EngineAction::ScheduleTimer`.
        #[serde(rename = "timerId")]
        timer_id: u64,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// External cancellation or graph-level timeout triggered.
    Cancel {
        /// Human-readable cancellation reason.
        #[serde(default)]
        reason: String,
        /// `true` when triggered by graph-level timeout (`TimedOut`), `false` for cancellation (`Cancelled`).
        #[serde(default, rename = "timedOut")]
        timed_out: bool,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Consumer mutated checkpoint metadata via `ctx.setMetadata(key, value)`.
    CheckpointMetadataUpdated {
        /// Metadata key.
        key: String,
        /// JSON value (`None` removes the key).
        #[serde(default)]
        value: Option<Value>,
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
    /// Consumer requested immediate checkpoint persistence via `ctx.flushCheckpoint()`.
    FlushCheckpoint {
        /// Optional ISO-8601 timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<String>,
    },
}

const fn default_true() -> bool {
    true
}

/// Output commands emitted by [`RunEngine::step`] for the host driver to execute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum EngineAction {
    /// Request `slots` on `lane` from the shared [`crate::lane_pool::LanePool`].
    RequestSlot {
        /// Engine-assigned request ID echoed back in `EngineEvent::SlotGranted`.
        #[serde(rename = "requestId")]
        request_id: u64,
        /// Full execution path of the task.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Target lane name.
        lane: String,
        /// Number of slots required (`>= 1`).
        slots: u32,
        /// Exact critical-path scheduling priority.
        priority: SlotPriority,
    },
    /// Update a previously queued waiter's priority after dynamic control splicing.
    UpdateSlotPriority {
        /// Engine-assigned request ID of the queued slot request.
        #[serde(rename = "requestId")]
        request_id: u64,
        /// Full execution path of the task.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Updated exact critical-path scheduling priority.
        priority: SlotPriority,
    },
    /// Release an active slot lease back to the shared [`crate::lane_pool::LanePool`].
    ReleaseSlot {
        /// Pool-assigned lease ID.
        #[serde(rename = "leaseId")]
        lease_id: LeaseId,
        /// Full execution path of the task releasing the lease.
        #[serde(rename = "executionPath")]
        execution_path: String,
    },
    /// Execute a leaf task body on the host.
    RunTask {
        /// Full execution path of the task.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Lexical scope path segments.
        #[serde(rename = "scopePath")]
        scope_path: Vec<String>,
        /// 1-based logical attempt number.
        attempt: u32,
        /// Optional per-attempt timeout in milliseconds.
        #[serde(default, rename = "timeoutMs", skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Ask host to evaluate a custom `run_when` predicate.
    EvalRunWhen {
        /// Full execution path of the node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Lexical scope path segments.
        #[serde(rename = "scopePath")]
        scope_path: Vec<String>,
    },
    /// Ask host to evaluate `branch.select(ctx)`.
    EvalBranch {
        /// Full execution path of the branch node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Lexical scope path segments.
        #[serde(rename = "scopePath")]
        scope_path: Vec<String>,
    },
    /// Ask host to evaluate `loop.while` or `loop.until`.
    EvalLoopCondition {
        /// Full execution path of the loop node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Which condition to evaluate (`while` or `until`).
        kind: LoopConditionKind,
        /// 0-based iteration index (for `while`) or 1-based completed count (for `until`).
        iteration: u32,
        /// Lexical scope path segments to expose in `TaskContext`.
        #[serde(rename = "scopePath")]
        scope_path: Vec<String>,
    },
    /// Ask host to build a dynamic loop body for `iteration` (0-based).
    EvalLoopBody {
        /// Full execution path of the loop node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// 0-based iteration index.
        iteration: u32,
        /// Lexical scope path segments to expose in `TaskContext`.
        #[serde(rename = "scopePath")]
        scope_path: Vec<String>,
    },
    /// Ask host to evaluate `expand.discover(ctx)`.
    EvalExpandDiscover {
        /// Full execution path of the expand node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Lexical scope path segments.
        #[serde(rename = "scopePath")]
        scope_path: Vec<String>,
    },
    /// Ask host to evaluate `expand.build(manifest, ctx)`.
    EvalExpandBuild {
        /// Full execution path of the expand node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Lexical scope path segments.
        #[serde(rename = "scopePath")]
        scope_path: Vec<String>,
        /// Persisted JSON manifest if `has_discover` was true.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manifest: Option<Value>,
    },
    /// Ask host to evaluate `node.catch(ctx, error)`.
    EvalCatch {
        /// Full execution path of the caught node.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Local node ID.
        #[serde(rename = "nodeId")]
        node_id: String,
        /// Lexical scope path segments.
        #[serde(rename = "scopePath")]
        scope_path: Vec<String>,
        /// Structured error detail passed to the catch handler.
        error: FailureDetail,
    },
    /// Schedule a retry backoff timer; host sends `RetryTimerFired { timerId }` when elapsed.
    ScheduleTimer {
        /// Engine-assigned timer ID.
        #[serde(rename = "timerId")]
        timer_id: u64,
        /// Full execution path of the retrying task.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Delay in milliseconds.
        #[serde(rename = "delayMs")]
        delay_ms: u64,
        /// 1-based retry counter for the consumed budget.
        attempt: u32,
        /// `true` if transient/infra retry budget was used.
        infra: bool,
    },
    /// Cancel a queued slot waiter, pending timer, or in-flight task/control evaluation.
    CancelNode {
        /// Full execution path of the node being cancelled.
        #[serde(rename = "executionPath")]
        execution_path: String,
        /// Queued slot request ID to cancel in `LanePool`, if any.
        #[serde(default, rename = "requestId", skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        /// Active lease ID held by a running task, if any (host still finishes/aborts and reports completion/failure).
        #[serde(default, rename = "leaseId", skip_serializing_if = "Option::is_none")]
        lease_id: Option<LeaseId>,
        /// Scheduled retry timer ID to cancel, if any.
        #[serde(default, rename = "timerId", skip_serializing_if = "Option::is_none")]
        timer_id: Option<u64>,
        /// Cancellation reason.
        reason: String,
    },
    /// Persist the updated checkpoint snapshot.
    SaveCheckpoint {
        /// Versioned checkpoint snapshot.
        snapshot: Box<GraphCheckpoint>,
    },
    /// Emit a structured [`GraphEvent`] to observers.
    EmitEvent {
        /// Lifecycle event payload.
        event: GraphEvent,
    },
    /// Terminal action signalling the graph run has completely settled and drained.
    Finished {
        /// Final run status.
        status: GraphRunStatus,
        /// Final status of every registered execution path.
        statuses: IndexMap<String, NodeStatus>,
        /// First root-level error if the run failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<FailureDetail>,
    },
}

#[derive(Debug, Clone)]
struct ScopeState {
    parent: Option<usize>,
    on_failure: FailurePolicy,
    isolate_from_parent_fail_fast: bool,
    fail_fast_triggered: bool,
}

#[derive(Debug, Clone)]
enum NodePhase {
    Pending,
    AwaitingRunWhen {
        cancelling: bool,
    },
    AwaitingSlot {
        request_id: u64,
    },
    RunningTask {
        lease_id: LeaseId,
        attempt: u32,
        cancelling: bool,
    },
    AwaitingRetryTimer {
        timer_id: u64,
    },
    AwaitingBranchSelect {
        cancelling: bool,
    },
    AwaitingExpandDiscover {
        cancelling: bool,
    },
    AwaitingExpandBuild {
        cancelling: bool,
    },
    AwaitingLoopCondition {
        kind: LoopConditionKind,
        checking_final_while: bool,
        cancelling: bool,
    },
    AwaitingLoopBody {
        cancelling: bool,
    },
    AwaitingChildren {
        children: Vec<String>,
    },
    AwaitingCatch {
        cancelling: bool,
    },
    Settled,
}

impl NodePhase {
    const fn is_in_flight_host_call(&self) -> bool {
        matches!(
            self,
            Self::RunningTask { .. }
                | Self::AwaitingRunWhen { .. }
                | Self::AwaitingBranchSelect { .. }
                | Self::AwaitingExpandDiscover { .. }
                | Self::AwaitingExpandBuild { .. }
                | Self::AwaitingLoopCondition { .. }
                | Self::AwaitingLoopBody { .. }
                | Self::AwaitingCatch { .. }
        )
    }
}

#[derive(Debug, Clone)]
struct LoopRuntimeState {
    completed_iterations: u32,
    iteration_outputs: Vec<Value>,
    needs_until_check: bool,
}

#[derive(Debug, Clone)]
struct LiveNode {
    path_segments: Vec<String>,
    scope_path: Vec<String>,
    scope_id: usize,
    def: NodeDef,
    dependencies: Vec<String>,
    parent_barrier: Option<String>,
    in_cleanup_handler: bool,
    declaration_order: u64,
    status: NodeStatus,
    phase: NodePhase,
    upstream_failed: bool,
    in_catch: bool,
    retry_state: Option<RetryState>,
    error: Option<FailureDetail>,
    branch_case: Option<String>,
    loop_state: Option<LoopRuntimeState>,
    metrics: Option<DagNodeMetrics>,
    exact_tail: Option<ExactDecimal>,
    exact_weight: Option<ExactDecimal>,
}

/// Pure sans-I/O per-run weighted DAG execution state machine.
#[derive(Debug, Clone)]
pub struct RunEngine {
    graph_id: String,
    on_failure: FailurePolicy,
    lane_capacities: Option<IndexMap<String, Option<u32>>>,
    scopes: Vec<ScopeState>,
    nodes: IndexMap<String, LiveNode>,
    request_to_path: HashMap<u64, String>,
    timer_to_path: HashMap<u64, String>,
    checkpoint: GraphCheckpoint,
    next_declaration_order: u64,
    next_request_id: u64,
    next_timer_id: u64,
    started: bool,
    finished: bool,
    external_cancel: Option<GraphRunStatus>,
    cancel_reason: Option<String>,
    first_error: Option<FailureDetail>,
    had_error: bool,
}

impl RunEngine {
    /// Construct a fresh [`RunEngine`] and validate the root graph definition upfront.
    #[tracing::instrument(skip_all, fields(graph_id = %def.id, node_count = def.nodes.len()))]
    pub fn new(def: GraphDefinition, options: EngineOptions) -> GraphResult<Self> {
        let checkpoint = GraphCheckpoint::new(&def.id, &options.started_at, &options.started_at);
        Self::build(def, options, checkpoint, false)
    }

    /// Construct a [`RunEngine`] resuming from a persisted [`GraphCheckpoint`].
    /// Validates structural compatibility upfront, returning `GRAPH_CHECKPOINT_MISMATCH`
    /// on any mismatch before execution begins.
    #[tracing::instrument(skip_all, fields(graph_id = %def.id, checkpoint_graph_id = %checkpoint.graph_id))]
    pub fn from_checkpoint(
        def: GraphDefinition,
        options: EngineOptions,
        checkpoint: GraphCheckpoint,
    ) -> GraphResult<Self> {
        validate_checkpoint_compatibility(&def, &checkpoint)?;
        Self::build(def, options, checkpoint, true)
    }

    fn build(
        def: GraphDefinition,
        options: EngineOptions,
        mut checkpoint: GraphCheckpoint,
        resumed: bool,
    ) -> GraphResult<Self> {
        assert_valid_segment(&def.id, "graph.id")?;
        if resumed {
            checkpoint.status = GraphRunStatus::Running;
            checkpoint.error = None;
        }
        let root_scope = ScopeState {
            parent: None,
            on_failure: options.on_failure,
            isolate_from_parent_fail_fast: false,
            fail_fast_triggered: false,
        };
        let mut engine = Self {
            graph_id: def.id.clone(),
            on_failure: options.on_failure,
            lane_capacities: options.lane_capacities,
            scopes: vec![root_scope],
            nodes: IndexMap::new(),
            request_to_path: HashMap::new(),
            timer_to_path: HashMap::new(),
            checkpoint,
            next_declaration_order: 0,
            next_request_id: 1,
            next_timer_id: 1,
            started: false,
            finished: false,
            external_cancel: None,
            cancel_reason: None,
            first_error: None,
            had_error: false,
        };

        engine.register_scope(&def.nodes, &[def.id], None, 0)?;
        Ok(engine)
    }

    /// Graph identifier.
    pub fn graph_id(&self) -> &str {
        &self.graph_id
    }

    /// Configured root failure policy.
    pub const fn on_failure(&self) -> FailurePolicy {
        self.on_failure
    }

    /// Whether the engine has reached its terminal [`EngineAction::Finished`] state.
    pub const fn is_finished(&self) -> bool {
        self.finished
    }

    /// Current checkpoint snapshot (cloned).
    pub fn snapshot(&self) -> GraphCheckpoint {
        self.checkpoint.clone()
    }

    /// First root-level error encountered, if any.
    pub fn first_error(&self) -> Option<&FailureDetail> {
        self.first_error.as_ref()
    }

    /// Current status of a specific execution path (falling back to checkpoint state).
    pub fn status_at(&self, execution_path: &str) -> Option<NodeStatus> {
        if let Some(node) = self.nodes.get(execution_path) {
            return Some(node.status);
        }
        if let Some(status) = self.checkpoint.node_states.get(execution_path) {
            return Some(*status);
        }
        self.checkpoint
            .outputs
            .contains_key(execution_path)
            .then_some(NodeStatus::Completed)
    }

    /// Error detail recorded for a specific execution path, if any.
    pub fn error_at(&self, execution_path: &str) -> Option<&FailureDetail> {
        self.nodes
            .get(execution_path)
            .and_then(|n| n.error.as_ref())
    }

    /// Resolve a node ID lexically from `scope_path` upward (including previous
    /// completed loop iterations `iter-N -> iter-(N-1)`).
    pub fn resolve_lexical_path(&self, scope_path: &[String], target_id: &str) -> Option<String> {
        for len in (1..=scope_path.len()).rev() {
            let prefix = &scope_path[..len];
            let direct = format!("{}/{target_id}", prefix.join("/"));
            if self.path_exists(&direct) {
                return Some(direct);
            }
            if let Some(last) = prefix.last()
                && let Some(iter_str) = last.strip_prefix("iter-")
                && let Ok(iter_num) = iter_str.parse::<u32>()
            {
                let parent_prefix = prefix[..prefix.len() - 1].join("/");
                for prev in (1..iter_num).rev() {
                    let candidate = format!("{parent_prefix}/iter-{prev}/{target_id}");
                    if self.path_exists(&candidate) {
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }

    /// Current status of every registered execution path.
    pub fn statuses(&self) -> IndexMap<String, NodeStatus> {
        self.nodes
            .iter()
            .map(|(path, node)| (path.clone(), node.status))
            .collect()
    }

    /// Advance the state machine with a single [`EngineEvent`], returning the
    /// ordered batch of [`EngineAction`]s for the host to execute.
    #[tracing::instrument(skip_all, fields(graph_id = %self.graph_id))]
    #[allow(clippy::too_many_lines)]
    pub fn step(&mut self, event: EngineEvent) -> GraphResult<Vec<EngineAction>> {
        if self.finished {
            return match event {
                EngineEvent::Cancel { .. } | EngineEvent::RetryTimerFired { .. } => Ok(Vec::new()),
                EngineEvent::SlotGranted { lease_id, .. } => Ok(vec![EngineAction::ReleaseSlot {
                    lease_id,
                    execution_path: String::new(),
                }]),
                EngineEvent::FlushCheckpoint { timestamp } => {
                    self.touch_timestamp(timestamp.as_deref());
                    Ok(vec![EngineAction::SaveCheckpoint {
                        snapshot: Box::new(self.checkpoint.clone()),
                    }])
                }
                _ => Err(GraphError::EngineProtocol(
                    "RunEngine has already finished; no further events accepted".into(),
                )),
            };
        }

        let mut actions = Vec::new();
        match event {
            EngineEvent::Start { timestamp } => {
                if self.started {
                    return Err(GraphError::EngineProtocol(
                        "RunEngine::Start was already delivered".into(),
                    ));
                }
                self.started = true;
                self.touch_timestamp(timestamp.as_deref());
                self.recompute_metrics(&mut actions)?;
                self.schedule_frontier(&mut actions)?;
            }
            EngineEvent::SlotGranted {
                request_id,
                lease_id,
            } => {
                self.handle_slot_granted(request_id, lease_id, &mut actions)?;
            }
            EngineEvent::TaskCompleted {
                execution_path,
                output,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_task_completed(&execution_path, output, &mut actions)?;
            }
            EngineEvent::TaskFailed {
                execution_path,
                message,
                code,
                is_transient,
                should_retry,
                retry_after_ms,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_task_failed(
                    &execution_path,
                    message,
                    code,
                    is_transient,
                    should_retry,
                    retry_after_ms,
                    &mut actions,
                )?;
            }
            EngineEvent::RunWhenEvaluated {
                execution_path,
                should_run,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_run_when_evaluated(&execution_path, should_run, &mut actions)?;
            }
            EngineEvent::BranchSelected {
                execution_path,
                selected_case,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_branch_selected(&execution_path, selected_case, &mut actions)?;
            }
            EngineEvent::ExpandDiscovered {
                execution_path,
                manifest,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_expand_discovered(&execution_path, manifest, &mut actions)?;
            }
            EngineEvent::ExpandBuilt {
                execution_path,
                nodes,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_expand_built(&execution_path, &nodes, &mut actions)?;
            }
            EngineEvent::LoopConditionEvaluated {
                execution_path,
                result,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_loop_condition_evaluated(&execution_path, result, &mut actions)?;
            }
            EngineEvent::LoopBodyBuilt {
                execution_path,
                nodes,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_loop_body_built(&execution_path, &nodes, &mut actions)?;
            }
            EngineEvent::CatchCompleted {
                execution_path,
                nodes,
                output,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_catch_completed(&execution_path, &nodes, output, &mut actions)?;
            }
            EngineEvent::CatchFailed {
                execution_path,
                message,
                code,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_catch_failed(&execution_path, message, code, &mut actions)?;
            }
            EngineEvent::RetryTimerFired {
                timer_id,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_retry_timer_fired(timer_id, &mut actions)?;
            }
            EngineEvent::Cancel {
                reason,
                timed_out,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                self.handle_cancel(&reason, timed_out, &mut actions);
            }
            EngineEvent::CheckpointMetadataUpdated {
                key,
                value,
                timestamp,
            } => {
                self.touch_timestamp(timestamp.as_deref());
                if let Some(v) = value {
                    validate_finite_json(&v, &format!("checkpoint.metadata['{key}']"))?;
                    self.checkpoint.metadata.insert(key, v);
                } else {
                    self.checkpoint.metadata.shift_remove(&key);
                }
            }
            EngineEvent::FlushCheckpoint { timestamp } => {
                self.touch_timestamp(timestamp.as_deref());
                actions.push(EngineAction::SaveCheckpoint {
                    snapshot: Box::new(self.checkpoint.clone()),
                });
            }
        }

        if self.started && !self.finished {
            self.check_completion(&mut actions);
        }
        Ok(actions)
    }

    fn path_exists(&self, path: &str) -> bool {
        self.nodes.contains_key(path)
            || self.checkpoint.node_states.contains_key(path)
            || self.checkpoint.outputs.contains_key(path)
    }

    fn touch_timestamp(&mut self, ts: Option<&str>) {
        if let Some(ts) = ts
            && !ts.is_empty()
        {
            ts.clone_into(&mut self.checkpoint.updated_at);
            if self.checkpoint.started_at.is_empty() {
                ts.clone_into(&mut self.checkpoint.started_at);
            }
        }
    }

    fn create_child_scope(
        &mut self,
        parent: usize,
        on_failure: FailurePolicy,
        isolate_from_parent_fail_fast: bool,
    ) -> usize {
        let id = self.scopes.len();
        self.scopes.push(ScopeState {
            parent: Some(parent),
            on_failure,
            isolate_from_parent_fail_fast,
            fail_fast_triggered: false,
        });
        id
    }

    fn is_normal_aborted(&self, mut scope_id: usize) -> bool {
        if self.external_cancel.is_some() {
            return true;
        }
        loop {
            let scope = &self.scopes[scope_id];
            if scope.fail_fast_triggered {
                return true;
            }
            if scope.isolate_from_parent_fail_fast {
                return false;
            }
            match scope.parent {
                Some(parent) => scope_id = parent,
                None => return false,
            }
        }
    }

    fn is_node_aborted(&self, node: &LiveNode) -> bool {
        if node.in_cleanup_handler {
            self.external_cancel.is_some()
        } else {
            self.is_normal_aborted(node.scope_id)
        }
    }

    fn cancel_skip_reason(&self) -> SkipReason {
        match self.external_cancel {
            Some(GraphRunStatus::TimedOut) => SkipReason::TimedOut,
            _ => SkipReason::Cancelled,
        }
    }

    fn register_scope(
        &mut self,
        nodes: &[NodeDef],
        scope_path: &[String],
        parent_barrier: Option<&str>,
        scope_id: usize,
    ) -> GraphResult<Vec<String>> {
        let scope_prefix = scope_path.join("/");
        let parent_in_cleanup = parent_barrier
            .and_then(|p| self.nodes.get(p))
            .is_some_and(|n| n.in_cleanup_handler);

        let mut seen: HashSet<&str> = HashSet::with_capacity(nodes.len());
        let mut dag_nodes = Vec::with_capacity(nodes.len());

        for node in nodes {
            assert_valid_segment(node.id(), &format!("node in scope '{scope_prefix}'"))?;
            if !seen.insert(node.id()) {
                return Err(GraphError::DuplicateNode(format!(
                    "Duplicate node id '{}' in scope '{scope_prefix}'",
                    node.id()
                )));
            }
            self.validate_node_def(node, &scope_prefix)?;
            dag_nodes.push(DagNode {
                id: node.id().to_owned(),
                depends_on: node.depends_on().to_vec(),
                weight: node.weight(),
            });
        }

        // Validate edges, finite weights, and acyclicity immediately.
        analyze_weighted_dag(
            &DagPlanOptions {
                nodes: dag_nodes,
                label: Some(scope_prefix.clone()),
                completed: Vec::new(),
            },
            true,
        )?;

        let mut registered = Vec::with_capacity(nodes.len());
        for node in nodes {
            let mut path_segments = scope_path.to_vec();
            path_segments.push(node.id().to_owned());
            let execution_path = path_segments.join("/");
            if self.nodes.contains_key(&execution_path) {
                return Err(GraphError::DuplicateNode(format!(
                    "Duplicate execution path '{execution_path}'"
                )));
            }
            let dependencies: Vec<String> = node
                .depends_on()
                .iter()
                .map(|dep| format!("{scope_prefix}/{dep}"))
                .collect();
            let is_cleanup = node.run_when() != RunCondition::AllSucceeded;
            let retry_state = match node {
                NodeDef::Task(t) => match &t.retry {
                    Some(policy) => Some(RetryState::new(policy.clone())?),
                    None => None,
                },
                _ => None,
            };

            self.next_declaration_order += 1;
            self.nodes.insert(
                execution_path.clone(),
                LiveNode {
                    path_segments,
                    scope_path: scope_path.to_vec(),
                    scope_id,
                    def: node.clone(),
                    dependencies,
                    parent_barrier: parent_barrier.map(str::to_owned),
                    in_cleanup_handler: parent_in_cleanup || is_cleanup,
                    declaration_order: self.next_declaration_order,
                    status: NodeStatus::Pending,
                    phase: NodePhase::Pending,
                    upstream_failed: false,
                    in_catch: false,
                    retry_state,
                    error: None,
                    branch_case: None,
                    loop_state: None,
                    metrics: None,
                    exact_tail: None,
                    exact_weight: None,
                },
            );
            registered.push(execution_path);
        }

        Ok(registered)
    }

    fn validate_static_scope(&self, nodes: &[NodeDef], scope_prefix: &str) -> GraphResult<()> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(nodes.len());
        let mut dag_nodes = Vec::with_capacity(nodes.len());

        for node in nodes {
            assert_valid_segment(node.id(), &format!("node in scope '{scope_prefix}'"))?;
            if !seen.insert(node.id()) {
                return Err(GraphError::DuplicateNode(format!(
                    "Duplicate node id '{}' in scope '{scope_prefix}'",
                    node.id()
                )));
            }
            self.validate_node_def(node, scope_prefix)?;
            dag_nodes.push(DagNode {
                id: node.id().to_owned(),
                depends_on: node.depends_on().to_vec(),
                weight: node.weight(),
            });
        }

        analyze_weighted_dag(
            &DagPlanOptions {
                nodes: dag_nodes,
                label: Some(scope_prefix.to_owned()),
                completed: Vec::new(),
            },
            true,
        )?;
        Ok(())
    }

    fn validate_node_def(&self, node: &NodeDef, scope_prefix: &str) -> GraphResult<()> {
        if !node.weight().is_finite() || node.weight() < 0.0 {
            return Err(GraphError::NonFiniteValue(format!(
                "Node '{scope_prefix}/{}' weight must be a finite non-negative number",
                node.id()
            )));
        }
        match node {
            NodeDef::Task(task) => self.validate_task_def(task, scope_prefix),
            NodeDef::Branch(branch) => {
                for (case_key, case_nodes) in &branch.cases {
                    assert_valid_segment(
                        case_key,
                        &format!("branch case of '{scope_prefix}/{}'", branch.id),
                    )?;
                    let case_scope = format!("{scope_prefix}/{}/{case_key}", branch.id);
                    self.validate_static_scope(case_nodes, &case_scope)?;
                }
                Ok(())
            }
            NodeDef::Loop(loop_def) => {
                if let LoopBodyDef::Static { nodes } = &loop_def.body {
                    let body_scope = format!("{scope_prefix}/{}", loop_def.id);
                    self.validate_static_scope(nodes, &body_scope)?;
                }
                Ok(())
            }
            NodeDef::Expand(_) => Ok(()),
        }
    }

    fn validate_task_def(&self, task: &TaskNodeDef, scope_prefix: &str) -> GraphResult<()> {
        if task.slots == 0 {
            return Err(GraphError::InvalidSlots(format!(
                "Task '{scope_prefix}/{}' slots must be >= 1 (received 0; slots: 0 is not supported)",
                task.id
            )));
        }
        let lane_name = if task.lane.is_empty() {
            DEFAULT_LANE
        } else {
            task.lane.as_str()
        };
        if let Some(caps) = &self.lane_capacities {
            let Some(&cap) = caps.get(lane_name) else {
                let configured: Vec<&str> = caps.keys().map(String::as_str).collect();
                return Err(GraphError::InvalidLane(format!(
                    "Unknown scheduler lane '{lane_name}'. Configured lanes: {}",
                    configured.join(", ")
                )));
            };
            if let Some(limit) = cap
                && task.slots > limit
            {
                return Err(GraphError::InvalidSlots(format!(
                    "Task '{scope_prefix}/{}' slots ({}) exceeds lane '{lane_name}' capacity ({limit})",
                    task.id, task.slots
                )));
            }
        }
        if let Some(retry) = &task.retry {
            retry.validate()?;
        }
        Ok(())
    }

    fn recompute_metrics(&mut self, actions: &mut Vec<EngineAction>) -> GraphResult<()> {
        let mut active_set: HashSet<&str> = HashSet::new();
        for (path, entry) in &self.nodes {
            if matches!(entry.status, NodeStatus::Pending | NodeStatus::Running) {
                active_set.insert(path.as_str());
            }
        }
        if active_set.is_empty() {
            return Ok(());
        }

        let mut active_dag = Vec::with_capacity(active_set.len());
        for (path, entry) in &self.nodes {
            if !active_set.contains(path.as_str()) {
                continue;
            }
            let mut deps = Vec::new();
            for dep in &entry.dependencies {
                if active_set.contains(dep.as_str()) {
                    deps.push(dep.clone());
                }
            }
            let has_active_children = if let NodePhase::AwaitingChildren { children } = &entry.phase
            {
                for child in children {
                    if active_set.contains(child.as_str()) {
                        deps.push(child.clone());
                    }
                }
                true
            } else {
                false
            };
            let weight = if has_active_children {
                0.0
            } else {
                entry.def.weight()
            };
            active_dag.push(DagNode {
                id: path.clone(),
                depends_on: deps,
                weight,
            });
        }

        let analysis = analyze_weighted_dag(
            &DagPlanOptions {
                nodes: active_dag,
                label: Some(self.graph_id.clone()),
                completed: Vec::new(),
            },
            true,
        )?;

        for (path, entry) in &mut self.nodes {
            let Some(metrics) = analysis.plan.nodes.get(path.as_str()) else {
                continue;
            };
            entry.metrics = Some(metrics.clone());
            entry.exact_tail = analysis.exact_tail_decimal(path.as_str());
            entry.exact_weight = analysis.exact_weight_decimal(path.as_str());

            if let NodePhase::AwaitingSlot { request_id } = entry.phase {
                let priority = build_slot_priority(entry);
                actions.push(EngineAction::UpdateSlotPriority {
                    request_id,
                    execution_path: path.clone(),
                    priority,
                });
            }
        }
        Ok(())
    }

    fn schedule_frontier(&mut self, actions: &mut Vec<EngineAction>) -> GraphResult<()> {
        if self.finished || self.external_cancel.is_some() {
            return Ok(());
        }

        // Iteratively process skips, checkpoint restorations, custom run_when, and control starts.
        loop {
            let mut progressed = false;
            let paths: Vec<String> = self.nodes.keys().cloned().collect();

            for path in paths {
                if self.finished || self.external_cancel.is_some() {
                    return Ok(());
                }
                let is_pending = self.nodes.get(&path).is_some_and(|n| {
                    n.status == NodeStatus::Pending && matches!(n.phase, NodePhase::Pending)
                });
                if !is_pending {
                    continue;
                }
                if !self.dependencies_settled(&path) {
                    continue;
                }

                // Scope fail-fast cancellation for non-cleanup nodes
                let node_aborted = {
                    let entry = &self.nodes[&path];
                    self.is_node_aborted(entry)
                };
                if node_aborted {
                    self.skip_node(&path, true, self.cancel_skip_reason(), actions)?;
                    progressed = true;
                    continue;
                }

                let (should_run, upstream_failed) = self.evaluate_declarative_run_when(&path);
                if !should_run {
                    self.skip_node(&path, upstream_failed, SkipReason::RunCondition, actions)?;
                    progressed = true;
                    continue;
                }

                // Already completed in checkpoint -> restore without re-running!
                if self.is_checkpoint_completed(&path) {
                    self.restore_checkpoint_node(&path, actions)?;
                    progressed = true;
                    continue;
                }

                // Custom host-evaluated `run_when` predicate
                if self.nodes[&path].def.has_run_when_predicate() {
                    let entry = self.nodes.get_mut(&path).expect("node exists");
                    entry.status = NodeStatus::Running;
                    entry.phase = NodePhase::AwaitingRunWhen { cancelling: false };
                    actions.push(EngineAction::EvalRunWhen {
                        execution_path: path,
                        node_id: entry.def.id().to_owned(),
                        scope_path: entry.scope_path.clone(),
                    });
                    progressed = true;
                    continue;
                }

                self.admit_ready_node(&path, actions)?;
                progressed = true;
            }

            if !progressed {
                break;
            }
        }

        Ok(())
    }

    fn dependencies_settled(&self, path: &str) -> bool {
        self.nodes[path]
            .dependencies
            .iter()
            .all(|dep| self.nodes.get(dep).is_some_and(|n| n.status.is_settled()))
    }

    fn evaluate_declarative_run_when(&self, path: &str) -> (bool, bool) {
        let entry = &self.nodes[path];
        let mut any_failed = false;
        let mut any_skipped = false;
        for dep in &entry.dependencies {
            if let Some(d) = self.nodes.get(dep) {
                if d.status == NodeStatus::Failed || d.upstream_failed {
                    any_failed = true;
                }
                if d.status == NodeStatus::Skipped {
                    any_skipped = true;
                }
            }
        }
        match entry.def.run_when() {
            RunCondition::Always => (true, any_failed),
            RunCondition::AnyFailed => (any_failed, any_failed),
            RunCondition::AllSucceeded => (!any_failed && !any_skipped, any_failed),
        }
    }

    fn is_checkpoint_completed(&self, path: &str) -> bool {
        self.checkpoint.node_states.get(path) == Some(&NodeStatus::Completed)
            || self.checkpoint.outputs.contains_key(path)
    }

    fn skip_node(
        &mut self,
        path: &str,
        upstream_failed: bool,
        reason: SkipReason,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let (node_id, node_kind) = {
            let entry = self.nodes.get_mut(path).expect("node exists");
            entry.status = NodeStatus::Skipped;
            entry.phase = NodePhase::Settled;
            entry.upstream_failed = upstream_failed;
            (entry.def.id().to_owned(), entry.def.kind())
        };
        self.checkpoint
            .node_states
            .insert(path.to_owned(), NodeStatus::Skipped);
        actions.push(EngineAction::EmitEvent {
            event: GraphEvent::NodeSkipped {
                graph_id: self.graph_id.clone(),
                node_id,
                node_kind,
                execution_path: path.to_owned(),
                reason,
            },
        });
        self.on_child_settled(path, actions)
    }

    fn restore_checkpoint_node(
        &mut self,
        path: &str,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let (node_id, node_kind) = {
            let entry = self.nodes.get_mut(path).expect("node exists");
            entry.status = NodeStatus::Completed;
            entry.phase = NodePhase::Settled;
            (entry.def.id().to_owned(), entry.def.kind())
        };
        self.checkpoint
            .node_states
            .insert(path.to_owned(), NodeStatus::Completed);
        actions.push(EngineAction::EmitEvent {
            event: GraphEvent::NodeSkipped {
                graph_id: self.graph_id.clone(),
                node_id,
                node_kind,
                execution_path: path.to_owned(),
                reason: SkipReason::Checkpoint,
            },
        });
        self.on_child_settled(path, actions)
    }

    fn admit_ready_node(&mut self, path: &str, actions: &mut Vec<EngineAction>) -> GraphResult<()> {
        let kind = self.nodes[path].def.kind();
        match kind {
            NodeKind::Task => {
                self.request_task_slot(path, actions);
                Ok(())
            }
            NodeKind::Branch => self.start_branch(path, actions),
            NodeKind::Expand => {
                self.start_expand(path, actions);
                Ok(())
            }
            NodeKind::Loop => self.start_loop(path, actions),
        }
    }

    fn request_task_slot(&mut self, path: &str, actions: &mut Vec<EngineAction>) {
        let request_id = self.next_request_id;
        self.next_request_id += 1;

        let (lane, slots, priority) = {
            let entry = self.nodes.get_mut(path).expect("node exists");
            entry.status = NodeStatus::Running;
            entry.phase = NodePhase::AwaitingSlot { request_id };
            let NodeDef::Task(task) = &entry.def else {
                unreachable!("task kind checked")
            };
            let lane = if task.lane.is_empty() {
                DEFAULT_LANE.to_owned()
            } else {
                task.lane.clone()
            };
            (lane, task.slots, build_slot_priority(entry))
        };

        self.request_to_path.insert(request_id, path.to_owned());
        actions.push(EngineAction::RequestSlot {
            request_id,
            execution_path: path.to_owned(),
            lane,
            slots,
            priority,
        });
    }

    fn handle_slot_granted(
        &mut self,
        request_id: u64,
        lease_id: LeaseId,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(path) = self.request_to_path.remove(&request_id) else {
            // Request was already cancelled; release lease immediately so slots are conserved!
            actions.push(EngineAction::ReleaseSlot {
                lease_id,
                execution_path: String::new(),
            });
            return Ok(());
        };

        let is_aborted = self.is_node_aborted(&self.nodes[&path]);
        if is_aborted {
            actions.push(EngineAction::ReleaseSlot {
                lease_id,
                execution_path: path.clone(),
            });
            self.cancel_node_settled(&path, 0, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }

        let (node_id, scope_path, attempt, timeout_ms, emit_start) = {
            let entry = self.nodes.get_mut(&path).expect("node exists");
            let attempt = entry
                .retry_state
                .as_ref()
                .map_or(1, RetryState::current_attempt);
            let is_first_start = attempt == 1
                && entry
                    .retry_state
                    .as_ref()
                    .is_none_or(|rs| rs.infra_retries() == 0);
            entry.phase = NodePhase::RunningTask {
                lease_id,
                attempt,
                cancelling: false,
            };
            let NodeDef::Task(task) = &entry.def else {
                unreachable!("task node expected");
            };
            (
                task.id.clone(),
                entry.scope_path.clone(),
                attempt,
                task.timeout_ms,
                is_first_start,
            )
        };

        if emit_start {
            actions.push(EngineAction::EmitEvent {
                event: GraphEvent::NodeStart {
                    graph_id: self.graph_id.clone(),
                    node_id: node_id.clone(),
                    node_kind: NodeKind::Task,
                    execution_path: path.clone(),
                    attempt: 1,
                },
            });
        }
        actions.push(EngineAction::RunTask {
            execution_path: path,
            node_id,
            scope_path,
            attempt,
            timeout_ms,
        });
        Ok(())
    }

    fn handle_task_completed(
        &mut self,
        path: &str,
        output: Option<Value>,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(entry) = self.nodes.get(path) else {
            return Err(GraphError::EngineProtocol(format!(
                "TaskCompleted for unknown executionPath '{path}'"
            )));
        };
        let NodePhase::RunningTask {
            lease_id,
            attempt,
            cancelling,
        } = entry.phase
        else {
            return Err(GraphError::EngineProtocol(format!(
                "TaskCompleted for '{path}' which is not running"
            )));
        };

        if cancelling || self.is_node_aborted(&self.nodes[path]) {
            self.cancel_node_settled(path, attempt, actions)?;
            self.schedule_frontier(actions)?;
            actions.push(EngineAction::ReleaseSlot {
                lease_id,
                execution_path: path.to_owned(),
            });
            return Ok(());
        }

        if let Some(ref val) = output
            && let Err(err) = validate_finite_json(val, &format!("task output '{path}'"))
        {
            actions.push(EngineAction::ReleaseSlot {
                lease_id,
                execution_path: path.to_owned(),
            });
            let node_id = self.nodes[path].def.id().to_owned();
            let detail = FailureDetail::new(
                err.code(),
                err.to_string(),
                self.graph_id.clone(),
                node_id,
                path.to_owned(),
            );
            self.fail_node(path, detail, attempt, true, actions)?;
            return self.schedule_frontier(actions);
        }
        // Atomic frontier handoff: enqueue newly ready successors BEFORE releasing the slot.
        self.complete_node(path, output, attempt, actions)?;
        self.schedule_frontier(actions)?;
        actions.push(EngineAction::ReleaseSlot {
            lease_id,
            execution_path: path.to_owned(),
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_task_failed(
        &mut self,
        path: &str,
        message: String,
        code: Option<String>,
        is_transient: bool,
        should_retry: bool,
        retry_after_ms: Option<u64>,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(entry) = self.nodes.get(path) else {
            return Err(GraphError::EngineProtocol(format!(
                "TaskFailed for unknown executionPath '{path}'"
            )));
        };

        let (lease_id, attempt, was_cancelling, is_running_task) = match entry.phase {
            NodePhase::RunningTask {
                lease_id,
                attempt,
                cancelling,
            } => (Some(lease_id), attempt, cancelling, true),
            NodePhase::AwaitingRunWhen { cancelling } => (None, 0, cancelling, false),
            NodePhase::AwaitingBranchSelect { cancelling }
            | NodePhase::AwaitingExpandDiscover { cancelling }
            | NodePhase::AwaitingExpandBuild { cancelling }
            | NodePhase::AwaitingLoopCondition { cancelling, .. }
            | NodePhase::AwaitingLoopBody { cancelling } => (None, 1, cancelling, false),
            _ => {
                return Err(GraphError::EngineProtocol(format!(
                    "TaskFailed for '{path}' in non-executing phase"
                )));
            }
        };

        // Always release any active slot lease BEFORE retry timer or catch subgraph!
        if let Some(lid) = lease_id {
            actions.push(EngineAction::ReleaseSlot {
                lease_id: lid,
                execution_path: path.to_owned(),
            });
        }

        if was_cancelling || self.is_node_aborted(&self.nodes[path]) {
            self.cancel_node_settled(path, attempt, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }

        // Check retry policy for leaf tasks.
        if is_running_task
            && let Some(retry_state) = self
                .nodes
                .get_mut(path)
                .and_then(|n| n.retry_state.as_mut())
        {
            match retry_state.on_failure(is_transient, should_retry, retry_after_ms) {
                RetryDecision::RetryAfter {
                    delay_ms,
                    attempt: retry_num,
                    infra,
                } => {
                    let timer_id = self.next_timer_id;
                    self.next_timer_id += 1;
                    self.timer_to_path.insert(timer_id, path.to_owned());
                    self.nodes.get_mut(path).expect("node exists").phase =
                        NodePhase::AwaitingRetryTimer { timer_id };
                    actions.push(EngineAction::ScheduleTimer {
                        timer_id,
                        execution_path: path.to_owned(),
                        delay_ms,
                        attempt: retry_num,
                        infra,
                    });
                    return Ok(());
                }
                RetryDecision::Exhausted => {}
            }
        }

        let node_id = self.nodes[path].def.id().to_owned();
        let detail = FailureDetail::new(
            code.unwrap_or_else(|| "GRAPH_NODE_FAILED".to_owned()),
            message,
            self.graph_id.clone(),
            node_id,
            path.to_owned(),
        );
        self.fail_node(path, detail, attempt.max(1), true, actions)?;
        self.schedule_frontier(actions)
    }

    fn handle_retry_timer_fired(
        &mut self,
        timer_id: u64,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(path) = self.timer_to_path.remove(&timer_id) else {
            // Timer was already cancelled; ignore cleanly.
            return Ok(());
        };
        if self.is_node_aborted(&self.nodes[&path]) {
            let attempt = self.nodes[&path]
                .retry_state
                .as_ref()
                .map_or(1, RetryState::current_attempt);
            self.cancel_node_settled(&path, attempt, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }
        self.request_task_slot(&path, actions);
        Ok(())
    }

    fn handle_run_when_evaluated(
        &mut self,
        path: &str,
        should_run: bool,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(entry) = self.nodes.get(path) else {
            return Err(GraphError::EngineProtocol(format!(
                "RunWhenEvaluated for unknown executionPath '{path}'"
            )));
        };
        let NodePhase::AwaitingRunWhen { cancelling } = entry.phase else {
            return Err(GraphError::EngineProtocol(format!(
                "RunWhenEvaluated for '{path}' not awaiting run_when"
            )));
        };
        if cancelling || self.is_node_aborted(entry) {
            self.cancel_node_settled(path, 0, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }
        if !should_run {
            let (_, upstream_failed) = self.evaluate_declarative_run_when(path);
            self.skip_node(path, upstream_failed, SkipReason::RunCondition, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }
        self.admit_ready_node(path, actions)?;
        self.schedule_frontier(actions)
    }

    fn start_branch(&mut self, path: &str, actions: &mut Vec<EngineAction>) -> GraphResult<()> {
        let (node_id, scope_path) = {
            let entry = self.nodes.get_mut(path).expect("node exists");
            entry.status = NodeStatus::Running;
            (entry.def.id().to_owned(), entry.scope_path.clone())
        };
        actions.push(EngineAction::EmitEvent {
            event: GraphEvent::NodeStart {
                graph_id: self.graph_id.clone(),
                node_id: node_id.clone(),
                node_kind: NodeKind::Branch,
                execution_path: path.to_owned(),
                attempt: 1,
            },
        });

        // Replay persisted branch decision on checkpoint resume!
        if let Some(CheckpointDecision::Branch { selected_case }) =
            self.checkpoint.decisions.get(path).cloned()
        {
            return self.apply_branch_selection(path, selected_case, false, actions);
        }

        self.nodes.get_mut(path).expect("node exists").phase =
            NodePhase::AwaitingBranchSelect { cancelling: false };
        actions.push(EngineAction::EvalBranch {
            execution_path: path.to_owned(),
            node_id,
            scope_path,
        });
        Ok(())
    }

    fn handle_branch_selected(
        &mut self,
        path: &str,
        selected_case: Option<String>,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(entry) = self.nodes.get(path) else {
            return Err(GraphError::EngineProtocol(format!(
                "BranchSelected for unknown executionPath '{path}'"
            )));
        };
        let NodePhase::AwaitingBranchSelect { cancelling } = entry.phase else {
            return Err(GraphError::EngineProtocol(format!(
                "BranchSelected for '{path}' not awaiting branch selection"
            )));
        };
        if cancelling || self.is_node_aborted(entry) {
            self.cancel_node_settled(path, 1, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }
        self.apply_branch_selection(path, selected_case, true, actions)?;
        self.schedule_frontier(actions)
    }

    fn apply_branch_selection(
        &mut self,
        path: &str,
        selected_case: Option<String>,
        persist_decision: bool,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        if persist_decision {
            self.checkpoint.decisions.insert(
                path.to_owned(),
                CheckpointDecision::Branch {
                    selected_case: selected_case.clone(),
                },
            );
            actions.push(EngineAction::SaveCheckpoint {
                snapshot: Box::new(self.checkpoint.clone()),
            });
        }

        let (branch_def, path_segments, parent_scope_id, in_cleanup) = {
            let entry = self.nodes.get_mut(path).expect("node exists");
            entry.branch_case.clone_from(&selected_case);
            let NodeDef::Branch(b) = &entry.def else {
                unreachable!("branch node expected");
            };
            (
                b.clone(),
                entry.path_segments.clone(),
                entry.scope_id,
                entry.in_cleanup_handler,
            )
        };

        let Some(case_key) = selected_case else {
            let result = json!({ "branch": null, "outputs": {} });
            return self.complete_node(path, Some(result), 1, actions);
        };

        let Some(case_nodes) = branch_def.cases.get(&case_key) else {
            let valid: Vec<&str> = branch_def.cases.keys().map(String::as_str).collect();
            let valid_str = if valid.is_empty() {
                "none".to_owned()
            } else {
                valid.join(", ")
            };
            let detail = FailureDetail::new(
                "GRAPH_INVALID_DEFINITION",
                format!(
                    "Unknown branch case '{case_key}' for branch '{}' (valid cases: {valid_str})",
                    branch_def.id
                ),
                self.graph_id.clone(),
                branch_def.id,
                path.to_owned(),
            );
            return self.fail_node(path, detail, 1, true, actions);
        };

        if case_nodes.is_empty() {
            let result = json!({ "branch": case_key, "outputs": {} });
            return self.complete_node(path, Some(result), 1, actions);
        }

        if !is_valid_segment(&case_key) {
            let detail = FailureDetail::new(
                "GRAPH_INVALID_SEGMENT",
                format!("Invalid branch case segment '{case_key}'"),
                self.graph_id.clone(),
                branch_def.id,
                path.to_owned(),
            );
            return self.fail_node(path, detail, 1, true, actions);
        }

        let mut case_scope_path = path_segments;
        case_scope_path.push(case_key);
        let child_policy = branch_def
            .on_failure
            .unwrap_or(self.scopes[parent_scope_id].on_failure);
        let child_scope_id = self.create_child_scope(parent_scope_id, child_policy, in_cleanup);
        self.splice_children(path, case_nodes, &case_scope_path, child_scope_id, actions)
    }

    fn start_expand(&mut self, path: &str, actions: &mut Vec<EngineAction>) {
        let (node_id, scope_path, has_discover) = {
            let entry = self.nodes.get_mut(path).expect("node exists");
            entry.status = NodeStatus::Running;
            let NodeDef::Expand(exp) = &entry.def else {
                unreachable!("expand node expected");
            };
            (exp.id.clone(), entry.scope_path.clone(), exp.has_discover)
        };
        actions.push(EngineAction::EmitEvent {
            event: GraphEvent::NodeStart {
                graph_id: self.graph_id.clone(),
                node_id: node_id.clone(),
                node_kind: NodeKind::Expand,
                execution_path: path.to_owned(),
                attempt: 1,
            },
        });

        if has_discover {
            if let Some(manifest) = self.checkpoint.manifests.get(path).cloned() {
                self.nodes.get_mut(path).expect("node exists").phase =
                    NodePhase::AwaitingExpandBuild { cancelling: false };
                actions.push(EngineAction::EvalExpandBuild {
                    execution_path: path.to_owned(),
                    node_id,
                    scope_path,
                    manifest: Some(manifest),
                });
            } else {
                self.nodes.get_mut(path).expect("node exists").phase =
                    NodePhase::AwaitingExpandDiscover { cancelling: false };
                actions.push(EngineAction::EvalExpandDiscover {
                    execution_path: path.to_owned(),
                    node_id,
                    scope_path,
                });
            }
        } else {
            self.nodes.get_mut(path).expect("node exists").phase =
                NodePhase::AwaitingExpandBuild { cancelling: false };
            actions.push(EngineAction::EvalExpandBuild {
                execution_path: path.to_owned(),
                node_id,
                scope_path,
                manifest: None,
            });
        }
    }

    fn handle_expand_discovered(
        &mut self,
        path: &str,
        manifest: Value,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(entry) = self.nodes.get(path) else {
            return Err(GraphError::EngineProtocol(format!(
                "ExpandDiscovered for unknown executionPath '{path}'"
            )));
        };
        let NodePhase::AwaitingExpandDiscover { cancelling } = entry.phase else {
            return Err(GraphError::EngineProtocol(format!(
                "ExpandDiscovered for '{path}' not awaiting discover"
            )));
        };
        if cancelling || self.is_node_aborted(entry) {
            self.cancel_node_settled(path, 1, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }

        if let Err(err) = validate_finite_json(&manifest, &format!("expand manifest '{path}'")) {
            let detail = FailureDetail::new(
                err.code(),
                err.to_string(),
                self.graph_id.clone(),
                entry.def.id().to_owned(),
                path.to_owned(),
            );
            self.fail_node(path, detail, 1, true, actions)?;
            return self.schedule_frontier(actions);
        }

        self.checkpoint
            .manifests
            .insert(path.to_owned(), manifest.clone());
        actions.push(EngineAction::SaveCheckpoint {
            snapshot: Box::new(self.checkpoint.clone()),
        });

        let (node_id, scope_path) = {
            let entry = self.nodes.get_mut(path).expect("node exists");
            entry.phase = NodePhase::AwaitingExpandBuild { cancelling: false };
            (entry.def.id().to_owned(), entry.scope_path.clone())
        };
        actions.push(EngineAction::EvalExpandBuild {
            execution_path: path.to_owned(),
            node_id,
            scope_path,
            manifest: Some(manifest),
        });
        Ok(())
    }

    fn handle_expand_built(
        &mut self,
        path: &str,
        nodes: &[NodeDef],
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(entry) = self.nodes.get(path) else {
            return Err(GraphError::EngineProtocol(format!(
                "ExpandBuilt for unknown executionPath '{path}'"
            )));
        };
        let NodePhase::AwaitingExpandBuild { cancelling } = entry.phase else {
            return Err(GraphError::EngineProtocol(format!(
                "ExpandBuilt for '{path}' not awaiting build"
            )));
        };
        if cancelling || self.is_node_aborted(entry) {
            self.cancel_node_settled(path, 1, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }

        if nodes.is_empty() {
            self.complete_node(path, Some(json!({})), 1, actions)?;
            return self.schedule_frontier(actions);
        }

        let (exp_on_failure, path_segments, parent_scope_id, in_cleanup) = {
            let NodeDef::Expand(exp) = &entry.def else {
                unreachable!("expand node expected");
            };
            (
                exp.on_failure,
                entry.path_segments.clone(),
                entry.scope_id,
                entry.in_cleanup_handler,
            )
        };
        let child_policy = exp_on_failure.unwrap_or(self.scopes[parent_scope_id].on_failure);
        let child_scope_id = self.create_child_scope(parent_scope_id, child_policy, in_cleanup);
        self.splice_children(path, nodes, &path_segments, child_scope_id, actions)?;
        self.schedule_frontier(actions)
    }

    fn start_loop(&mut self, path: &str, actions: &mut Vec<EngineAction>) -> GraphResult<()> {
        let node_id = {
            let entry = self.nodes.get_mut(path).expect("node exists");
            entry.status = NodeStatus::Running;
            let saved = self.checkpoint.decisions.get(path).cloned();
            let loop_state = match saved {
                Some(CheckpointDecision::Loop {
                    completed_iterations,
                    needs_until_check,
                    iteration_outputs,
                }) => LoopRuntimeState {
                    completed_iterations,
                    iteration_outputs,
                    needs_until_check,
                },
                _ => LoopRuntimeState {
                    completed_iterations: 0,
                    iteration_outputs: Vec::new(),
                    needs_until_check: false,
                },
            };
            entry.loop_state = Some(loop_state);
            entry.def.id().to_owned()
        };

        actions.push(EngineAction::EmitEvent {
            event: GraphEvent::NodeStart {
                graph_id: self.graph_id.clone(),
                node_id,
                node_kind: NodeKind::Loop,
                execution_path: path.to_owned(),
                attempt: 1,
            },
        });

        self.advance_loop(path, false, actions)
    }

    #[allow(clippy::too_many_lines)]
    fn advance_loop(
        &mut self,
        path: &str,
        just_passed_while: bool,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let mut passed_while = just_passed_while;
        loop {
            if self.is_node_aborted(&self.nodes[path]) {
                return self.cancel_node_settled(path, 1, actions);
            }

            let (loop_def, path_segments, entry_scope_path, state) = {
                let entry = &self.nodes[path];
                let NodeDef::Loop(l) = &entry.def else {
                    unreachable!("loop node expected");
                };
                (
                    l.clone(),
                    entry.path_segments.clone(),
                    entry.scope_path.clone(),
                    entry.loop_state.clone().expect("loop state initialized"),
                )
            };

            // Step 1: Post-iteration `until` check
            if state.needs_until_check && loop_def.has_until {
                let mut until_scope = path_segments;
                until_scope.push(format!("iter-{}", state.completed_iterations));
                self.nodes.get_mut(path).expect("node exists").phase =
                    NodePhase::AwaitingLoopCondition {
                        kind: LoopConditionKind::Until,
                        checking_final_while: false,
                        cancelling: false,
                    };
                actions.push(EngineAction::EvalLoopCondition {
                    execution_path: path.to_owned(),
                    node_id: loop_def.id,
                    kind: LoopConditionKind::Until,
                    iteration: state.completed_iterations,
                    scope_path: until_scope,
                });
                return Ok(());
            }

            let prev_scope = if state.completed_iterations > 0 {
                let mut s = path_segments.clone();
                s.push(format!("iter-{}", state.completed_iterations));
                s
            } else {
                entry_scope_path
            };

            // Step 2: Check iteration cap
            if state.completed_iterations >= loop_def.max_iterations {
                if loop_def.has_while && !passed_while {
                    self.nodes.get_mut(path).expect("node exists").phase =
                        NodePhase::AwaitingLoopCondition {
                            kind: LoopConditionKind::While,
                            checking_final_while: true,
                            cancelling: false,
                        };
                    actions.push(EngineAction::EvalLoopCondition {
                        execution_path: path.to_owned(),
                        node_id: loop_def.id,
                        kind: LoopConditionKind::While,
                        iteration: state.completed_iterations,
                        scope_path: prev_scope,
                    });
                    return Ok(());
                }
                return self.finish_loop_exhausted(path, &loop_def, &state, actions);
            }

            // Step 3: Pre-iteration `while` check
            if loop_def.has_while && !passed_while {
                self.nodes.get_mut(path).expect("node exists").phase =
                    NodePhase::AwaitingLoopCondition {
                        kind: LoopConditionKind::While,
                        checking_final_while: false,
                        cancelling: false,
                    };
                actions.push(EngineAction::EvalLoopCondition {
                    execution_path: path.to_owned(),
                    node_id: loop_def.id,
                    kind: LoopConditionKind::While,
                    iteration: state.completed_iterations,
                    scope_path: prev_scope,
                });
                return Ok(());
            }

            // Step 4: Obtain iteration body nodes
            match loop_def.body {
                LoopBodyDef::Dynamic => {
                    self.nodes.get_mut(path).expect("node exists").phase =
                        NodePhase::AwaitingLoopBody { cancelling: false };
                    actions.push(EngineAction::EvalLoopBody {
                        execution_path: path.to_owned(),
                        node_id: loop_def.id,
                        iteration: state.completed_iterations,
                        scope_path: prev_scope,
                    });
                    return Ok(());
                }
                LoopBodyDef::Static { nodes } => {
                    if nodes.is_empty() {
                        self.record_empty_loop_iteration(path, loop_def.has_until, actions);
                        passed_while = false;
                        continue;
                    }
                    return self.splice_loop_iteration(
                        path,
                        &nodes,
                        state.completed_iterations + 1,
                        loop_def.on_failure,
                        actions,
                    );
                }
            }
        }
    }

    fn handle_loop_condition_evaluated(
        &mut self,
        path: &str,
        result: bool,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(entry) = self.nodes.get(path) else {
            return Err(GraphError::EngineProtocol(format!(
                "LoopConditionEvaluated for unknown executionPath '{path}'"
            )));
        };
        let NodePhase::AwaitingLoopCondition {
            kind,
            checking_final_while,
            cancelling,
        } = entry.phase
        else {
            return Err(GraphError::EngineProtocol(format!(
                "LoopConditionEvaluated for '{path}' not awaiting loop condition"
            )));
        };
        if cancelling || self.is_node_aborted(entry) {
            self.cancel_node_settled(path, 1, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }

        let (loop_def, state) = {
            let NodeDef::Loop(l) = &entry.def else {
                unreachable!("loop node expected");
            };
            (
                l.clone(),
                entry.loop_state.clone().expect("loop state exists"),
            )
        };

        match kind {
            LoopConditionKind::Until => {
                if result {
                    self.complete_loop(
                        path,
                        &state,
                        LoopTermination::Until,
                        true,
                        false,
                        false,
                        actions,
                    )?;
                } else {
                    if let Some(ls) = self.nodes.get_mut(path).and_then(|n| n.loop_state.as_mut()) {
                        ls.needs_until_check = false;
                    }
                    let updated = self.nodes[path].loop_state.clone().expect("loop state");
                    self.persist_loop_decision(path, &updated, actions);
                    self.advance_loop(path, false, actions)?;
                }
            }
            LoopConditionKind::While => {
                if !result {
                    self.complete_loop(
                        path,
                        &state,
                        LoopTermination::While,
                        true,
                        false,
                        state.completed_iterations == 0,
                        actions,
                    )?;
                } else if checking_final_while {
                    self.finish_loop_exhausted(path, &loop_def, &state, actions)?;
                } else {
                    self.advance_loop(path, true, actions)?;
                }
            }
        }

        self.schedule_frontier(actions)
    }

    fn handle_loop_body_built(
        &mut self,
        path: &str,
        nodes: &[NodeDef],
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(entry) = self.nodes.get(path) else {
            return Err(GraphError::EngineProtocol(format!(
                "LoopBodyBuilt for unknown executionPath '{path}'"
            )));
        };
        let NodePhase::AwaitingLoopBody { cancelling } = entry.phase else {
            return Err(GraphError::EngineProtocol(format!(
                "LoopBodyBuilt for '{path}' not awaiting loop body"
            )));
        };
        if cancelling || self.is_node_aborted(entry) {
            self.cancel_node_settled(path, 1, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }

        let (has_until, on_failure, completed_iterations) = {
            let NodeDef::Loop(l) = &entry.def else {
                unreachable!("loop node expected");
            };
            let ls = entry.loop_state.as_ref().expect("loop state");
            (l.has_until, l.on_failure, ls.completed_iterations)
        };

        if nodes.is_empty() {
            self.record_empty_loop_iteration(path, has_until, actions);
            self.advance_loop(path, false, actions)?;
        } else {
            self.splice_loop_iteration(path, nodes, completed_iterations + 1, on_failure, actions)?;
        }
        self.schedule_frontier(actions)
    }

    fn record_empty_loop_iteration(
        &mut self,
        path: &str,
        has_until: bool,
        actions: &mut Vec<EngineAction>,
    ) {
        let updated = {
            let ls = self
                .nodes
                .get_mut(path)
                .and_then(|n| n.loop_state.as_mut())
                .expect("loop state");
            ls.completed_iterations += 1;
            ls.iteration_outputs.push(json!({}));
            ls.needs_until_check = has_until;
            ls.clone()
        };
        self.persist_loop_decision(path, &updated, actions);
    }

    fn splice_loop_iteration(
        &mut self,
        path: &str,
        nodes: &[NodeDef],
        iter_num: u32,
        loop_on_failure: Option<FailurePolicy>,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let (mut iter_scope_path, parent_scope_id, in_cleanup) = {
            let entry = &self.nodes[path];
            (
                entry.path_segments.clone(),
                entry.scope_id,
                entry.in_cleanup_handler,
            )
        };
        iter_scope_path.push(format!("iter-{iter_num}"));
        let child_policy = loop_on_failure.unwrap_or(self.scopes[parent_scope_id].on_failure);
        let child_scope_id = self.create_child_scope(parent_scope_id, child_policy, in_cleanup);
        self.splice_children(path, nodes, &iter_scope_path, child_scope_id, actions)
    }

    fn finish_loop_exhausted(
        &mut self,
        path: &str,
        loop_def: &LoopNodeDef,
        state: &LoopRuntimeState,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        if loop_def.require_convergence {
            let detail = FailureDetail::new(
                "GRAPH_CONVERGENCE_FAILED",
                format!(
                    "Loop '{}' exhausted after {} iteration(s) without convergence",
                    loop_def.id, state.completed_iterations
                ),
                self.graph_id.clone(),
                loop_def.id.clone(),
                path.to_owned(),
            );
            return self.fail_node(path, detail, 1, true, actions);
        }
        self.complete_loop(
            path,
            state,
            LoopTermination::MaxIterations,
            false,
            true,
            state.completed_iterations == 0,
            actions,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn complete_loop(
        &mut self,
        path: &str,
        state: &LoopRuntimeState,
        termination: LoopTermination,
        converged: bool,
        exhausted: bool,
        skipped: bool,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let summary = LoopSummary {
            iterations: state.completed_iterations,
            termination,
            converged,
            exhausted,
            skipped,
        };
        let output = json!({
            "iterations": summary.iterations,
            "outputs": state.iteration_outputs,
            "termination": summary.termination,
            "converged": summary.converged,
            "exhausted": summary.exhausted,
            "skipped": summary.skipped,
        });
        self.complete_node(path, Some(output), 1, actions)
    }

    fn persist_loop_decision(
        &mut self,
        path: &str,
        state: &LoopRuntimeState,
        actions: &mut Vec<EngineAction>,
    ) {
        self.checkpoint.decisions.insert(
            path.to_owned(),
            CheckpointDecision::Loop {
                completed_iterations: state.completed_iterations,
                needs_until_check: state.needs_until_check,
                iteration_outputs: state.iteration_outputs.clone(),
            },
        );
        actions.push(EngineAction::SaveCheckpoint {
            snapshot: Box::new(self.checkpoint.clone()),
        });
    }

    fn splice_children(
        &mut self,
        barrier_path: &str,
        nodes: &[NodeDef],
        scope_path: &[String],
        child_scope_id: usize,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        match self.register_scope(nodes, scope_path, Some(barrier_path), child_scope_id) {
            Ok(child_paths) => {
                self.nodes
                    .get_mut(barrier_path)
                    .expect("barrier exists")
                    .phase = NodePhase::AwaitingChildren {
                    children: child_paths,
                };
                self.recompute_metrics(actions)?;
                Ok(())
            }
            Err(err) => {
                let (node_id, allow_catch) = {
                    let entry = &self.nodes[barrier_path];
                    (entry.def.id().to_owned(), !entry.in_catch)
                };
                let detail = FailureDetail::new(
                    err.code(),
                    err.to_string(),
                    self.graph_id.clone(),
                    node_id,
                    barrier_path.to_owned(),
                );
                self.fail_node(barrier_path, detail, 1, allow_catch, actions)
            }
        }
    }

    fn on_child_settled(
        &mut self,
        child_path: &str,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(barrier_path) = self.nodes[child_path].parent_barrier.clone() else {
            return Ok(());
        };
        let children = {
            let Some(barrier) = self.nodes.get(&barrier_path) else {
                return Ok(());
            };
            if barrier.status != NodeStatus::Running {
                return Ok(());
            }
            let NodePhase::AwaitingChildren { children } = &barrier.phase else {
                return Ok(());
            };
            if !children
                .iter()
                .all(|c| self.nodes.get(c).is_some_and(|n| n.status.is_settled()))
            {
                return Ok(());
            }
            children.clone()
        };

        // Collect JSON outputs and failed children.
        let mut collected = serde_json::Map::new();
        let mut failed_children = Vec::new();
        for cpath in &children {
            let child = &self.nodes[cpath];
            match child.status {
                NodeStatus::Completed => {
                    if let Some(val) = self.checkpoint.outputs.get(cpath) {
                        collected.insert(child.def.id().to_owned(), val.clone());
                    }
                }
                NodeStatus::Failed => {
                    failed_children.push(cpath.clone());
                }
                _ => {}
            }
        }
        let collected_val = Value::Object(collected);

        if self.external_cancel.is_some() {
            return self.cancel_node_settled(&barrier_path, 1, actions);
        }

        let in_catch = self.nodes[&barrier_path].in_catch;
        if in_catch {
            if !failed_children.is_empty() {
                let err = self.build_barrier_error(&barrier_path, &failed_children);
                return self.fail_node(&barrier_path, err, 1, false, actions);
            }
            if self.is_node_aborted(&self.nodes[&barrier_path]) {
                return self.cancel_node_settled(&barrier_path, 1, actions);
            }
            return self.complete_node(&barrier_path, Some(collected_val), 1, actions);
        }

        if !failed_children.is_empty() {
            let err = self.build_barrier_error(&barrier_path, &failed_children);
            return self.fail_node(&barrier_path, err, 1, true, actions);
        }

        if self.is_node_aborted(&self.nodes[&barrier_path]) {
            return self.cancel_node_settled(&barrier_path, 1, actions);
        }

        match self.nodes[&barrier_path].def.kind() {
            NodeKind::Branch => {
                let branch_case = self.nodes[&barrier_path].branch_case.clone();
                let result = json!({
                    "branch": branch_case,
                    "outputs": collected_val,
                });
                self.complete_node(&barrier_path, Some(result), 1, actions)
            }
            NodeKind::Expand => self.complete_node(&barrier_path, Some(collected_val), 1, actions),
            NodeKind::Loop => {
                let has_until = match &self.nodes[&barrier_path].def {
                    NodeDef::Loop(l) => l.has_until,
                    _ => false,
                };
                let updated = {
                    let ls = self
                        .nodes
                        .get_mut(&barrier_path)
                        .and_then(|n| n.loop_state.as_mut())
                        .expect("loop state");
                    ls.iteration_outputs.push(collected_val);
                    ls.completed_iterations += 1;
                    ls.needs_until_check = has_until;
                    ls.clone()
                };
                self.persist_loop_decision(&barrier_path, &updated, actions);
                self.advance_loop(&barrier_path, false, actions)
            }
            NodeKind::Task => Ok(()),
        }
    }

    fn build_barrier_error(&self, barrier_path: &str, failed_children: &[String]) -> FailureDetail {
        let barrier = &self.nodes[barrier_path];
        let mut causes = Vec::new();
        let mut parts = Vec::new();
        for cpath in failed_children {
            let child = &self.nodes[cpath];
            if let Some(err) = &child.error {
                parts.push(format!("{} ({})", child.def.id(), err.message));
                if err.causes.is_empty() {
                    causes.push(err.clone());
                } else {
                    causes.extend(err.causes.iter().cloned());
                }
            } else {
                parts.push(child.def.id().to_owned());
            }
        }
        let kind_str = match barrier.def.kind() {
            NodeKind::Task => "task",
            NodeKind::Branch => "branch",
            NodeKind::Loop => "loop",
            NodeKind::Expand => "expand",
        };
        FailureDetail::new(
            "GRAPH_NODE_FAILED",
            format!(
                "{kind_str} '{}' failed due to child failure: {}",
                barrier.def.id(),
                parts.join(", ")
            ),
            self.graph_id.clone(),
            barrier.def.id().to_owned(),
            barrier_path.to_owned(),
        )
        .with_causes(causes)
    }

    fn handle_catch_completed(
        &mut self,
        path: &str,
        nodes: &[NodeDef],
        output: Option<Value>,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(entry) = self.nodes.get(path) else {
            return Err(GraphError::EngineProtocol(format!(
                "CatchCompleted for unknown executionPath '{path}'"
            )));
        };
        let NodePhase::AwaitingCatch { cancelling } = entry.phase else {
            return Err(GraphError::EngineProtocol(format!(
                "CatchCompleted for '{path}' not awaiting catch"
            )));
        };
        if cancelling || self.is_node_aborted(entry) {
            self.cancel_node_settled(path, 1, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }

        if nodes.is_empty() {
            let val = match output {
                Some(v) => {
                    if let Err(err) = validate_finite_json(&v, &format!("catch output '{path}'")) {
                        let detail = FailureDetail::new(
                            err.code(),
                            err.to_string(),
                            self.graph_id.clone(),
                            entry.def.id().to_owned(),
                            path.to_owned(),
                        );
                        self.fail_node(path, detail, 1, false, actions)?;
                        return self.schedule_frontier(actions);
                    }
                    Some(v)
                }
                None => Some(json!({})),
            };
            self.complete_node(path, val, 1, actions)?;
            return self.schedule_frontier(actions);
        }

        let (mut catch_scope_path, parent_scope_id, in_cleanup) = (
            entry.path_segments.clone(),
            entry.scope_id,
            entry.in_cleanup_handler,
        );
        catch_scope_path.push("catch".to_owned());
        let child_policy = self.scopes[parent_scope_id].on_failure;
        let child_scope_id = self.create_child_scope(parent_scope_id, child_policy, in_cleanup);
        self.splice_children(path, nodes, &catch_scope_path, child_scope_id, actions)?;
        self.schedule_frontier(actions)
    }

    fn handle_catch_failed(
        &mut self,
        path: &str,
        message: String,
        code: Option<String>,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let Some(entry) = self.nodes.get(path) else {
            return Err(GraphError::EngineProtocol(format!(
                "CatchFailed for unknown executionPath '{path}'"
            )));
        };
        let NodePhase::AwaitingCatch { cancelling } = entry.phase else {
            return Err(GraphError::EngineProtocol(format!(
                "CatchFailed for '{path}' not awaiting catch"
            )));
        };
        if cancelling || self.is_node_aborted(entry) {
            self.cancel_node_settled(path, 1, actions)?;
            self.schedule_frontier(actions)?;
            return Ok(());
        }
        let detail = FailureDetail::new(
            code.unwrap_or_else(|| "GRAPH_NODE_FAILED".to_owned()),
            message,
            self.graph_id.clone(),
            entry.def.id().to_owned(),
            path.to_owned(),
        );
        self.fail_node(path, detail, 1, false, actions)?;
        self.schedule_frontier(actions)
    }

    fn complete_node(
        &mut self,
        path: &str,
        output: Option<Value>,
        attempt: u32,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let (node_id, node_kind) = {
            let entry = self.nodes.get_mut(path).expect("node exists");
            entry.status = NodeStatus::Completed;
            entry.phase = NodePhase::Settled;
            (entry.def.id().to_owned(), entry.def.kind())
        };
        self.checkpoint
            .node_states
            .insert(path.to_owned(), NodeStatus::Completed);
        if let Some(val) = output {
            self.checkpoint.outputs.insert(path.to_owned(), val);
        }
        actions.push(EngineAction::SaveCheckpoint {
            snapshot: Box::new(self.checkpoint.clone()),
        });
        actions.push(EngineAction::EmitEvent {
            event: GraphEvent::NodeComplete {
                graph_id: self.graph_id.clone(),
                node_id,
                node_kind,
                execution_path: path.to_owned(),
                attempt,
            },
        });
        self.on_child_settled(path, actions)
    }

    fn fail_node(
        &mut self,
        path: &str,
        detail: FailureDetail,
        attempt: u32,
        allow_catch: bool,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let can_catch = {
            let entry = &self.nodes[path];
            allow_catch && entry.def.has_catch() && !entry.in_catch && !self.is_node_aborted(entry)
        };
        if can_catch {
            let (node_id, scope_path) = {
                let entry = self.nodes.get_mut(path).expect("node exists");
                entry.in_catch = true;
                entry.status = NodeStatus::Running;
                entry.phase = NodePhase::AwaitingCatch { cancelling: false };
                (entry.def.id().to_owned(), entry.scope_path.clone())
            };
            actions.push(EngineAction::EvalCatch {
                execution_path: path.to_owned(),
                node_id,
                scope_path,
                error: detail,
            });
            return Ok(());
        }

        let (node_id, node_kind, scope_id, is_root) = {
            let entry = self.nodes.get_mut(path).expect("node exists");
            entry.status = NodeStatus::Failed;
            entry.phase = NodePhase::Settled;
            entry.error = Some(detail.clone());
            (
                entry.def.id().to_owned(),
                entry.def.kind(),
                entry.scope_id,
                entry.parent_barrier.is_none(),
            )
        };

        if is_root {
            self.had_error = true;
            if self.first_error.is_none() {
                self.first_error = Some(detail.clone());
            }
        }

        self.checkpoint
            .node_states
            .insert(path.to_owned(), NodeStatus::Failed);
        self.checkpoint.error = Some(detail.message.clone());

        actions.push(EngineAction::EmitEvent {
            event: GraphEvent::NodeFailed {
                graph_id: self.graph_id.clone(),
                node_id,
                node_kind,
                execution_path: path.to_owned(),
                attempt,
                error: detail.clone(),
            },
        });

        self.trigger_scope_fail_fast(scope_id, &detail.message, actions)?;

        if self.external_cancel.is_none() {
            actions.push(EngineAction::SaveCheckpoint {
                snapshot: Box::new(self.checkpoint.clone()),
            });
            self.on_child_settled(path, actions)?;
        }
        Ok(())
    }

    fn trigger_scope_fail_fast(
        &mut self,
        scope_id: usize,
        reason: &str,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        if self.scopes[scope_id].on_failure != FailurePolicy::FailFast
            || self.scopes[scope_id].fail_fast_triggered
        {
            return Ok(());
        }
        self.scopes[scope_id].fail_fast_triggered = true;
        self.cancel_aborted_nodes(reason, actions)
    }

    fn handle_cancel(&mut self, reason: &str, timed_out: bool, actions: &mut Vec<EngineAction>) {
        if self.external_cancel.is_some() {
            return;
        }
        self.external_cancel = Some(if timed_out {
            GraphRunStatus::TimedOut
        } else {
            GraphRunStatus::Cancelled
        });
        self.cancel_reason = Some(reason.to_owned());
        let _ = self.cancel_aborted_nodes(reason, actions);
    }

    #[allow(clippy::too_many_lines)]
    fn cancel_aborted_nodes(
        &mut self,
        reason: &str,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let paths: Vec<String> = self.nodes.keys().cloned().collect();
        let skip_reason = self.cancel_skip_reason();
        let mut newly_settled = Vec::new();

        for path in paths {
            let should_cancel = {
                let entry = &self.nodes[&path];
                !entry.status.is_settled() && self.is_node_aborted(entry)
            };
            if !should_cancel {
                continue;
            }

            let entry = self.nodes.get_mut(&path).expect("node exists");
            match &mut entry.phase {
                NodePhase::AwaitingSlot { request_id } => {
                    let req_id = *request_id;
                    self.request_to_path.remove(&req_id);
                    entry.status = NodeStatus::Skipped;
                    entry.phase = NodePhase::Settled;
                    entry.upstream_failed = true;
                    let node_id = entry.def.id().to_owned();
                    let node_kind = entry.def.kind();
                    actions.push(EngineAction::CancelNode {
                        execution_path: path.clone(),
                        request_id: Some(req_id),
                        lease_id: None,
                        timer_id: None,
                        reason: reason.to_owned(),
                    });
                    actions.push(EngineAction::EmitEvent {
                        event: GraphEvent::NodeCancelled {
                            graph_id: self.graph_id.clone(),
                            node_id,
                            node_kind,
                            execution_path: path.clone(),
                            attempt: 0,
                            reason: skip_reason,
                        },
                    });
                    newly_settled.push(path);
                }
                NodePhase::AwaitingRetryTimer { timer_id } => {
                    let tid = *timer_id;
                    self.timer_to_path.remove(&tid);
                    entry.status = NodeStatus::Skipped;
                    entry.phase = NodePhase::Settled;
                    entry.upstream_failed = true;
                    let node_id = entry.def.id().to_owned();
                    let node_kind = entry.def.kind();
                    let attempt = entry
                        .retry_state
                        .as_ref()
                        .map_or(1, RetryState::current_attempt);
                    actions.push(EngineAction::CancelNode {
                        execution_path: path.clone(),
                        request_id: None,
                        lease_id: None,
                        timer_id: Some(tid),
                        reason: reason.to_owned(),
                    });
                    actions.push(EngineAction::EmitEvent {
                        event: GraphEvent::NodeCancelled {
                            graph_id: self.graph_id.clone(),
                            node_id,
                            node_kind,
                            execution_path: path.clone(),
                            attempt,
                            reason: skip_reason,
                        },
                    });
                    newly_settled.push(path);
                }
                NodePhase::RunningTask {
                    lease_id,
                    cancelling,
                    ..
                } if !*cancelling => {
                    *cancelling = true;
                    let lid = *lease_id;
                    actions.push(EngineAction::CancelNode {
                        execution_path: path.clone(),
                        request_id: None,
                        lease_id: Some(lid),
                        timer_id: None,
                        reason: reason.to_owned(),
                    });
                }
                NodePhase::AwaitingRunWhen { cancelling }
                | NodePhase::AwaitingBranchSelect { cancelling }
                | NodePhase::AwaitingExpandDiscover { cancelling }
                | NodePhase::AwaitingExpandBuild { cancelling }
                | NodePhase::AwaitingLoopCondition { cancelling, .. }
                | NodePhase::AwaitingLoopBody { cancelling }
                | NodePhase::AwaitingCatch { cancelling }
                    if !*cancelling =>
                {
                    *cancelling = true;
                    actions.push(EngineAction::CancelNode {
                        execution_path: path.clone(),
                        request_id: None,
                        lease_id: None,
                        timer_id: None,
                        reason: reason.to_owned(),
                    });
                }
                NodePhase::Pending if self.external_cancel.is_some() => {
                    entry.status = NodeStatus::Skipped;
                    entry.phase = NodePhase::Settled;
                    entry.upstream_failed = true;
                    let node_id = entry.def.id().to_owned();
                    let node_kind = entry.def.kind();
                    actions.push(EngineAction::EmitEvent {
                        event: GraphEvent::NodeSkipped {
                            graph_id: self.graph_id.clone(),
                            node_id,
                            node_kind,
                            execution_path: path.clone(),
                            reason: skip_reason,
                        },
                    });
                    newly_settled.push(path);
                }
                _ => {}
            }
        }

        for path in newly_settled {
            self.checkpoint
                .node_states
                .insert(path.clone(), NodeStatus::Skipped);
            self.on_child_settled(&path, actions)?;
        }
        Ok(())
    }

    fn cancel_node_settled(
        &mut self,
        path: &str,
        attempt: u32,
        actions: &mut Vec<EngineAction>,
    ) -> GraphResult<()> {
        let skip_reason = self.cancel_skip_reason();
        let (node_id, node_kind) = {
            let entry = self.nodes.get_mut(path).expect("node exists");
            entry.status = NodeStatus::Skipped;
            entry.phase = NodePhase::Settled;
            entry.upstream_failed = true;
            (entry.def.id().to_owned(), entry.def.kind())
        };
        self.checkpoint
            .node_states
            .insert(path.to_owned(), NodeStatus::Skipped);
        actions.push(EngineAction::EmitEvent {
            event: GraphEvent::NodeCancelled {
                graph_id: self.graph_id.clone(),
                node_id,
                node_kind,
                execution_path: path.to_owned(),
                attempt,
                reason: skip_reason,
            },
        });
        self.on_child_settled(path, actions)
    }

    fn check_completion(&mut self, actions: &mut Vec<EngineAction>) {
        // Wait until all in-flight host calls and timers have drained!
        if !self.request_to_path.is_empty() || !self.timer_to_path.is_empty() {
            return;
        }
        if self
            .nodes
            .values()
            .any(|n| n.phase.is_in_flight_host_call())
        {
            return;
        }

        if let Some(cancel_status) = self.external_cancel {
            // Settle any remaining composite barriers whose children drained.
            for (path, entry) in &mut self.nodes {
                if !entry.status.is_settled() {
                    entry.status = NodeStatus::Skipped;
                    entry.phase = NodePhase::Settled;
                    self.checkpoint
                        .node_states
                        .insert(path.clone(), NodeStatus::Skipped);
                }
            }
            self.finish_run(cancel_status, actions);
            return;
        }

        let all_settled = self.nodes.values().all(|n| n.status.is_settled());
        if !all_settled {
            return;
        }

        let status = if self.had_error {
            GraphRunStatus::Failed
        } else {
            GraphRunStatus::Completed
        };
        self.finish_run(status, actions);
    }

    fn finish_run(&mut self, status: GraphRunStatus, actions: &mut Vec<EngineAction>) {
        self.finished = true;
        self.checkpoint.schema_version = CHECKPOINT_SCHEMA_VERSION;
        self.checkpoint.status = status;
        self.checkpoint.error = self.first_error.as_ref().map(|e| e.message.clone());

        actions.push(EngineAction::SaveCheckpoint {
            snapshot: Box::new(self.checkpoint.clone()),
        });
        actions.push(EngineAction::Finished {
            status,
            statuses: self.statuses(),
            error: self.first_error.clone(),
        });
    }
}

fn build_slot_priority(entry: &LiveNode) -> SlotPriority {
    let weight = entry.def.weight();
    let (tail, serial_steps, downstream_count) = match &entry.metrics {
        Some(m) => (
            m.critical_path_tail,
            m.remaining_serial_steps,
            m.downstream_count,
        ),
        None => (weight, 1, 0),
    };
    SlotPriority {
        critical_path_tail: tail,
        remaining_serial_steps: serial_steps,
        downstream_count,
        weight,
        declaration_order: entry.declaration_order,
        exact_tail: entry.exact_tail.as_ref().map(ExactDecimalWire::from),
        exact_weight: entry.exact_weight.as_ref().map(ExactDecimalWire::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lane_pool::{LanePool, LanePoolConfig, SlotRequest};
    use crate::retry::{BackoffStrategy, RetryPolicy};

    fn simple_task(id: &str, deps: &[&str], weight: f64) -> NodeDef {
        NodeDef::Task(TaskNodeDef {
            id: id.into(),
            depends_on: deps.iter().map(|s| (*s).to_owned()).collect(),
            weight,
            run_when: RunCondition::AllSucceeded,
            has_run_when_predicate: false,
            has_catch: false,
            lane: DEFAULT_LANE.into(),
            slots: 1,
            timeout_ms: None,
            retry: None,
        })
    }

    #[test]
    fn validates_definition_upfront_rejecting_slots_zero_and_unknown_lanes() {
        let mut t = TaskNodeDef {
            id: "bad".into(),
            depends_on: vec![],
            weight: 1.0,
            run_when: RunCondition::AllSucceeded,
            has_run_when_predicate: false,
            has_catch: false,
            lane: "default".into(),
            slots: 0,
            timeout_ms: None,
            retry: None,
        };
        let def = GraphDefinition {
            id: "g".into(),
            description: None,
            nodes: vec![NodeDef::Task(t.clone())],
        };
        assert_eq!(
            RunEngine::new(def, EngineOptions::default())
                .unwrap_err()
                .code(),
            "GRAPH_INVALID_SLOTS"
        );

        t.slots = 1;
        t.lane = "missing".into();
        let opts = EngineOptions {
            lane_capacities: Some(IndexMap::from([("default".into(), Some(2))])),
            ..EngineOptions::default()
        };
        assert_eq!(
            RunEngine::new(
                GraphDefinition {
                    id: "g".into(),
                    description: None,
                    nodes: vec![NodeDef::Task(t)],
                },
                opts
            )
            .unwrap_err()
            .code(),
            "GRAPH_INVALID_LANE"
        );
    }

    #[test]
    fn weighted_dag_executes_in_critical_path_order_with_lane_pool() {
        let def = GraphDefinition {
            id: "weighted".into(),
            description: None,
            nodes: vec![
                simple_task("small", &[], 1.0),
                simple_task("chain-a", &[], 2.0),
                simple_task("chain-b", &["chain-a"], 5.0),
                simple_task("medium", &[], 4.0),
            ],
        };
        let mut pool = LanePool::new(LanePoolConfig::with_concurrency(1)).unwrap();
        let mut engine = RunEngine::new(def, EngineOptions::default()).unwrap();
        let mut req_to_waiter: HashMap<u64, u64> = HashMap::new();
        let mut waiter_to_req: HashMap<u64, u64> = HashMap::new();
        let mut started = Vec::new();

        let mut pending_events = vec![EngineEvent::Start { timestamp: None }];
        while !engine.is_finished() {
            let ev = pending_events.remove(0);
            let actions = engine.step(ev).unwrap();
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
                    EngineAction::ReleaseSlot { lease_id, .. } => {
                        releases.push(lease_id);
                    }
                    EngineAction::RunTask {
                        execution_path,
                        node_id,
                        ..
                    } => {
                        started.push(node_id);
                        pending_events.push(EngineEvent::TaskCompleted {
                            execution_path,
                            output: Some(json!(true)),
                            timestamp: None,
                        });
                    }
                    _ => {}
                }
            }
            if !slot_reqs.is_empty() {
                let batch = pool.submit_batch(slot_reqs).unwrap();
                for (req_id, wid) in slot_req_ids.into_iter().zip(batch.waiter_ids) {
                    req_to_waiter.insert(req_id, wid);
                    waiter_to_req.insert(wid, req_id);
                }
                for granted in batch.granted {
                    let req_id = waiter_to_req.remove(&granted.waiter_id).unwrap();
                    pending_events.push(EngineEvent::SlotGranted {
                        request_id: req_id,
                        lease_id: granted.lease_id,
                    });
                }
            }
            for lease_id in releases {
                for granted in pool.release_slot(lease_id) {
                    let req_id = waiter_to_req.remove(&granted.waiter_id).unwrap();
                    pending_events.push(EngineEvent::SlotGranted {
                        request_id: req_id,
                        lease_id: granted.lease_id,
                    });
                }
            }
        }

        assert_eq!(started, vec!["chain-a", "chain-b", "medium", "small"]);
        assert_eq!(pool.total_active_slots(), 0);
        assert_eq!(pool.total_queued(), 0);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn retry_releases_slot_during_backoff_and_catches_on_exhaustion() {
        let def = GraphDefinition {
            id: "retry-catch".into(),
            description: None,
            nodes: vec![NodeDef::Task(TaskNodeDef {
                id: "flaky".into(),
                depends_on: vec![],
                weight: 1.0,
                run_when: RunCondition::AllSucceeded,
                has_run_when_predicate: false,
                has_catch: true,
                lane: "default".into(),
                slots: 1,
                timeout_ms: None,
                retry: Some(RetryPolicy {
                    max_attempts: 2,
                    max_infra_retries: 1,
                    backoff: BackoffStrategy::Fixed,
                    base_delay_ms: 10,
                    max_delay_ms: 100,
                }),
            })],
        };
        let mut engine = RunEngine::new(def, EngineOptions::default()).unwrap();
        let actions = engine.step(EngineEvent::Start { timestamp: None }).unwrap();
        let req1 = match &actions[0] {
            EngineAction::RequestSlot { request_id, .. } => *request_id,
            other => panic!("expected RequestSlot, got {other:?}"),
        };

        let actions = engine
            .step(EngineEvent::SlotGranted {
                request_id: req1,
                lease_id: 100,
            })
            .unwrap();
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, EngineAction::RunTask { attempt: 1, .. }))
        );

        // First failure is transient -> releases lease 100 and schedules infra retry timer!
        let actions = engine
            .step(EngineEvent::TaskFailed {
                execution_path: "retry-catch/flaky".into(),
                message: "503".into(),
                code: None,
                is_transient: true,
                should_retry: true,
                retry_after_ms: None,
                timestamp: None,
            })
            .unwrap();
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, EngineAction::ReleaseSlot { lease_id: 100, .. }))
        );
        let timer1 = actions
            .iter()
            .find_map(|a| match a {
                EngineAction::ScheduleTimer {
                    timer_id,
                    infra: true,
                    ..
                } => Some(*timer_id),
                _ => None,
            })
            .expect("infra retry timer scheduled");

        // Fire timer -> re-requests slot -> attempt still 1 (infra retry preserved logical attempt!)
        let actions = engine
            .step(EngineEvent::RetryTimerFired {
                timer_id: timer1,
                timestamp: None,
            })
            .unwrap();
        let req2 = match &actions[0] {
            EngineAction::RequestSlot { request_id, .. } => *request_id,
            other => panic!("expected RequestSlot, got {other:?}"),
        };
        let actions = engine
            .step(EngineEvent::SlotGranted {
                request_id: req2,
                lease_id: 101,
            })
            .unwrap();
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, EngineAction::RunTask { attempt: 1, .. }))
        );

        // Logical failure with should_retry=false -> exhausts immediately, releases slot, triggers EvalCatch!
        let actions = engine
            .step(EngineEvent::TaskFailed {
                execution_path: "retry-catch/flaky".into(),
                message: "bad-input".into(),
                code: None,
                is_transient: false,
                should_retry: false,
                retry_after_ms: None,
                timestamp: None,
            })
            .unwrap();
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, EngineAction::ReleaseSlot { lease_id: 101, .. }))
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, EngineAction::EvalCatch { .. }))
        );

        // Catch completes with fallback value -> graph finishes Completed!
        let actions = engine
            .step(EngineEvent::CatchCompleted {
                execution_path: "retry-catch/flaky".into(),
                nodes: vec![],
                output: Some(json!("recovered")),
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
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn fail_fast_cancels_in_flight_control_nodes_and_schedules_downstream_without_deadlock() {
        use crate::types::{BranchNodeDef, ExpandNodeDef};

        // Graph has:
        // - `boom` (task that fails)
        // - `in-flight-branch` (Branch) -> `after-branch-ok` (AllSucceeded), `after-branch-always` (Always)
        // - `in-flight-run-when` (Task with custom run_when predicate) -> `after-rw-ok` (AllSucceeded), `after-rw-always` (Always)
        // - `in-flight-expand` (Expand with discover) -> `after-exp-ok` (AllSucceeded), `after-exp-always` (Always)
        let def = GraphDefinition {
            id: "ff-ctrl".into(),
            description: None,
            nodes: vec![
                simple_task("boom", &[], 1.0),
                NodeDef::Branch(BranchNodeDef {
                    id: "in-flight-branch".into(),
                    depends_on: vec![],
                    weight: 1.0,
                    run_when: RunCondition::AllSucceeded,
                    has_run_when_predicate: false,
                    has_catch: false,
                    on_failure: None,
                    cases: IndexMap::from([("a".into(), vec![simple_task("c", &[], 1.0)])]),
                }),
                simple_task("after-branch-ok", &["in-flight-branch"], 1.0),
                NodeDef::Task(TaskNodeDef {
                    id: "after-branch-always".into(),
                    depends_on: vec!["in-flight-branch".into()],
                    weight: 1.0,
                    run_when: RunCondition::Always,
                    has_run_when_predicate: false,
                    has_catch: false,
                    lane: DEFAULT_LANE.into(),
                    slots: 1,
                    timeout_ms: None,
                    retry: None,
                }),
                NodeDef::Task(TaskNodeDef {
                    id: "in-flight-run-when".into(),
                    depends_on: vec![],
                    weight: 1.0,
                    run_when: RunCondition::AllSucceeded,
                    has_run_when_predicate: true,
                    has_catch: false,
                    lane: DEFAULT_LANE.into(),
                    slots: 1,
                    timeout_ms: None,
                    retry: None,
                }),
                simple_task("after-rw-ok", &["in-flight-run-when"], 1.0),
                NodeDef::Task(TaskNodeDef {
                    id: "after-rw-always".into(),
                    depends_on: vec!["in-flight-run-when".into()],
                    weight: 1.0,
                    run_when: RunCondition::Always,
                    has_run_when_predicate: false,
                    has_catch: false,
                    lane: DEFAULT_LANE.into(),
                    slots: 1,
                    timeout_ms: None,
                    retry: None,
                }),
                NodeDef::Expand(ExpandNodeDef {
                    id: "in-flight-expand".into(),
                    depends_on: vec![],
                    weight: 1.0,
                    run_when: RunCondition::AllSucceeded,
                    has_run_when_predicate: false,
                    has_catch: false,
                    on_failure: None,
                    has_discover: true,
                }),
                simple_task("after-exp-ok", &["in-flight-expand"], 1.0),
                NodeDef::Task(TaskNodeDef {
                    id: "after-exp-always".into(),
                    depends_on: vec!["in-flight-expand".into()],
                    weight: 1.0,
                    run_when: RunCondition::Always,
                    has_run_when_predicate: false,
                    has_catch: false,
                    lane: DEFAULT_LANE.into(),
                    slots: 1,
                    timeout_ms: None,
                    retry: None,
                }),
            ],
        };

        let mut engine = RunEngine::new(def, EngineOptions::default()).unwrap();
        let actions = engine.step(EngineEvent::Start { timestamp: None }).unwrap();

        // Confirm all three non-task nodes entered in-flight evaluation and boom requested a slot
        assert!(actions.iter().any(|a| matches!(
            a,
            EngineAction::EvalBranch { execution_path, .. } if execution_path == "ff-ctrl/in-flight-branch"
        )));
        assert!(actions.iter().any(|a| matches!(
            a,
            EngineAction::EvalRunWhen { execution_path, .. } if execution_path == "ff-ctrl/in-flight-run-when"
        )));
        assert!(actions.iter().any(|a| matches!(
            a,
            EngineAction::EvalExpandDiscover { execution_path, .. } if execution_path == "ff-ctrl/in-flight-expand"
        )));
        let boom_req = actions
            .iter()
            .find_map(|a| match a {
                EngineAction::RequestSlot {
                    request_id,
                    execution_path,
                    ..
                } if execution_path == "ff-ctrl/boom" => Some(*request_id),
                _ => None,
            })
            .expect("boom requested slot");

        // Grant boom's slot and fail it -> triggers scope fail-fast!
        engine
            .step(EngineEvent::SlotGranted {
                request_id: boom_req,
                lease_id: 1,
            })
            .unwrap();
        let fail_actions = engine
            .step(EngineEvent::TaskFailed {
                execution_path: "ff-ctrl/boom".into(),
                message: "boom".into(),
                code: None,
                is_transient: false,
                should_retry: false,
                retry_after_ms: None,
                timestamp: None,
            })
            .unwrap();

        // CancelNode MUST be emitted for ALL THREE in-flight non-task nodes (including AwaitingRunWhen!)
        let cancelled_paths: HashSet<String> = fail_actions
            .iter()
            .filter_map(|a| match a {
                EngineAction::CancelNode { execution_path, .. } => Some(execution_path.clone()),
                _ => None,
            })
            .collect();
        assert!(cancelled_paths.contains("ff-ctrl/in-flight-branch"));
        assert!(cancelled_paths.contains("ff-ctrl/in-flight-run-when"));
        assert!(cancelled_paths.contains("ff-ctrl/in-flight-expand"));

        // Now resolve each cancelled in-flight control callback and verify each immediately
        // schedules its downstream `Always` cleanup task and skips its `AllSucceeded` downstream!
        let mut next_lease = 10u64;
        let mut complete_cleanup =
            |engine: &mut RunEngine, actions: Vec<EngineAction>, path: &str| {
                let req = actions
                    .iter()
                    .find_map(|a| match a {
                        EngineAction::RequestSlot {
                            request_id,
                            execution_path,
                            ..
                        } if execution_path == path => Some(*request_id),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("expected RequestSlot for {path}, got {actions:?}"));
                let lid = next_lease;
                next_lease += 1;
                engine
                    .step(EngineEvent::SlotGranted {
                        request_id: req,
                        lease_id: lid,
                    })
                    .unwrap();
                engine
                    .step(EngineEvent::TaskCompleted {
                        execution_path: path.into(),
                        output: Some(json!("cleaned")),
                        timestamp: None,
                    })
                    .unwrap()
            };

        let a1 = engine
            .step(EngineEvent::BranchSelected {
                execution_path: "ff-ctrl/in-flight-branch".into(),
                selected_case: Some("a".into()),
                timestamp: None,
            })
            .unwrap();
        assert_eq!(
            engine.status_at("ff-ctrl/after-branch-ok"),
            Some(NodeStatus::Skipped)
        );
        complete_cleanup(&mut engine, a1, "ff-ctrl/after-branch-always");

        let a2 = engine
            .step(EngineEvent::RunWhenEvaluated {
                execution_path: "ff-ctrl/in-flight-run-when".into(),
                should_run: true,
                timestamp: None,
            })
            .unwrap();
        assert_eq!(
            engine.status_at("ff-ctrl/after-rw-ok"),
            Some(NodeStatus::Skipped)
        );
        complete_cleanup(&mut engine, a2, "ff-ctrl/after-rw-always");

        let a3 = engine
            .step(EngineEvent::ExpandDiscovered {
                execution_path: "ff-ctrl/in-flight-expand".into(),
                manifest: json!(["x"]),
                timestamp: None,
            })
            .unwrap();
        assert_eq!(
            engine.status_at("ff-ctrl/after-exp-ok"),
            Some(NodeStatus::Skipped)
        );
        let final_actions = complete_cleanup(&mut engine, a3, "ff-ctrl/after-exp-always");

        assert!(engine.is_finished());
        assert!(final_actions.iter().any(|a| matches!(
            a,
            EngineAction::Finished {
                status: GraphRunStatus::Failed,
                ..
            }
        )));
        assert_eq!(
            engine.status_at("ff-ctrl/after-branch-always"),
            Some(NodeStatus::Completed)
        );
        assert_eq!(
            engine.status_at("ff-ctrl/after-rw-always"),
            Some(NodeStatus::Completed)
        );
        assert_eq!(
            engine.status_at("ff-ctrl/after-exp-always"),
            Some(NodeStatus::Completed)
        );
    }

    #[test]
    fn invalid_json_in_task_and_catch_releases_slot_and_fails_cleanly() {
        let def = GraphDefinition {
            id: "invalid-json".into(),
            description: None,
            nodes: vec![NodeDef::Task(TaskNodeDef {
                id: "bad-out".into(),
                depends_on: vec![],
                weight: 1.0,
                run_when: RunCondition::AllSucceeded,
                has_run_when_predicate: false,
                has_catch: true,
                lane: DEFAULT_LANE.into(),
                slots: 1,
                timeout_ms: None,
                retry: None,
            })],
        };
        let mut engine = RunEngine::new(def, EngineOptions::default()).unwrap();
        let actions = engine.step(EngineEvent::Start { timestamp: None }).unwrap();
        let req_id = actions
            .iter()
            .find_map(|a| match a {
                EngineAction::RequestSlot { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .unwrap();
        engine
            .step(EngineEvent::SlotGranted {
                request_id: req_id,
                lease_id: 77,
            })
            .unwrap();

        // Task returns invalid JSON containing "__proto__"
        let actions = engine
            .step(EngineEvent::TaskCompleted {
                execution_path: "invalid-json/bad-out".into(),
                output: Some(json!({ "__proto__": 1 })),
                timestamp: None,
            })
            .unwrap();
        // Lease 77 MUST be released immediately and EvalCatch triggered cleanly!
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, EngineAction::ReleaseSlot { lease_id: 77, .. }))
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, EngineAction::EvalCatch { .. }))
        );
        assert!(!engine.is_finished());

        // Catch also returns invalid JSON containing "__proto__" -> fails cleanly and finishes!
        let actions = engine
            .step(EngineEvent::CatchCompleted {
                execution_path: "invalid-json/bad-out".into(),
                nodes: vec![],
                output: Some(json!({ "__proto__": 2 })),
                timestamp: None,
            })
            .unwrap();
        assert!(engine.is_finished());
        assert!(actions.iter().any(|a| matches!(
            a,
            EngineAction::Finished {
                status: GraphRunStatus::Failed,
                ..
            }
        )));
        assert_eq!(
            engine.first_error().map(|e| e.code.as_str()),
            Some("GRAPH_INVALID_SEGMENT")
        );
    }

    #[test]
    fn zero_max_iterations_loop_marks_skipped_and_static_children_validate_upfront() {
        use crate::types::BranchNodeDef;

        // 1. Loop with max_iterations == 0 -> skipped: true
        let loop_def = GraphDefinition {
            id: "zero-loop".into(),
            description: None,
            nodes: vec![NodeDef::Loop(LoopNodeDef {
                id: "lp".into(),
                depends_on: vec![],
                weight: 1.0,
                run_when: RunCondition::AllSucceeded,
                has_run_when_predicate: false,
                has_catch: false,
                on_failure: None,
                max_iterations: 0,
                has_while: false,
                has_until: false,
                require_convergence: false,
                body: LoopBodyDef::Static { nodes: vec![] },
            })],
        };
        let mut engine = RunEngine::new(loop_def, EngineOptions::default()).unwrap();
        engine.step(EngineEvent::Start { timestamp: None }).unwrap();
        assert!(engine.is_finished());
        let out = engine
            .snapshot()
            .outputs
            .get("zero-loop/lp")
            .cloned()
            .unwrap();
        assert_eq!(out["iterations"], json!(0));
        assert_eq!(out["exhausted"], json!(true));
        assert_eq!(out["skipped"], json!(true));

        // 2. Invalid child inside static branch case rejected upfront in RunEngine::new
        let bad_branch = GraphDefinition {
            id: "bad-branch".into(),
            description: None,
            nodes: vec![NodeDef::Branch(BranchNodeDef {
                id: "br".into(),
                depends_on: vec![],
                weight: 1.0,
                run_when: RunCondition::AllSucceeded,
                has_run_when_predicate: false,
                has_catch: false,
                on_failure: None,
                cases: IndexMap::from([(
                    "a".into(),
                    vec![NodeDef::Task(TaskNodeDef {
                        id: "bad".into(),
                        depends_on: vec![],
                        weight: 1.0,
                        run_when: RunCondition::AllSucceeded,
                        has_run_when_predicate: false,
                        has_catch: false,
                        lane: DEFAULT_LANE.into(),
                        slots: 0,
                        timeout_ms: None,
                        retry: None,
                    })],
                )]),
            })],
        };
        assert_eq!(
            RunEngine::new(bad_branch, EngineOptions::default())
                .unwrap_err()
                .code(),
            "GRAPH_INVALID_SLOTS"
        );

        // 3. Cycle inside static loop body rejected upfront in RunEngine::new
        let bad_loop = GraphDefinition {
            id: "bad-loop".into(),
            description: None,
            nodes: vec![NodeDef::Loop(LoopNodeDef {
                id: "lp".into(),
                depends_on: vec![],
                weight: 1.0,
                run_when: RunCondition::AllSucceeded,
                has_run_when_predicate: false,
                has_catch: false,
                on_failure: None,
                max_iterations: 2,
                has_while: false,
                has_until: false,
                require_convergence: false,
                body: LoopBodyDef::Static {
                    nodes: vec![simple_task("a", &["b"], 1.0), simple_task("b", &["a"], 1.0)],
                },
            })],
        };
        assert_eq!(
            RunEngine::new(bad_loop, EngineOptions::default())
                .unwrap_err()
                .code(),
            "GRAPH_CYCLE"
        );
    }
}
