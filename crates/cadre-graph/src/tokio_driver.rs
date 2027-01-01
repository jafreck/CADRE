//! Ergonomic Tokio async `Scheduler` driver wrapping [`LanePool`] and [`RunEngine`].
//!
//! Only compiled when the optional `tokio` feature is enabled. The core crate
//! remains 100% sans-I/O with zero async runtime dependencies by default.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use crate::checkpoint::GraphCheckpoint;
use crate::engine::{
    EngineAction, EngineEvent, EngineOptions, GraphEvent, LoopConditionKind, RunEngine,
};
use crate::error::{FailureDetail, GraphError, GraphResult};
use crate::lane_pool::{
    DEFAULT_LANE, LanePool, LanePoolConfig, LaneStats, LeaseId, SlotLease, SlotPriority,
    SlotRequest, WaiterId,
};
use crate::retry::RetryPolicy;
use crate::types::{
    BranchNodeDef, ExpandNodeDef, FailurePolicy, GraphDefinition, GraphRunStatus, LoopBodyDef,
    LoopNodeDef, NodeDef, NodeStatus, RunCondition, TaskNodeDef,
};

/// Boxed future alias for async graph callbacks.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Type-erased native task output stored on the host without forcing JSON serialization.
pub type AnyOutput = Arc<dyn Any + Send + Sync>;

/// Lightweight cooperative cancellation token backed by `tokio::sync::watch`.
#[derive(Debug, Clone)]
pub struct CancellationToken {
    tx: Arc<watch::Sender<Option<String>>>,
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationToken {
    /// Create a fresh uncancelled token.
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(None);
        Self { tx: Arc::new(tx) }
    }

    /// Trigger cancellation with an optional diagnostic reason (idempotent).
    pub fn cancel(&self, reason: impl Into<String>) {
        let msg = reason.into();
        self.tx.send_if_modified(|current| {
            if current.is_some() {
                false
            } else {
                *current = Some(msg);
                true
            }
        });
    }

    /// Whether cancellation has been triggered.
    pub fn is_cancelled(&self) -> bool {
        self.tx.borrow().is_some()
    }

    /// Cancellation reason if cancelled.
    pub fn reason(&self) -> Option<String> {
        self.tx.borrow().clone()
    }

    /// Wait until this token is cancelled, returning the cancellation reason.
    pub async fn cancelled(&self) -> String {
        let mut rx = self.tx.subscribe();
        loop {
            if let Some(reason) = rx.borrow().clone() {
                return reason;
            }
            if rx.changed().await.is_err() {
                return "cancelled".to_owned();
            }
        }
    }
}

/// Phantom-typed node reference enabling type-safe `ctx.output(&ref)` lookups.
#[derive(Debug)]
pub struct NodeRef<T = Value> {
    id: String,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Clone for NodeRef<T> {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            _marker: PhantomData,
        }
    }
}

impl<T> NodeRef<T> {
    /// Create a typed reference to a node ID.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            _marker: PhantomData,
        }
    }

    /// Referenced node identifier.
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Error returned by a host task or control callback, carrying optional retry hints.
#[derive(Debug, Clone)]
pub struct TaskError {
    /// Diagnostic error message.
    pub message: String,
    /// Stable error code (defaults to `"GRAPH_NODE_FAILED"`).
    pub code: Option<String>,
    /// Whether this failure should consume the independent `max_infra_retries` budget.
    pub is_transient: bool,
    /// Whether logical retry is allowed (defaults to `true`).
    pub should_retry: bool,
    /// Optional server-hinted backoff delay in milliseconds.
    pub retry_after_ms: Option<u64>,
}

impl TaskError {
    /// Create a standard logical task failure.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            is_transient: false,
            should_retry: true,
            retry_after_ms: None,
        }
    }

    /// Create a transient/infrastructure failure (consumes `max_infra_retries`).
    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            is_transient: true,
            should_retry: true,
            retry_after_ms: None,
        }
    }

    /// Attach a `retry_after_ms` hint.
    #[must_use]
    pub const fn with_retry_after_ms(mut self, ms: u64) -> Self {
        self.retry_after_ms = Some(ms);
        self
    }

    /// Prevent logical retries for this error.
    #[must_use]
    pub const fn non_retryable(mut self) -> Self {
        self.should_retry = false;
        self
    }
}

impl From<GraphError> for TaskError {
    fn from(err: GraphError) -> Self {
        Self {
            message: err.to_string(),
            code: Some(err.code().to_owned()),
            is_transient: false,
            should_retry: false,
            retry_after_ms: None,
        }
    }
}

impl From<String> for TaskError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for TaskError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

/// Output produced by a Rust task handler: carries both the native typed Rust value
/// and an optional JSON representation for checkpoint persistence.
#[derive(Debug, Clone)]
pub struct TaskOutput {
    /// Native type-erased Rust value stored in-process for `ctx.output()`.
    pub value: AnyOutput,
    /// Optional finite JSON representation persisted into `GraphCheckpoint.outputs`.
    pub checkpoint_json: Option<Value>,
}

impl TaskOutput {
    /// Create a JSON-checkpointable output from a `serde_json::Value`.
    pub fn json(value: Value) -> Self {
        Self {
            value: Arc::new(value.clone()),
            checkpoint_json: Some(value),
        }
    }

    /// Create an arbitrary in-memory Rust output without forcing JSON serialization.
    pub fn native<T: Send + Sync + 'static>(value: T) -> Self {
        Self {
            value: Arc::new(value),
            checkpoint_json: None,
        }
    }

    /// Create an output carrying both a native typed value and a JSON checkpoint representation.
    pub fn with_json<T: Send + Sync + 'static>(value: T, json_val: Value) -> Self {
        Self {
            value: Arc::new(value),
            checkpoint_json: Some(json_val),
        }
    }
}

/// Wrapper for returning arbitrary non-JSON native Rust values from `task()`
/// while preserving `T` in `NodeRef<T>` and `ctx.output(&ref)`.
#[derive(Debug, Clone)]
pub struct NativeOutput<T>(pub T);

/// Trait converting a task return value into a [`TaskOutput`] while preserving
/// the typed `Output` carried by [`NodeRef<Output>`].
pub trait IntoTaskOutput {
    /// Concrete Rust type retrievable via `ctx.output(&node_ref)`.
    type Output: Send + Sync + 'static;

    /// Convert into a type-erased [`TaskOutput`].
    fn into_task_output(self) -> TaskOutput;
}

impl IntoTaskOutput for Value {
    type Output = Value;

    fn into_task_output(self) -> TaskOutput {
        TaskOutput::json(self)
    }
}

impl<T: Send + Sync + 'static> IntoTaskOutput for NativeOutput<T> {
    type Output = T;

    fn into_task_output(self) -> TaskOutput {
        TaskOutput::native(self.0)
    }
}

impl IntoTaskOutput for TaskOutput {
    type Output = Value;

    fn into_task_output(self) -> TaskOutput {
        self
    }
}

/// Read-only + metadata/flush execution context passed to task and control callbacks.
#[derive(Clone)]
pub struct TaskContext {
    graph_id: String,
    node_id: String,
    execution_path: String,
    scope_path: Vec<String>,
    attempt: u32,
    cancel: CancellationToken,
    state: Arc<Mutex<RunSharedView>>,
    event_tx: mpsc::UnboundedSender<DriverMsg>,
}

impl std::fmt::Debug for TaskContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskContext")
            .field("graph_id", &self.graph_id)
            .field("node_id", &self.node_id)
            .field("execution_path", &self.execution_path)
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

impl TaskContext {
    /// Graph identifier.
    pub fn graph_id(&self) -> &str {
        &self.graph_id
    }

    /// Local node identifier.
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// Full slash-delimited execution path.
    pub fn execution_path(&self) -> &str {
        &self.execution_path
    }

    /// 1-based logical attempt number.
    pub const fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Node-scoped cooperative cancellation token.
    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Look up a typed output lexically using a [`NodeRef<T>`].
    pub fn output<T: Clone + Send + Sync + 'static>(&self, node: &NodeRef<T>) -> Option<T> {
        self.output_by_id::<T>(node.id())
    }

    /// Look up a typed output lexically by node ID string.
    pub fn output_by_id<T: Clone + Send + Sync + 'static>(&self, id: &str) -> Option<T> {
        let guard = self.state.lock().expect("run view mutex poisoned");
        let path = resolve_lexical_with(&self.scope_path, id, |p| guard.outputs.contains_key(p))?;
        guard
            .outputs
            .get(&path)
            .and_then(|v| v.downcast_ref::<T>())
            .cloned()
    }

    /// Look up a typed output by exact execution path.
    pub fn output_at<T: Clone + Send + Sync + 'static>(&self, execution_path: &str) -> Option<T> {
        let guard = self.state.lock().expect("run view mutex poisoned");
        guard
            .outputs
            .get(execution_path)
            .and_then(|v| v.downcast_ref::<T>())
            .cloned()
    }

    /// Look up a node's lifecycle status lexically.
    pub fn status(&self, id: &str) -> Option<NodeStatus> {
        let guard = self.state.lock().expect("run view mutex poisoned");
        let path = resolve_lexical_with(&self.scope_path, id, |p| {
            guard.statuses.contains_key(p) || guard.outputs.contains_key(p)
        })?;
        guard.statuses.get(&path).copied()
    }

    /// Look up a node's error detail lexically.
    pub fn error(&self, id: &str) -> Option<FailureDetail> {
        let guard = self.state.lock().expect("run view mutex poisoned");
        let path = resolve_lexical_with(&self.scope_path, id, |p| guard.errors.contains_key(p))?;
        guard.errors.get(&path).cloned()
    }

    /// Read a consumer-owned checkpoint metadata value.
    pub fn get_metadata(&self, key: &str) -> Option<Value> {
        let guard = self.state.lock().expect("run view mutex poisoned");
        guard.metadata.get(key).cloned()
    }

    /// Mutate consumer-owned checkpoint metadata.
    pub fn set_metadata(&self, key: impl Into<String>, value: Value) {
        let key = key.into();
        {
            let mut guard = self.state.lock().expect("run view mutex poisoned");
            guard.metadata.insert(key.clone(), value.clone());
        }
        let _ = self
            .event_tx
            .send(DriverMsg::Engine(EngineEvent::CheckpointMetadataUpdated {
                key,
                value: Some(value),
                timestamp: Some(now_iso()),
            }));
    }

    /// Persist the current checkpoint snapshot immediately.
    pub async fn flush_checkpoint(&self) -> GraphResult<()> {
        let (tx, rx) = oneshot::channel();
        let _ = self.event_tx.send(DriverMsg::Flush { reply: tx });
        rx.await
            .map_err(|_| GraphError::Cancelled("scheduler loop closed before flush".into()))?
    }
}

type TaskFn =
    Arc<dyn Fn(TaskContext) -> BoxFuture<'static, Result<TaskOutput, TaskError>> + Send + Sync>;
type RunWhenFn =
    Arc<dyn Fn(TaskContext) -> BoxFuture<'static, Result<bool, TaskError>> + Send + Sync>;
type BranchSelectFn =
    Arc<dyn Fn(TaskContext) -> BoxFuture<'static, Result<Option<String>, TaskError>> + Send + Sync>;
type LoopCondFn =
    Arc<dyn Fn(TaskContext, u32) -> BoxFuture<'static, Result<bool, TaskError>> + Send + Sync>;
type LoopBodyFn = Arc<
    dyn Fn(u32, TaskContext) -> BoxFuture<'static, Result<Vec<AsyncNode>, TaskError>> + Send + Sync,
>;
type ExpandDiscoverFn =
    Arc<dyn Fn(TaskContext) -> BoxFuture<'static, Result<Value, TaskError>> + Send + Sync>;
type ExpandBuildFn = Arc<
    dyn Fn(Option<Value>, TaskContext) -> BoxFuture<'static, Result<Vec<AsyncNode>, TaskError>>
        + Send
        + Sync,
>;
type CatchFn = Arc<
    dyn Fn(TaskContext, FailureDetail) -> BoxFuture<'static, Result<Vec<AsyncNode>, TaskError>>
        + Send
        + Sync,
>;

#[derive(Clone, Default)]
struct NodeCallbacks {
    task: Option<TaskFn>,
    run_when: Option<RunWhenFn>,
    branch_select: Option<BranchSelectFn>,
    loop_while: Option<LoopCondFn>,
    loop_until: Option<LoopCondFn>,
    loop_body: Option<LoopBodyFn>,
    expand_discover: Option<ExpandDiscoverFn>,
    expand_build: Option<ExpandBuildFn>,
    catch: Option<CatchFn>,
}

/// Composable async graph node pairing a declarative [`NodeDef`] with host callbacks.
#[derive(Clone)]
pub struct AsyncNode {
    /// Declarative node definition passed into [`RunEngine`].
    pub def: NodeDef,
    callbacks: NodeCallbacks,
    branch_children: IndexMap<String, Vec<AsyncNode>>,
    static_loop_children: Vec<AsyncNode>,
}

impl std::fmt::Debug for AsyncNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncNode")
            .field("def", &self.def)
            .finish_non_exhaustive()
    }
}

impl AsyncNode {
    /// Local node ID.
    pub fn id(&self) -> &str {
        self.def.id()
    }

    /// Add a dependency ID to this node.
    pub fn add_dep(&mut self, dep: impl Into<String>) {
        let dep = dep.into();
        let deps = match &mut self.def {
            NodeDef::Task(t) => &mut t.depends_on,
            NodeDef::Branch(b) => &mut b.depends_on,
            NodeDef::Loop(l) => &mut l.depends_on,
            NodeDef::Expand(e) => &mut e.depends_on,
        };
        if !deps.contains(&dep) {
            deps.push(dep);
        }
    }
}

/// Top-level async graph pairing a [`GraphDefinition`] with its callback tree.
#[derive(Debug, Clone)]
pub struct AsyncGraph {
    /// Declarative graph definition.
    pub def: GraphDefinition,
    nodes: Vec<AsyncNode>,
}

/// Define a top-level [`AsyncGraph`].
pub fn define_graph(id: impl Into<String>, nodes: Vec<AsyncNode>) -> AsyncGraph {
    let def = GraphDefinition {
        id: id.into(),
        description: None,
        nodes: nodes.iter().map(|n| n.def.clone()).collect(),
    };
    AsyncGraph { def, nodes }
}

/// Builder for a leaf [`NodeDef::Task`] node.
pub struct TaskBuilder<T = Value> {
    def: TaskNodeDef,
    callbacks: NodeCallbacks,
    _marker: PhantomData<fn() -> T>,
}

impl<T> std::fmt::Debug for TaskBuilder<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskBuilder")
            .field("def", &self.def)
            .finish_non_exhaustive()
    }
}

/// Create a leaf task node returning `Result<O, TaskError>` (where `O: IntoTaskOutput`).
pub fn task<F, Fut, O>(id: impl Into<String>, handler: F) -> TaskBuilder<O::Output>
where
    F: Fn(TaskContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<O, TaskError>> + Send + 'static,
    O: IntoTaskOutput + Send + Sync + 'static,
{
    let wrapped: TaskFn = Arc::new(move |ctx| {
        let fut = handler(ctx);
        Box::pin(async move { fut.await.map(IntoTaskOutput::into_task_output) })
    });
    TaskBuilder {
        def: TaskNodeDef {
            id: id.into(),
            depends_on: Vec::new(),
            weight: 1.0,
            run_when: RunCondition::AllSucceeded,
            has_run_when_predicate: false,
            has_catch: false,
            lane: DEFAULT_LANE.to_owned(),
            slots: 1,
            timeout_ms: None,
            retry: None,
        },
        callbacks: NodeCallbacks {
            task: Some(wrapped),
            ..NodeCallbacks::default()
        },
        _marker: PhantomData,
    }
}

impl<T> TaskBuilder<T> {
    /// Return a typed [`NodeRef<T>`] for this task.
    pub fn node_ref(&self) -> NodeRef<T> {
        NodeRef::new(self.def.id.clone())
    }

    /// Add upstream dependency IDs.
    #[must_use]
    pub fn depends_on<I, S>(mut self, deps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.def.depends_on = deps.into_iter().map(Into::into).collect();
        self
    }

    /// Set scheduling weight.
    #[must_use]
    pub const fn weight(mut self, weight: f64) -> Self {
        self.def.weight = weight;
        self
    }

    /// Set concurrency lane name.
    #[must_use]
    pub fn lane(mut self, lane: impl Into<String>) -> Self {
        self.def.lane = lane.into();
        self
    }

    /// Set required slot count (`>= 1`).
    #[must_use]
    pub const fn slots(mut self, slots: u32) -> Self {
        self.def.slots = slots;
        self
    }

    /// Set per-attempt timeout in milliseconds.
    #[must_use]
    pub const fn timeout_ms(mut self, ms: u64) -> Self {
        self.def.timeout_ms = Some(ms);
        self
    }

    /// Attach a [`RetryPolicy`].
    #[must_use]
    pub const fn retry(mut self, policy: RetryPolicy) -> Self {
        self.def.retry = Some(policy);
        self
    }

    /// Set declarative `run_when` condition.
    #[must_use]
    pub const fn run_when(mut self, cond: RunCondition) -> Self {
        self.def.run_when = cond;
        self
    }

    /// Attach a custom async `run_when` predicate.
    #[must_use]
    pub fn run_when_fn<F, Fut>(mut self, pred: F) -> Self
    where
        F: Fn(TaskContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<bool, TaskError>> + Send + 'static,
    {
        self.def.has_run_when_predicate = true;
        self.callbacks.run_when = Some(Arc::new(move |ctx| Box::pin(pred(ctx))));
        self
    }

    /// Attach an owner-side scheduled `catch` recovery subgraph.
    #[must_use]
    pub fn catch<F, Fut>(mut self, handler: F) -> Self
    where
        F: Fn(TaskContext, FailureDetail) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<AsyncNode>, TaskError>> + Send + 'static,
    {
        self.def.has_catch = true;
        self.callbacks.catch = Some(Arc::new(move |ctx, err| Box::pin(handler(ctx, err))));
        self
    }

    /// Finalize into an [`AsyncNode`].
    pub fn build(self) -> AsyncNode {
        AsyncNode {
            def: NodeDef::Task(self.def),
            callbacks: self.callbacks,
            branch_children: IndexMap::new(),
            static_loop_children: Vec::new(),
        }
    }
}

/// Builder for a [`NodeDef::Branch`] node.
pub struct BranchBuilder {
    def: BranchNodeDef,
    callbacks: NodeCallbacks,
    cases: IndexMap<String, Vec<AsyncNode>>,
}

impl std::fmt::Debug for BranchBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BranchBuilder")
            .field("def", &self.def)
            .finish_non_exhaustive()
    }
}

/// Create a conditional branch node.
pub fn branch<F, Fut>(
    id: impl Into<String>,
    select: F,
    cases: IndexMap<String, Vec<AsyncNode>>,
) -> BranchBuilder
where
    F: Fn(TaskContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<String>, TaskError>> + Send + 'static,
{
    let def_cases = cases
        .iter()
        .map(|(k, nodes)| (k.clone(), nodes.iter().map(|n| n.def.clone()).collect()))
        .collect();
    BranchBuilder {
        def: BranchNodeDef {
            id: id.into(),
            depends_on: Vec::new(),
            weight: 1.0,
            run_when: RunCondition::AllSucceeded,
            has_run_when_predicate: false,
            has_catch: false,
            on_failure: None,
            cases: def_cases,
        },
        callbacks: NodeCallbacks {
            branch_select: Some(Arc::new(move |ctx| Box::pin(select(ctx)))),
            ..NodeCallbacks::default()
        },
        cases,
    }
}

impl BranchBuilder {
    /// Add upstream dependency IDs.
    #[must_use]
    pub fn depends_on<I, S>(mut self, deps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.def.depends_on = deps.into_iter().map(Into::into).collect();
        self
    }

    /// Set failure policy override for the selected branch case.
    #[must_use]
    pub const fn on_failure(mut self, policy: FailurePolicy) -> Self {
        self.def.on_failure = Some(policy);
        self
    }

    /// Attach a `catch` recovery subgraph.
    #[must_use]
    pub fn catch<F, Fut>(mut self, handler: F) -> Self
    where
        F: Fn(TaskContext, FailureDetail) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<AsyncNode>, TaskError>> + Send + 'static,
    {
        self.def.has_catch = true;
        self.callbacks.catch = Some(Arc::new(move |ctx, err| Box::pin(handler(ctx, err))));
        self
    }

    /// Finalize into an [`AsyncNode`].
    pub fn build(self) -> AsyncNode {
        AsyncNode {
            def: NodeDef::Branch(self.def),
            callbacks: self.callbacks,
            branch_children: self.cases,
            static_loop_children: Vec::new(),
        }
    }
}

/// Builder for a [`NodeDef::Loop`] node.
pub struct LoopBuilder {
    def: LoopNodeDef,
    callbacks: NodeCallbacks,
    static_children: Vec<AsyncNode>,
}

impl std::fmt::Debug for LoopBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopBuilder")
            .field("def", &self.def)
            .finish_non_exhaustive()
    }
}

/// Create a bounded loop node with a static body.
pub fn loop_node(id: impl Into<String>, max_iterations: u32, body: Vec<AsyncNode>) -> LoopBuilder {
    let body_defs = body.iter().map(|n| n.def.clone()).collect();
    LoopBuilder {
        def: LoopNodeDef {
            id: id.into(),
            depends_on: Vec::new(),
            weight: 1.0,
            run_when: RunCondition::AllSucceeded,
            has_run_when_predicate: false,
            has_catch: false,
            on_failure: None,
            max_iterations,
            has_while: false,
            has_until: false,
            require_convergence: false,
            body: LoopBodyDef::Static { nodes: body_defs },
        },
        callbacks: NodeCallbacks::default(),
        static_children: body,
    }
}

/// Create a bounded loop node with a dynamic per-iteration body factory.
pub fn loop_dynamic<F, Fut>(id: impl Into<String>, max_iterations: u32, body: F) -> LoopBuilder
where
    F: Fn(u32, TaskContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<AsyncNode>, TaskError>> + Send + 'static,
{
    LoopBuilder {
        def: LoopNodeDef {
            id: id.into(),
            depends_on: Vec::new(),
            weight: 1.0,
            run_when: RunCondition::AllSucceeded,
            has_run_when_predicate: false,
            has_catch: false,
            on_failure: None,
            max_iterations,
            has_while: false,
            has_until: false,
            require_convergence: false,
            body: LoopBodyDef::Dynamic,
        },
        callbacks: NodeCallbacks {
            loop_body: Some(Arc::new(move |iter, ctx| Box::pin(body(iter, ctx)))),
            ..NodeCallbacks::default()
        },
        static_children: Vec::new(),
    }
}

impl LoopBuilder {
    /// Add upstream dependency IDs.
    #[must_use]
    pub fn depends_on<I, S>(mut self, deps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.def.depends_on = deps.into_iter().map(Into::into).collect();
        self
    }

    /// Set scheduling weight.
    #[must_use]
    pub const fn weight(mut self, weight: f64) -> Self {
        self.def.weight = weight;
        self
    }

    /// Set pre-iteration `while` condition.
    #[must_use]
    pub fn while_cond<F, Fut>(mut self, cond: F) -> Self
    where
        F: Fn(TaskContext, u32) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<bool, TaskError>> + Send + 'static,
    {
        self.def.has_while = true;
        self.callbacks.loop_while = Some(Arc::new(move |ctx, iter| Box::pin(cond(ctx, iter))));
        self
    }

    /// Set post-iteration `until` condition.
    #[must_use]
    pub fn until_cond<F, Fut>(mut self, cond: F) -> Self
    where
        F: Fn(TaskContext, u32) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<bool, TaskError>> + Send + 'static,
    {
        self.def.has_until = true;
        self.callbacks.loop_until = Some(Arc::new(move |ctx, iter| Box::pin(cond(ctx, iter))));
        self
    }

    /// Fail with `GRAPH_CONVERGENCE_FAILED` if `max_iterations` is exhausted without convergence.
    #[must_use]
    pub const fn require_convergence(mut self, require: bool) -> Self {
        self.def.require_convergence = require;
        self
    }

    /// Set failure policy override for each iteration scope.
    #[must_use]
    pub const fn on_failure(mut self, policy: FailurePolicy) -> Self {
        self.def.on_failure = Some(policy);
        self
    }

    /// Attach a `catch` recovery subgraph.
    #[must_use]
    pub fn catch<F, Fut>(mut self, handler: F) -> Self
    where
        F: Fn(TaskContext, FailureDetail) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<AsyncNode>, TaskError>> + Send + 'static,
    {
        self.def.has_catch = true;
        self.callbacks.catch = Some(Arc::new(move |ctx, err| Box::pin(handler(ctx, err))));
        self
    }

    /// Finalize into an [`AsyncNode`].
    pub fn build(self) -> AsyncNode {
        AsyncNode {
            def: NodeDef::Loop(self.def),
            callbacks: self.callbacks,
            branch_children: IndexMap::new(),
            static_loop_children: self.static_children,
        }
    }
}

/// Builder for a unified [`NodeDef::Expand`] node.
pub struct ExpandBuilder {
    def: ExpandNodeDef,
    callbacks: NodeCallbacks,
}

impl std::fmt::Debug for ExpandBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExpandBuilder")
            .field("def", &self.def)
            .finish_non_exhaustive()
    }
}

/// Create a unified `expand` node with `build(manifest, ctx)` (and optional `.discover(ctx)`).
pub fn expand<F, Fut>(id: impl Into<String>, build: F) -> ExpandBuilder
where
    F: Fn(Option<Value>, TaskContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<AsyncNode>, TaskError>> + Send + 'static,
{
    ExpandBuilder {
        def: ExpandNodeDef {
            id: id.into(),
            depends_on: Vec::new(),
            weight: 1.0,
            run_when: RunCondition::AllSucceeded,
            has_run_when_predicate: false,
            has_catch: false,
            on_failure: None,
            has_discover: false,
        },
        callbacks: NodeCallbacks {
            expand_build: Some(Arc::new(move |manifest, ctx| {
                Box::pin(build(manifest, ctx))
            })),
            ..NodeCallbacks::default()
        },
    }
}

impl ExpandBuilder {
    /// Add upstream dependency IDs.
    #[must_use]
    pub fn depends_on<I, S>(mut self, deps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.def.depends_on = deps.into_iter().map(Into::into).collect();
        self
    }

    /// Attach a `discover(ctx) -> Value` step persisted in the checkpoint before `build()`.
    #[must_use]
    pub fn discover<F, Fut>(mut self, discover: F) -> Self
    where
        F: Fn(TaskContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, TaskError>> + Send + 'static,
    {
        self.def.has_discover = true;
        self.callbacks.expand_discover = Some(Arc::new(move |ctx| Box::pin(discover(ctx))));
        self
    }

    /// Set declarative `run_when` condition.
    #[must_use]
    pub const fn run_when(mut self, cond: RunCondition) -> Self {
        self.def.run_when = cond;
        self
    }

    /// Set failure policy override for expanded children.
    #[must_use]
    pub const fn on_failure(mut self, policy: FailurePolicy) -> Self {
        self.def.on_failure = Some(policy);
        self
    }

    /// Attach a `catch` recovery subgraph.
    #[must_use]
    pub fn catch<F, Fut>(mut self, handler: F) -> Self
    where
        F: Fn(TaskContext, FailureDetail) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<AsyncNode>, TaskError>> + Send + 'static,
    {
        self.def.has_catch = true;
        self.callbacks.catch = Some(Arc::new(move |ctx, err| Box::pin(handler(ctx, err))));
        self
    }

    /// Finalize into an [`AsyncNode`].
    pub fn build(self) -> AsyncNode {
        AsyncNode {
            def: NodeDef::Expand(self.def),
            callbacks: self.callbacks,
            branch_children: IndexMap::new(),
            static_loop_children: Vec::new(),
        }
    }
}

/// Pure combinator: wire sequential `depends_on` edges across a slice of nodes.
pub fn chain(mut nodes: Vec<AsyncNode>) -> Vec<AsyncNode> {
    for i in 1..nodes.len() {
        let prev_id = nodes[i - 1].id().to_owned();
        nodes[i].add_dep(prev_id);
    }
    nodes
}

/// Pure combinator: build an `expand` node mapping dynamically supplied items to child nodes.
pub fn for_each<T, FI, FutI, FB>(id: impl Into<String>, items: FI, build: FB) -> ExpandBuilder
where
    T: Send + Sync + 'static,
    FI: Fn(TaskContext) -> FutI + Send + Sync + 'static,
    FutI: Future<Output = Result<Vec<T>, TaskError>> + Send + 'static,
    FB: Fn(T, usize, &TaskContext) -> AsyncNode + Send + Sync + 'static,
{
    let items = Arc::new(items);
    let build = Arc::new(build);
    expand(id, move |_manifest, ctx| {
        let items = Arc::clone(&items);
        let build = Arc::clone(&build);
        async move {
            let list = items(ctx.clone()).await?;
            Ok(list
                .into_iter()
                .enumerate()
                .map(|(idx, item)| build(item, idx, &ctx))
                .collect())
        }
    })
}

/// Async persistence adapter for [`GraphCheckpoint`] snapshots.
pub trait CheckpointStore: Send + Sync {
    /// Load the latest persisted checkpoint for `graph_id`, if any.
    fn load(&self, graph_id: &str) -> BoxFuture<'_, GraphResult<Option<GraphCheckpoint>>>;
    /// Save an updated checkpoint snapshot.
    fn save(&self, snapshot: GraphCheckpoint) -> BoxFuture<'_, GraphResult<()>>;
}

/// In-memory [`CheckpointStore`] useful for testing and ephemeral workflows.
#[derive(Debug, Default, Clone)]
pub struct InMemoryCheckpointStore {
    inner: Arc<Mutex<HashMap<String, GraphCheckpoint>>>,
}

impl InMemoryCheckpointStore {
    /// Retrieve the latest stored checkpoint for `graph_id`.
    pub fn get(&self, graph_id: &str) -> Option<GraphCheckpoint> {
        self.inner
            .lock()
            .expect("checkpoint store mutex")
            .get(graph_id)
            .cloned()
    }

    /// Overwrite the stored checkpoint for `graph_id`.
    pub fn set(&self, checkpoint: GraphCheckpoint) {
        self.inner
            .lock()
            .expect("checkpoint store mutex")
            .insert(checkpoint.graph_id.clone(), checkpoint);
    }
}

impl CheckpointStore for InMemoryCheckpointStore {
    fn load(&self, graph_id: &str) -> BoxFuture<'_, GraphResult<Option<GraphCheckpoint>>> {
        let id = graph_id.to_owned();
        Box::pin(async move { Ok(self.get(&id)) })
    }

    fn save(&self, snapshot: GraphCheckpoint) -> BoxFuture<'_, GraphResult<()>> {
        Box::pin(async move {
            self.set(snapshot);
            Ok(())
        })
    }
}

/// Options for [`Scheduler::run`] and [`Scheduler::resume`].
#[derive(Default)]
pub struct GraphRunOptions {
    /// Root sibling failure policy (default: `fail-fast`).
    pub on_failure: FailurePolicy,
    /// Optional checkpoint store for automatic persistence and resume.
    pub checkpoint: Option<Arc<dyn CheckpointStore>>,
    /// Optional observer invoked for every [`GraphEvent`].
    pub on_event: Option<Arc<dyn Fn(GraphEvent) + Send + Sync>>,
    /// Optional graph-level timeout.
    pub timeout: Option<Duration>,
    /// Optional external cancellation token.
    pub cancel: Option<CancellationToken>,
}

impl std::fmt::Debug for GraphRunOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphRunOptions")
            .field("on_failure", &self.on_failure)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Final outcome of [`Scheduler::run`] or [`Scheduler::resume`].
#[derive(Debug)]
pub struct GraphRunResult {
    /// Graph identifier.
    pub graph_id: String,
    /// Terminal run status.
    pub status: GraphRunStatus,
    /// Final status of every execution path.
    pub statuses: IndexMap<String, NodeStatus>,
    /// All native outputs keyed by execution path.
    pub outputs: HashMap<String, AnyOutput>,
    /// Final checkpoint snapshot.
    pub checkpoint: GraphCheckpoint,
    /// First root-level failure, if any.
    pub error: Option<FailureDetail>,
}

impl GraphRunResult {
    /// Retrieve a typed output for a top-level [`NodeRef<T>`].
    pub fn root_output<T: Clone + Send + Sync + 'static>(&self, node: &NodeRef<T>) -> Option<T> {
        let path = format!("{}/{}", self.graph_id, node.id());
        self.output_at::<T>(&path)
    }

    /// Retrieve a typed output by exact execution path.
    pub fn output_at<T: Clone + Send + Sync + 'static>(&self, path: &str) -> Option<T> {
        self.outputs
            .get(path)
            .and_then(|v| v.downcast_ref::<T>())
            .cloned()
    }
}

struct SharedPoolState {
    pool: LanePool,
    waiters: HashMap<WaiterId, oneshot::Sender<SlotLease>>,
    external_seq: u64,
}

impl SharedPoolState {
    fn dispatch_grants(&mut self, mut granted: Vec<SlotLease>) {
        while let Some(lease) = granted.pop() {
            if let Some(tx) = self.waiters.remove(&lease.waiter_id) {
                if tx.send(lease.clone()).is_err() {
                    // Receiver was dropped concurrently; immediately release so no slot leaks!
                    let more = self.pool.release_slot(lease.lease_id);
                    granted.extend(more);
                }
            } else {
                let more = self.pool.release_slot(lease.lease_id);
                granted.extend(more);
            }
        }
    }
}

struct PendingWaiterGuard {
    shared: Arc<Mutex<SharedPoolState>>,
    waiter_id: WaiterId,
    rx: Option<oneshot::Receiver<SlotLease>>,
    armed: bool,
}

impl PendingWaiterGuard {
    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingWaiterGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut guard = self.shared.lock().expect("pool mutex poisoned");
        guard.waiters.remove(&self.waiter_id);
        let res = guard.pool.cancel_waiter(self.waiter_id);
        guard.dispatch_grants(res.granted);
        if let Some(mut rx) = self.rx.take()
            && let Ok(lease) = rx.try_recv()
        {
            let more = guard.pool.release_slot(lease.lease_id);
            guard.dispatch_grants(more);
        }
    }
}

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct RunCleanupGuard {
    shared: Arc<Mutex<SharedPoolState>>,
    runtime: RunDriverState,
    watcher_handles: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for RunCleanupGuard {
    fn drop(&mut self) {
        for handle in self.watcher_handles.drain(..) {
            handle.abort();
        }
        for (_, handle) in self.runtime.timers.drain() {
            handle.abort();
        }
        for tok in self.runtime.node_cancels.values() {
            tok.cancel("scheduler run exited");
        }
        let remaining_waiters: Vec<WaiterId> =
            self.runtime.req_to_waiter.drain().map(|(_, w)| w).collect();
        let remaining_leases: Vec<LeaseId> = self
            .runtime
            .active_leases
            .lock()
            .expect("active leases mutex")
            .drain()
            .collect();
        if !remaining_waiters.is_empty() || !remaining_leases.is_empty() {
            let mut guard = self.shared.lock().expect("pool mutex poisoned");
            for wid in remaining_waiters {
                guard.waiters.remove(&wid);
                let res = guard.pool.cancel_waiter(wid);
                guard.dispatch_grants(res.granted);
            }
            for lid in remaining_leases {
                let granted = guard.pool.release_slot(lid);
                guard.dispatch_grants(granted);
            }
        }
    }
}

/// RAII slot lease acquired via [`Scheduler::acquire_slot`].
pub struct SlotGuard {
    shared: Arc<Mutex<SharedPoolState>>,
    lease_id: Option<LeaseId>,
    lane: String,
    slots: u32,
}

impl std::fmt::Debug for SlotGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotGuard")
            .field("lease_id", &self.lease_id)
            .field("lane", &self.lane)
            .field("slots", &self.slots)
            .finish_non_exhaustive()
    }
}

impl SlotGuard {
    /// Explicitly release this slot lease (idempotent).
    pub fn release(&mut self) {
        if let Some(lid) = self.lease_id.take() {
            let mut guard = self.shared.lock().expect("pool mutex poisoned");
            let granted = guard.pool.release_slot(lid);
            guard.dispatch_grants(granted);
        }
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Shared Tokio async scheduler backed by [`LanePool`] and [`RunEngine`].
#[derive(Clone)]
pub struct Scheduler {
    shared: Arc<Mutex<SharedPoolState>>,
}

impl std::fmt::Debug for Scheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scheduler").finish_non_exhaustive()
    }
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new(LanePoolConfig::default()).expect("default config is valid")
    }
}

impl Scheduler {
    /// Create a new [`Scheduler`] with the given lane configuration.
    pub fn new(config: LanePoolConfig) -> GraphResult<Self> {
        let pool = LanePool::new(config)?;
        Ok(Self {
            shared: Arc::new(Mutex::new(SharedPoolState {
                pool,
                waiters: HashMap::new(),
                external_seq: 0,
            })),
        })
    }

    /// Return current utilization statistics for a named lane.
    pub fn lane_stats(&self, lane: &str) -> GraphResult<LaneStats> {
        self.shared
            .lock()
            .expect("pool mutex poisoned")
            .pool
            .lane_stats(lane)
    }

    /// Acquire a standalone slot lease sharing capacity with running graphs.
    pub async fn acquire_slot(
        &self,
        lane: &str,
        slots: u32,
        weight: f64,
        cancel: Option<&CancellationToken>,
    ) -> GraphResult<SlotGuard> {
        if let Some(tok) = cancel
            && tok.is_cancelled()
        {
            return Err(GraphError::Cancelled(
                tok.reason().unwrap_or_else(|| "cancelled".into()),
            ));
        }

        let (waiter_id, rx) = {
            let mut guard = self.shared.lock().expect("pool mutex poisoned");
            guard.external_seq += 1;
            let seq = guard.external_seq;
            let priority = SlotPriority::standalone(weight, seq)?;
            let req = SlotRequest {
                lane: lane.to_owned(),
                slots,
                priority,
                tag: Some(format!("__external__/slot-{seq}")),
            };
            match guard.pool.request_slot(req)? {
                crate::lane_pool::SlotRequestOutcome::Granted { lease } => {
                    return Ok(SlotGuard {
                        shared: Arc::clone(&self.shared),
                        lease_id: Some(lease.lease_id),
                        lane: lease.lane,
                        slots: lease.slots,
                    });
                }
                crate::lane_pool::SlotRequestOutcome::Queued { waiter_id } => {
                    let (tx, rx) = oneshot::channel();
                    guard.waiters.insert(waiter_id, tx);
                    (waiter_id, rx)
                }
            }
        };

        let mut pending = PendingWaiterGuard {
            shared: Arc::clone(&self.shared),
            waiter_id,
            rx: Some(rx),
            armed: true,
        };

        let lease = {
            let rx_ref = pending.rx.as_mut().expect("receiver present");
            if let Some(tok) = cancel {
                tokio::select! {
                    res = rx_ref => res.map_err(|_| GraphError::Cancelled("slot waiter dropped".into()))?,
                    reason = tok.cancelled() => {
                        return Err(GraphError::Cancelled(reason));
                    }
                }
            } else {
                rx_ref
                    .await
                    .map_err(|_| GraphError::Cancelled("slot waiter dropped".into()))?
            }
        };
        pending.disarm();

        Ok(SlotGuard {
            shared: Arc::clone(&self.shared),
            lease_id: Some(lease.lease_id),
            lane: lease.lane,
            slots: lease.slots,
        })
    }

    /// Execute an async closure while holding a slot lease from `lane`.
    pub async fn run_slot<T, F, Fut>(
        &self,
        lane: &str,
        slots: u32,
        weight: f64,
        cancel: Option<&CancellationToken>,
        work: F,
    ) -> GraphResult<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        let _guard = self.acquire_slot(lane, slots, weight, cancel).await?;
        Ok(work().await)
    }

    /// Execute an [`AsyncGraph`] (automatically loading any existing checkpoint from `options.checkpoint`).
    pub async fn run(
        &self,
        graph: AsyncGraph,
        options: GraphRunOptions,
    ) -> GraphResult<GraphRunResult> {
        let loaded = if let Some(store) = &options.checkpoint {
            store.load(&graph.def.id).await?
        } else {
            None
        };
        match loaded {
            Some(cp) => self.resume(graph, cp, options).await,
            None => self.run_internal(graph, None, options).await,
        }
    }

    /// Resume an [`AsyncGraph`] from an explicit [`GraphCheckpoint`] (validating compatibility upfront).
    pub async fn resume(
        &self,
        graph: AsyncGraph,
        checkpoint: GraphCheckpoint,
        options: GraphRunOptions,
    ) -> GraphResult<GraphRunResult> {
        self.run_internal(graph, Some(checkpoint), options).await
    }

    #[allow(clippy::too_many_lines)]
    async fn run_internal(
        &self,
        graph: AsyncGraph,
        checkpoint: Option<GraphCheckpoint>,
        options: GraphRunOptions,
    ) -> GraphResult<GraphRunResult> {
        let lane_caps = {
            let guard = self.shared.lock().expect("pool mutex poisoned");
            guard
                .pool
                .lane_names()
                .into_iter()
                .map(|name| {
                    let cap = guard.pool.lane_capacity(name).unwrap_or(None);
                    (name.to_owned(), cap)
                })
                .collect::<IndexMap<_, _>>()
        };

        let engine_opts = EngineOptions {
            on_failure: options.on_failure,
            lane_capacities: Some(lane_caps),
            started_at: now_iso(),
        };

        let mut engine = match checkpoint {
            Some(cp) => RunEngine::from_checkpoint(graph.def.clone(), engine_opts, cp)?,
            None => RunEngine::new(graph.def.clone(), engine_opts)?,
        };

        let shared_view = Arc::new(Mutex::new(RunSharedView::from_checkpoint(
            &engine.snapshot(),
        )));
        // Declared BEFORE `(tx, rx)` so on early return or future drop, `rx` drops FIRST
        // (closing the channel so any racing `wrx.await` task releases its own lease) and
        // `cleanup` drops SECOND (cancelling waiters and releasing tracked active leases).
        let mut cleanup = RunCleanupGuard {
            shared: Arc::clone(&self.shared),
            runtime: RunDriverState {
                callbacks: HashMap::new(),
                node_cancels: HashMap::new(),
                req_to_waiter: HashMap::new(),
                active_leases: Arc::new(Mutex::new(HashSet::new())),
                timers: HashMap::new(),
                branch_children: HashMap::new(),
                static_loop_children: HashMap::new(),
                registered_loop_iters: HashSet::new(),
            },
            watcher_handles: Vec::new(),
        };
        register_async_nodes(
            &mut cleanup.runtime,
            std::slice::from_ref(&graph.def.id),
            &graph.nodes,
        );

        let (tx, mut rx) = mpsc::unbounded_channel::<DriverMsg>();

        let mut final_result: Option<(
            GraphRunStatus,
            IndexMap<String, NodeStatus>,
            Option<FailureDetail>,
        )> = None;

        // Wire external cancellation and optional graph-level timeout.
        // If already cancelled at run start, step Cancel BEFORE Start so no root tasks launch.
        if let Some(cancel_tok) = &options.cancel {
            if cancel_tok.is_cancelled() {
                let reason = cancel_tok.reason().unwrap_or_else(|| "cancelled".into());
                let cancel_actions = engine.step(EngineEvent::Cancel {
                    reason,
                    timed_out: false,
                    timestamp: Some(now_iso()),
                })?;
                sync_view_from_engine(&shared_view, &engine);
                if let Some(fin) = self
                    .process_actions(
                        cancel_actions,
                        &mut cleanup.runtime,
                        &shared_view,
                        &tx,
                        &options,
                    )
                    .await?
                {
                    final_result = Some(fin);
                }
            } else {
                let tok = cancel_tok.clone();
                let tx_c = tx.clone();
                cleanup.watcher_handles.push(tokio::spawn(async move {
                    let reason = tok.cancelled().await;
                    let _ = tx_c.send(DriverMsg::Engine(EngineEvent::Cancel {
                        reason,
                        timed_out: false,
                        timestamp: Some(now_iso()),
                    }));
                }));
            }
        }
        if let Some(timeout_dur) = options.timeout {
            let tx_t = tx.clone();
            let graph_id = graph.def.id.clone();
            cleanup.watcher_handles.push(tokio::spawn(async move {
                tokio::time::sleep(timeout_dur).await;
                let _ = tx_t.send(DriverMsg::Engine(EngineEvent::Cancel {
                    reason: format!(
                        "Graph '{graph_id}' timed out after {}ms",
                        timeout_dur.as_millis()
                    ),
                    timed_out: true,
                    timestamp: Some(now_iso()),
                }));
            }));
        }

        // Kick off engine
        let initial_actions = engine.step(EngineEvent::Start {
            timestamp: Some(now_iso()),
        })?;
        sync_view_from_engine(&shared_view, &engine);
        if let Some(fin) = self
            .process_actions(
                initial_actions,
                &mut cleanup.runtime,
                &shared_view,
                &tx,
                &options,
            )
            .await?
        {
            final_result = Some(fin);
        }

        if engine.is_finished() && final_result.is_none() {
            final_result = Some((
                engine.snapshot().status,
                engine.statuses(),
                engine.first_error().cloned(),
            ));
        }

        while !engine.is_finished() {
            let Some(msg) = rx.recv().await else {
                break;
            };
            match msg {
                DriverMsg::Engine(ev) => {
                    if let EngineEvent::SlotGranted { request_id, .. } = &ev {
                        cleanup.runtime.req_to_waiter.remove(request_id);
                    }
                    // Sync native outputs/errors before stepping
                    let actions = engine.step(ev)?;
                    sync_view_from_engine(&shared_view, &engine);
                    if let Some(fin) = self
                        .process_actions(actions, &mut cleanup.runtime, &shared_view, &tx, &options)
                        .await?
                    {
                        final_result = Some(fin);
                    }
                }
                DriverMsg::TaskDone { path, output } => {
                    {
                        let mut view = shared_view.lock().expect("view mutex");
                        view.outputs.insert(path.clone(), output.value);
                    }
                    let actions = engine.step(EngineEvent::TaskCompleted {
                        execution_path: path,
                        output: output.checkpoint_json,
                        timestamp: Some(now_iso()),
                    })?;
                    sync_view_from_engine(&shared_view, &engine);
                    if let Some(fin) = self
                        .process_actions(actions, &mut cleanup.runtime, &shared_view, &tx, &options)
                        .await?
                    {
                        final_result = Some(fin);
                    }
                }
                DriverMsg::DynamicChildren {
                    parent_path,
                    scope_prefix,
                    kind,
                    nodes,
                } => {
                    register_async_nodes(&mut cleanup.runtime, &scope_prefix, &nodes);
                    let defs: Vec<NodeDef> = nodes.iter().map(|n| n.def.clone()).collect();
                    let ev = match kind {
                        DynamicChildKind::Expand => EngineEvent::ExpandBuilt {
                            execution_path: parent_path,
                            nodes: defs,
                            timestamp: Some(now_iso()),
                        },
                        DynamicChildKind::LoopBody => EngineEvent::LoopBodyBuilt {
                            execution_path: parent_path,
                            nodes: defs,
                            timestamp: Some(now_iso()),
                        },
                        DynamicChildKind::Catch => EngineEvent::CatchCompleted {
                            execution_path: parent_path,
                            nodes: defs,
                            output: None,
                            timestamp: Some(now_iso()),
                        },
                    };
                    let actions = engine.step(ev)?;
                    sync_view_from_engine(&shared_view, &engine);
                    if let Some(fin) = self
                        .process_actions(actions, &mut cleanup.runtime, &shared_view, &tx, &options)
                        .await?
                    {
                        final_result = Some(fin);
                    }
                }
                DriverMsg::Flush { reply } => {
                    let actions = engine.step(EngineEvent::FlushCheckpoint {
                        timestamp: Some(now_iso()),
                    })?;
                    let res = self
                        .process_actions(actions, &mut cleanup.runtime, &shared_view, &tx, &options)
                        .await
                        .map(|_| ());
                    let _ = reply.send(res);
                }
            }
        }

        // Explicitly close `rx` before `cleanup` runs so any racing waiter tasks release their leases
        drop(rx);
        drop(cleanup);

        let (status, statuses, error) = final_result.unwrap_or_else(|| {
            (
                engine.snapshot().status,
                engine.statuses(),
                engine.first_error().cloned(),
            )
        });

        let outputs = shared_view.lock().expect("view mutex").outputs.clone();

        if status == GraphRunStatus::Failed
            && options.on_failure == FailurePolicy::FailFast
            && let Some(err) = error
        {
            return Err(err.to_graph_error());
        }

        Ok(GraphRunResult {
            graph_id: graph.def.id,
            status,
            statuses,
            outputs,
            checkpoint: engine.snapshot(),
            error,
        })
    }

    #[allow(clippy::too_many_lines)]
    async fn process_actions(
        &self,
        actions: Vec<EngineAction>,
        runtime: &mut RunDriverState,
        shared_view: &Arc<Mutex<RunSharedView>>,
        tx: &mpsc::UnboundedSender<DriverMsg>,
        options: &GraphRunOptions,
    ) -> GraphResult<
        Option<(
            GraphRunStatus,
            IndexMap<String, NodeStatus>,
            Option<FailureDetail>,
        )>,
    > {
        let mut slot_reqs: Vec<SlotRequest> = Vec::new();
        let mut slot_req_ids: Vec<u64> = Vec::new();
        let mut releases: Vec<LeaseId> = Vec::new();
        let mut finished = None;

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
                    if let Some(&wid) = runtime.req_to_waiter.get(&request_id) {
                        let mut guard = self.shared.lock().expect("pool mutex");
                        let granted = guard.pool.update_waiter_priority(wid, &priority)?;
                        guard.dispatch_grants(granted);
                    }
                }
                EngineAction::ReleaseSlot { lease_id, .. } => {
                    releases.push(lease_id);
                }
                EngineAction::RunTask {
                    execution_path,
                    node_id,
                    scope_path,
                    attempt,
                    timeout_ms,
                } => {
                    ensure_callbacks_registered(runtime, &execution_path);
                    let cb = runtime
                        .callbacks
                        .get(&execution_path)
                        .and_then(|c| c.task.clone())
                        .ok_or_else(|| {
                            GraphError::EngineProtocol(format!(
                                "missing task callback for '{execution_path}'"
                            ))
                        })?;
                    let node_tok = runtime
                        .node_cancels
                        .entry(execution_path.clone())
                        .or_default()
                        .clone();
                    let attempt_tok = CancellationToken::new();
                    let forward_guard = if let Some(reason) = node_tok.reason() {
                        attempt_tok.cancel(reason);
                        AbortOnDrop(None)
                    } else {
                        let parent = node_tok;
                        let child = attempt_tok.clone();
                        AbortOnDrop(Some(tokio::spawn(async move {
                            let reason = parent.cancelled().await;
                            child.cancel(reason);
                        })))
                    };
                    let ctx = TaskContext {
                        graph_id: scope_path.first().cloned().unwrap_or_default(),
                        node_id: node_id.clone(),
                        execution_path: execution_path.clone(),
                        scope_path,
                        attempt,
                        cancel: attempt_tok.clone(),
                        state: Arc::clone(shared_view),
                        event_tx: tx.clone(),
                    };
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        let _forward_guard = forward_guard;
                        let res = if let Some(ms) = timeout_ms {
                            if let Ok(inner) =
                                tokio::time::timeout(Duration::from_millis(ms), cb(ctx)).await
                            {
                                inner
                            } else {
                                // Only cancel this attempt's child token so `.catch(...)` and
                                // subsequent retry attempts receive an uncancelled token.
                                attempt_tok
                                    .cancel(format!("Task '{node_id}' timed out after {ms}ms"));
                                Err(TaskError {
                                    message: format!("Task '{node_id}' timed out after {ms}ms"),
                                    code: Some("GRAPH_TIMEOUT".to_owned()),
                                    is_transient: false,
                                    should_retry: true,
                                    retry_after_ms: None,
                                })
                            }
                        } else {
                            cb(ctx).await
                        };
                        match res {
                            Ok(output) => {
                                let _ = tx_c.send(DriverMsg::TaskDone {
                                    path: execution_path,
                                    output,
                                });
                            }
                            Err(err) => {
                                let _ = tx_c.send(DriverMsg::Engine(EngineEvent::TaskFailed {
                                    execution_path,
                                    message: err.message,
                                    code: err.code,
                                    is_transient: err.is_transient,
                                    should_retry: err.should_retry,
                                    retry_after_ms: err.retry_after_ms,
                                    timestamp: Some(now_iso()),
                                }));
                            }
                        }
                    });
                }
                EngineAction::EvalRunWhen {
                    execution_path,
                    node_id,
                    scope_path,
                } => {
                    ensure_callbacks_registered(runtime, &execution_path);
                    let cb = runtime
                        .callbacks
                        .get(&execution_path)
                        .and_then(|c| c.run_when.clone())
                        .ok_or_else(|| {
                            GraphError::EngineProtocol(format!(
                                "missing run_when callback for '{execution_path}'"
                            ))
                        })?;
                    let tok = runtime
                        .node_cancels
                        .entry(execution_path.clone())
                        .or_default()
                        .clone();
                    let ctx = make_ctx(&execution_path, &node_id, scope_path, tok, shared_view, tx);
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        match cb(ctx).await {
                            Ok(should_run) => {
                                let _ =
                                    tx_c.send(DriverMsg::Engine(EngineEvent::RunWhenEvaluated {
                                        execution_path,
                                        should_run,
                                        timestamp: Some(now_iso()),
                                    }));
                            }
                            Err(err) => send_control_failure(&tx_c, execution_path, err),
                        }
                    });
                }
                EngineAction::EvalBranch {
                    execution_path,
                    node_id,
                    scope_path,
                } => {
                    ensure_callbacks_registered(runtime, &execution_path);
                    let cb = runtime
                        .callbacks
                        .get(&execution_path)
                        .and_then(|c| c.branch_select.clone())
                        .ok_or_else(|| {
                            GraphError::EngineProtocol(format!(
                                "missing branch.select callback for '{execution_path}'"
                            ))
                        })?;
                    // Pre-register static branch case children for all cases under `<path>/<case>`
                    if let Some(cases) = runtime.branch_children.get(&execution_path).cloned() {
                        let base_segs: Vec<String> =
                            execution_path.split('/').map(str::to_owned).collect();
                        for (case_key, children) in cases {
                            let mut prefix = base_segs.clone();
                            prefix.push(case_key);
                            register_async_nodes(runtime, &prefix, &children);
                        }
                    }
                    let tok = runtime
                        .node_cancels
                        .entry(execution_path.clone())
                        .or_default()
                        .clone();
                    let ctx = make_ctx(&execution_path, &node_id, scope_path, tok, shared_view, tx);
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        match cb(ctx).await {
                            Ok(selected_case) => {
                                let _ = tx_c.send(DriverMsg::Engine(EngineEvent::BranchSelected {
                                    execution_path,
                                    selected_case,
                                    timestamp: Some(now_iso()),
                                }));
                            }
                            Err(err) => send_control_failure(&tx_c, execution_path, err),
                        }
                    });
                }
                EngineAction::EvalLoopCondition {
                    execution_path,
                    node_id,
                    kind,
                    iteration,
                    scope_path,
                } => {
                    ensure_callbacks_registered(runtime, &execution_path);
                    let cb = runtime
                        .callbacks
                        .get(&execution_path)
                        .and_then(|c| match kind {
                            LoopConditionKind::While => c.loop_while.clone(),
                            LoopConditionKind::Until => c.loop_until.clone(),
                        })
                        .ok_or_else(|| {
                            GraphError::EngineProtocol(format!(
                                "missing loop condition callback for '{execution_path}'"
                            ))
                        })?;
                    let tok = runtime
                        .node_cancels
                        .entry(execution_path.clone())
                        .or_default()
                        .clone();
                    let ctx = make_ctx(&execution_path, &node_id, scope_path, tok, shared_view, tx);
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        match cb(ctx, iteration).await {
                            Ok(result) => {
                                let _ = tx_c.send(DriverMsg::Engine(
                                    EngineEvent::LoopConditionEvaluated {
                                        execution_path,
                                        result,
                                        timestamp: Some(now_iso()),
                                    },
                                ));
                            }
                            Err(err) => send_control_failure(&tx_c, execution_path, err),
                        }
                    });
                }
                EngineAction::EvalLoopBody {
                    execution_path,
                    node_id,
                    iteration,
                    scope_path,
                } => {
                    ensure_callbacks_registered(runtime, &execution_path);
                    let cb = runtime
                        .callbacks
                        .get(&execution_path)
                        .and_then(|c| c.loop_body.clone())
                        .ok_or_else(|| {
                            GraphError::EngineProtocol(format!(
                                "missing dynamic loop body callback for '{execution_path}'"
                            ))
                        })?;
                    let tok = runtime
                        .node_cancels
                        .entry(execution_path.clone())
                        .or_default()
                        .clone();
                    let ctx = make_ctx(&execution_path, &node_id, scope_path, tok, shared_view, tx);
                    let mut iter_prefix: Vec<String> =
                        execution_path.split('/').map(str::to_owned).collect();
                    iter_prefix.push(format!("iter-{}", iteration + 1));
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        match cb(iteration, ctx).await {
                            Ok(nodes) => {
                                let _ = tx_c.send(DriverMsg::DynamicChildren {
                                    parent_path: execution_path,
                                    scope_prefix: iter_prefix,
                                    kind: DynamicChildKind::LoopBody,
                                    nodes,
                                });
                            }
                            Err(err) => send_control_failure(&tx_c, execution_path, err),
                        }
                    });
                }
                EngineAction::EvalExpandDiscover {
                    execution_path,
                    node_id,
                    scope_path,
                } => {
                    ensure_callbacks_registered(runtime, &execution_path);
                    let cb = runtime
                        .callbacks
                        .get(&execution_path)
                        .and_then(|c| c.expand_discover.clone())
                        .ok_or_else(|| {
                            GraphError::EngineProtocol(format!(
                                "missing expand.discover callback for '{execution_path}'"
                            ))
                        })?;
                    let tok = runtime
                        .node_cancels
                        .entry(execution_path.clone())
                        .or_default()
                        .clone();
                    let ctx = make_ctx(&execution_path, &node_id, scope_path, tok, shared_view, tx);
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        match cb(ctx).await {
                            Ok(manifest) => {
                                let _ =
                                    tx_c.send(DriverMsg::Engine(EngineEvent::ExpandDiscovered {
                                        execution_path,
                                        manifest,
                                        timestamp: Some(now_iso()),
                                    }));
                            }
                            Err(err) => send_control_failure(&tx_c, execution_path, err),
                        }
                    });
                }
                EngineAction::EvalExpandBuild {
                    execution_path,
                    node_id,
                    scope_path,
                    manifest,
                } => {
                    ensure_callbacks_registered(runtime, &execution_path);
                    let cb = runtime
                        .callbacks
                        .get(&execution_path)
                        .and_then(|c| c.expand_build.clone())
                        .ok_or_else(|| {
                            GraphError::EngineProtocol(format!(
                                "missing expand.build callback for '{execution_path}'"
                            ))
                        })?;
                    let tok = runtime
                        .node_cancels
                        .entry(execution_path.clone())
                        .or_default()
                        .clone();
                    let ctx = make_ctx(&execution_path, &node_id, scope_path, tok, shared_view, tx);
                    let child_prefix: Vec<String> =
                        execution_path.split('/').map(str::to_owned).collect();
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        match cb(manifest, ctx).await {
                            Ok(nodes) => {
                                let _ = tx_c.send(DriverMsg::DynamicChildren {
                                    parent_path: execution_path,
                                    scope_prefix: child_prefix,
                                    kind: DynamicChildKind::Expand,
                                    nodes,
                                });
                            }
                            Err(err) => send_control_failure(&tx_c, execution_path, err),
                        }
                    });
                }
                EngineAction::EvalCatch {
                    execution_path,
                    node_id,
                    scope_path,
                    error,
                } => {
                    ensure_callbacks_registered(runtime, &execution_path);
                    let cb = runtime
                        .callbacks
                        .get(&execution_path)
                        .and_then(|c| c.catch.clone())
                        .ok_or_else(|| {
                            GraphError::EngineProtocol(format!(
                                "missing catch callback for '{execution_path}'"
                            ))
                        })?;
                    let tok = runtime
                        .node_cancels
                        .entry(execution_path.clone())
                        .or_default()
                        .clone();
                    let ctx = make_ctx(&execution_path, &node_id, scope_path, tok, shared_view, tx);
                    let mut catch_prefix: Vec<String> =
                        execution_path.split('/').map(str::to_owned).collect();
                    catch_prefix.push("catch".to_owned());
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        match cb(ctx, error).await {
                            Ok(nodes) => {
                                let _ = tx_c.send(DriverMsg::DynamicChildren {
                                    parent_path: execution_path,
                                    scope_prefix: catch_prefix,
                                    kind: DynamicChildKind::Catch,
                                    nodes,
                                });
                            }
                            Err(err) => {
                                let _ = tx_c.send(DriverMsg::Engine(EngineEvent::CatchFailed {
                                    execution_path,
                                    message: err.message,
                                    code: err.code,
                                    timestamp: Some(now_iso()),
                                }));
                            }
                        }
                    });
                }
                EngineAction::ScheduleTimer {
                    timer_id, delay_ms, ..
                } => {
                    let tx_c = tx.clone();
                    let handle = tokio::spawn(async move {
                        if delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }
                        let _ = tx_c.send(DriverMsg::Engine(EngineEvent::RetryTimerFired {
                            timer_id,
                            timestamp: Some(now_iso()),
                        }));
                    });
                    runtime.timers.insert(timer_id, handle);
                }
                EngineAction::CancelNode {
                    execution_path,
                    request_id,
                    timer_id,
                    reason,
                    ..
                } => {
                    if let Some(tok) = runtime.node_cancels.get(&execution_path) {
                        tok.cancel(reason);
                    }
                    if let Some(req_id) = request_id
                        && let Some(wid) = runtime.req_to_waiter.remove(&req_id)
                    {
                        let mut guard = self.shared.lock().expect("pool mutex");
                        guard.waiters.remove(&wid);
                        let res = guard.pool.cancel_waiter(wid);
                        guard.dispatch_grants(res.granted);
                    }
                    if let Some(tid) = timer_id
                        && let Some(handle) = runtime.timers.remove(&tid)
                    {
                        handle.abort();
                    }
                }
                EngineAction::SaveCheckpoint { snapshot } => {
                    if let Some(store) = &options.checkpoint {
                        store.save(*snapshot).await?;
                    }
                }
                EngineAction::EmitEvent { event } => {
                    if let GraphEvent::NodeStart {
                        node_kind: crate::types::NodeKind::Branch,
                        execution_path,
                        ..
                    } = &event
                    {
                        ensure_callbacks_registered(runtime, execution_path);
                        if let Some(cases) = runtime.branch_children.get(execution_path).cloned() {
                            let base: Vec<String> =
                                execution_path.split('/').map(str::to_owned).collect();
                            for (case_key, children) in cases {
                                let mut prefix = base.clone();
                                prefix.push(case_key);
                                register_async_nodes(runtime, &prefix, &children);
                            }
                        }
                    }
                    if let Some(cb) = &options.on_event {
                        cb(event);
                    }
                }
                EngineAction::Finished {
                    status,
                    statuses,
                    error,
                } => {
                    finished = Some((status, statuses, error));
                }
            }
        }

        // Atomic batch submission BEFORE releasing finishing slots!
        if !slot_reqs.is_empty() {
            let mut guard = self.shared.lock().expect("pool mutex");
            let batch = guard.pool.submit_batch(slot_reqs)?;
            let mut granted_map: HashMap<WaiterId, SlotLease> = batch
                .granted
                .into_iter()
                .map(|l| (l.waiter_id, l))
                .collect();
            for (req_id, wid) in slot_req_ids.into_iter().zip(batch.waiter_ids) {
                if let Some(lease) = granted_map.remove(&wid) {
                    runtime
                        .active_leases
                        .lock()
                        .expect("active leases mutex")
                        .insert(lease.lease_id);
                    if tx
                        .send(DriverMsg::Engine(EngineEvent::SlotGranted {
                            request_id: req_id,
                            lease_id: lease.lease_id,
                        }))
                        .is_err()
                    {
                        runtime
                            .active_leases
                            .lock()
                            .expect("active leases mutex")
                            .remove(&lease.lease_id);
                        let more = guard.pool.release_slot(lease.lease_id);
                        guard.dispatch_grants(more);
                    }
                } else {
                    runtime.req_to_waiter.insert(req_id, wid);
                    let (wtx, wrx) = oneshot::channel();
                    guard.waiters.insert(wid, wtx);
                    let tx_c = tx.clone();
                    let shared_c = Arc::clone(&self.shared);
                    let active_leases_c = Arc::clone(&runtime.active_leases);
                    tokio::spawn(async move {
                        if let Ok(lease) = wrx.await {
                            active_leases_c
                                .lock()
                                .expect("active leases mutex")
                                .insert(lease.lease_id);
                            if tx_c
                                .send(DriverMsg::Engine(EngineEvent::SlotGranted {
                                    request_id: req_id,
                                    lease_id: lease.lease_id,
                                }))
                                .is_err()
                            {
                                active_leases_c
                                    .lock()
                                    .expect("active leases mutex")
                                    .remove(&lease.lease_id);
                                let mut g = shared_c.lock().expect("pool mutex");
                                let more = g.pool.release_slot(lease.lease_id);
                                g.dispatch_grants(more);
                            }
                        }
                    });
                }
            }
            if !granted_map.is_empty() {
                guard.dispatch_grants(granted_map.into_values().collect());
            }
        }

        for lease_id in releases {
            runtime
                .active_leases
                .lock()
                .expect("active leases mutex")
                .remove(&lease_id);
            let mut guard = self.shared.lock().expect("pool mutex");
            let granted = guard.pool.release_slot(lease_id);
            guard.dispatch_grants(granted);
        }

        Ok(finished)
    }
}

enum DynamicChildKind {
    Expand,
    LoopBody,
    Catch,
}

enum DriverMsg {
    Engine(EngineEvent),
    TaskDone {
        path: String,
        output: TaskOutput,
    },
    DynamicChildren {
        parent_path: String,
        scope_prefix: Vec<String>,
        kind: DynamicChildKind,
        nodes: Vec<AsyncNode>,
    },
    Flush {
        reply: oneshot::Sender<GraphResult<()>>,
    },
}

struct RunDriverState {
    callbacks: HashMap<String, NodeCallbacks>,
    node_cancels: HashMap<String, CancellationToken>,
    req_to_waiter: HashMap<u64, WaiterId>,
    active_leases: Arc<Mutex<HashSet<LeaseId>>>,
    timers: HashMap<u64, tokio::task::JoinHandle<()>>,
    branch_children: HashMap<String, IndexMap<String, Vec<AsyncNode>>>,
    static_loop_children: HashMap<String, Vec<AsyncNode>>,
    registered_loop_iters: HashSet<String>,
}

struct RunSharedView {
    outputs: HashMap<String, AnyOutput>,
    statuses: IndexMap<String, NodeStatus>,
    errors: HashMap<String, FailureDetail>,
    metadata: IndexMap<String, Value>,
}

impl RunSharedView {
    fn from_checkpoint(cp: &GraphCheckpoint) -> Self {
        let mut outputs: HashMap<String, AnyOutput> = HashMap::new();
        for (path, val) in &cp.outputs {
            outputs.insert(path.clone(), Arc::new(val.clone()));
        }
        Self {
            outputs,
            statuses: cp.node_states.clone(),
            errors: HashMap::new(),
            metadata: cp.metadata.clone(),
        }
    }
}

fn sync_view_from_engine(view: &Arc<Mutex<RunSharedView>>, engine: &RunEngine) {
    let mut guard = view.lock().expect("view mutex");
    let snap = engine.snapshot();
    for (path, status) in engine.statuses() {
        guard.statuses.insert(path.clone(), status);
        if let Some(err) = engine.error_at(&path) {
            guard.errors.insert(path.clone(), err.clone());
        }
    }
    for (path, val) in &snap.outputs {
        guard
            .outputs
            .entry(path.clone())
            .or_insert_with(|| Arc::new(val.clone()));
    }
    guard.metadata = snap.metadata;
}

fn resolve_lexical_with(
    scope_path: &[String],
    target_id: &str,
    mut predicate: impl FnMut(&str) -> bool,
) -> Option<String> {
    for len in (1..=scope_path.len()).rev() {
        let prefix = &scope_path[..len];
        let direct = format!("{}/{target_id}", prefix.join("/"));
        if predicate(&direct) {
            return Some(direct);
        }
        if let Some(last) = prefix.last()
            && let Some(iter_str) = last.strip_prefix("iter-")
            && let Ok(iter_num) = iter_str.parse::<u32>()
        {
            let parent_prefix = prefix[..prefix.len() - 1].join("/");
            for prev in (1..iter_num).rev() {
                let candidate = format!("{parent_prefix}/iter-{prev}/{target_id}");
                if predicate(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn register_async_nodes(
    runtime: &mut RunDriverState,
    scope_prefix: &[String],
    nodes: &[AsyncNode],
) {
    let prefix = scope_prefix.join("/");
    for node in nodes {
        let path = format!("{prefix}/{}", node.def.id());
        runtime
            .callbacks
            .insert(path.clone(), node.callbacks.clone());
        if !node.branch_children.is_empty() {
            runtime
                .branch_children
                .insert(path.clone(), node.branch_children.clone());
        }
        if !node.static_loop_children.is_empty() {
            runtime
                .static_loop_children
                .insert(path.clone(), node.static_loop_children.clone());
        }
    }
}

/// Lazily register static loop iteration (and static branch case) callbacks on first access,
/// avoiding eager `1..=max_iterations` allocations for loops with high bounds.
fn ensure_callbacks_registered(runtime: &mut RunDriverState, execution_path: &str) {
    if runtime.callbacks.contains_key(execution_path) {
        return;
    }
    let segments: Vec<String> = execution_path.split('/').map(str::to_owned).collect();
    for idx in 1..segments.len().saturating_sub(1) {
        let seg = &segments[idx];
        let parent_path = segments[..idx].join("/");
        let child_scope = segments[..=idx].join("/");
        if seg.starts_with("iter-")
            && seg[5..].chars().all(|c| c.is_ascii_digit())
            && !seg[5..].is_empty()
            && !runtime.registered_loop_iters.contains(&child_scope)
            && let Some(children) = runtime.static_loop_children.get(&parent_path).cloned()
        {
            runtime.registered_loop_iters.insert(child_scope);
            register_async_nodes(runtime, &segments[..=idx], &children);
            continue;
        }
        if let Some(cases) = runtime.branch_children.get(&parent_path)
            && let Some(children) = cases.get(seg).cloned()
        {
            register_async_nodes(runtime, &segments[..=idx], &children);
        }
    }
}

fn make_ctx(
    execution_path: &str,
    node_id: &str,
    scope_path: Vec<String>,
    cancel: CancellationToken,
    state: &Arc<Mutex<RunSharedView>>,
    tx: &mpsc::UnboundedSender<DriverMsg>,
) -> TaskContext {
    TaskContext {
        graph_id: scope_path.first().cloned().unwrap_or_default(),
        node_id: node_id.to_owned(),
        execution_path: execution_path.to_owned(),
        scope_path,
        attempt: 1,
        cancel,
        state: Arc::clone(state),
        event_tx: tx.clone(),
    }
}

fn send_control_failure(tx: &mpsc::UnboundedSender<DriverMsg>, path: String, err: TaskError) {
    let _ = tx.send(DriverMsg::Engine(EngineEvent::TaskFailed {
        execution_path: path,
        message: err.message,
        code: err.code,
        is_transient: err.is_transient,
        should_retry: err.should_retry,
        retry_after_ms: err.retry_after_ms,
        timestamp: Some(now_iso()),
    }));
}

fn format_utc_rfc3339(secs: u64, millis: u32) -> String {
    #[allow(clippy::cast_possible_wrap)]
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    #[allow(clippy::cast_sign_loss)]
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    #[allow(clippy::cast_possible_wrap)]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn now_iso() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format_utc_rfc3339(dur.as_secs(), dur.subsec_millis())
}

/// Helper macro/function to build JSON values cleanly in tests.
pub fn json_output(value: Value) -> Result<TaskOutput, TaskError> {
    Ok(TaskOutput::json(value))
}

/// Helper returning an empty JSON object task output.
pub fn empty_output() -> Result<TaskOutput, TaskError> {
    Ok(TaskOutput::json(json!({})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_utc_rfc3339_produces_valid_iso8601_timestamps() {
        assert_eq!(format_utc_rfc3339(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_utc_rfc3339(1_709_164_800, 123),
            "2024-02-29T00:00:00.123Z"
        );
        let ts = now_iso();
        assert!(ts.ends_with('Z'));
        assert_eq!(ts.len(), 24);
        assert_eq!(&ts[10..11], "T");
    }
}
