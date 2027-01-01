//! Shared declarative graph definition and status types for `cadre-graph`.
//!
//! Represents the clean, non-redundant v1.0 graph model with 4 primitives:
//! `Task`, `Branch`, `Loop`, and unified `Expand`.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::lane_pool::DEFAULT_LANE;
use crate::retry::RetryPolicy;

/// Dependency trigger condition for a node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunCondition {
    /// Run only when all dependencies completed cleanly without upstream failures (default).
    #[default]
    AllSucceeded,
    /// Run when at least one dependency failed (or inherited an upstream failure).
    AnyFailed,
    /// Run once all dependencies have settled regardless of outcome.
    Always,
}

/// Sibling failure policy within a scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailurePolicy {
    /// Abort running siblings and skip unstarted non-cleanup nodes in the same scope on first failure.
    #[default]
    FailFast,
    /// Allow independent sibling branches to finish before failing the enclosing scope.
    Continue,
}

/// Lifecycle state of an individual node execution path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeStatus {
    /// Waiting on dependencies or scheduling slot.
    Pending,
    /// Actively executing or awaiting child barrier settlement.
    Running,
    /// Finished successfully (or restored from checkpoint).
    Completed,
    /// Failed terminally (after retries and optional `catch`).
    Failed,
    /// Skipped due to `run_when`, cancellation, or fail-fast sibling abort.
    Skipped,
}

impl NodeStatus {
    /// Whether the node has reached a terminal state.
    pub const fn is_settled(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Skipped)
    }
}

/// Terminal or active status of a graph run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GraphRunStatus {
    /// Run is currently in progress.
    Running,
    /// All root nodes completed (or were skipped cleanly) without unhandled errors.
    Completed,
    /// One or more root nodes failed terminally.
    Failed,
    /// Run was cancelled via external cancellation signal.
    Cancelled,
    /// Run exceeded its graph-level timeout.
    TimedOut,
}

/// Discriminant for the 4 composable v1.0 graph node primitives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeKind {
    /// Leaf unit of work scheduled on a named concurrency lane (`slots >= 1`).
    Task,
    /// Conditional control-flow branch selecting one case subgraph.
    Branch,
    /// Bounded iterative control-flow loop with optional `while` and `until` conditions.
    Loop,
    /// Unified dynamic expansion with optional persisted `discover` manifest + `build`.
    Expand,
}

/// Reason a [`NodeDef::Loop`] terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LoopTermination {
    /// Pre-iteration `while` condition returned `false`.
    While,
    /// Post-iteration `until` condition returned `true`.
    Until,
    /// Reached `max_iterations` without `while`/`until` convergence.
    MaxIterations,
    /// Cancelled before completing.
    Cancelled,
}

/// Structured summary output produced when a [`NodeDef::Loop`] completes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopSummary {
    /// Number of completed iterations.
    pub iterations: u32,
    /// Reason the loop terminated.
    pub termination: LoopTermination,
    /// Whether the loop converged (`while` returned `false` or `until` returned `true`).
    pub converged: bool,
    /// Whether the loop hit `max_iterations` without convergence.
    pub exhausted: bool,
    /// Whether 0 iterations ran because `while` returned `false` initially (or `max_iterations == 0`).
    pub skipped: bool,
}

fn default_weight() -> f64 {
    1.0
}

fn default_lane() -> String {
    DEFAULT_LANE.to_owned()
}

const fn default_slots() -> u32 {
    1
}

/// Leaf task node definition.
///
/// v1.0 invariants:
/// - `slots` MUST be `>= 1` (no `slots: 0` bypass).
/// - No `onError` inline fallback (use `try/catch` inside task body or `has_catch` recovery subgraph).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskNodeDef {
    /// Node identifier (must be a valid path segment, unique in scope).
    pub id: String,
    /// Upstream dependency node IDs within the same scope.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Critical-path scheduling weight (finite non-negative; defaults to `1.0`).
    #[serde(default = "default_weight")]
    pub weight: f64,
    /// Declarative dependency trigger condition (default: `all-succeeded`).
    #[serde(default)]
    pub run_when: RunCondition,
    /// Whether the host supplies a custom `run_when` predicate evaluated via `EvalRunWhen`.
    #[serde(default)]
    pub has_run_when_predicate: bool,
    /// Whether this node has a scheduled `catch` recovery subgraph.
    #[serde(default)]
    pub has_catch: bool,
    /// Named concurrency lane (defaults to `"default"`).
    #[serde(default = "default_lane")]
    pub lane: String,
    /// Number of lane slots occupied while executing (must be `>= 1`).
    #[serde(default = "default_slots")]
    pub slots: u32,
    /// Optional per-attempt task timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Optional retry policy with independent logical and infra budgets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
}

/// Conditional branch node definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchNodeDef {
    /// Node identifier (must be a valid path segment, unique in scope).
    pub id: String,
    /// Upstream dependency node IDs within the same scope.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Critical-path scheduling weight before expansion (defaults to `1.0`).
    #[serde(default = "default_weight")]
    pub weight: f64,
    /// Declarative dependency trigger condition (default: `all-succeeded`).
    #[serde(default)]
    pub run_when: RunCondition,
    /// Whether the host supplies a custom `run_when` predicate evaluated via `EvalRunWhen`.
    #[serde(default)]
    pub has_run_when_predicate: bool,
    /// Whether this node has a scheduled `catch` recovery subgraph.
    #[serde(default)]
    pub has_catch: bool,
    /// Optional sibling failure policy override for the selected case scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_failure: Option<FailurePolicy>,
    /// Named case subgraphs selectable by `select`.
    #[serde(default)]
    pub cases: IndexMap<String, Vec<NodeDef>>,
}

/// Body specification for a [`LoopNodeDef`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum LoopBodyDef {
    /// Static child node list reused for every iteration.
    Static {
        /// Child nodes executed per iteration.
        nodes: Vec<NodeDef>,
    },
    /// Dynamic child nodes built per iteration by the host via `EvalLoopBody`.
    Dynamic,
}

impl Default for LoopBodyDef {
    fn default() -> Self {
        Self::Static { nodes: Vec::new() }
    }
}

/// Bounded iterative loop node definition (subsuming legacy `LoopNode.recover` via `catch`).
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopNodeDef {
    /// Node identifier (must be a valid path segment, unique in scope).
    pub id: String,
    /// Upstream dependency node IDs within the same scope.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Critical-path scheduling weight before expansion (defaults to `1.0`).
    #[serde(default = "default_weight")]
    pub weight: f64,
    /// Declarative dependency trigger condition (default: `all-succeeded`).
    #[serde(default)]
    pub run_when: RunCondition,
    /// Whether the host supplies a custom `run_when` predicate evaluated via `EvalRunWhen`.
    #[serde(default)]
    pub has_run_when_predicate: bool,
    /// Whether this node has a scheduled `catch` recovery subgraph.
    #[serde(default)]
    pub has_catch: bool,
    /// Optional sibling failure policy override for each iteration scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_failure: Option<FailurePolicy>,
    /// Maximum number of iterations to execute.
    pub max_iterations: u32,
    /// Whether a pre-iteration `while` condition must be evaluated.
    #[serde(default)]
    pub has_while: bool,
    /// Whether a post-iteration `until` condition must be evaluated.
    #[serde(default)]
    pub has_until: bool,
    /// Fail with `GRAPH_CONVERGENCE_FAILED` if `max_iterations` is reached without convergence.
    #[serde(default)]
    pub require_convergence: bool,
    /// Static or dynamic loop body definition.
    #[serde(default)]
    pub body: LoopBodyDef,
}

/// Unified dynamic expansion node definition.
///
/// When `has_discover` is `true`, the engine first emits `EvalExpandDiscover`,
/// persists the finite JSON manifest into the checkpoint, and then emits
/// `EvalExpandBuild` with that manifest. On checkpoint resume, `discover` is
/// skipped and `build` is called with the persisted manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpandNodeDef {
    /// Node identifier (must be a valid path segment, unique in scope).
    pub id: String,
    /// Upstream dependency node IDs within the same scope.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Critical-path scheduling weight before expansion (defaults to `1.0`).
    #[serde(default = "default_weight")]
    pub weight: f64,
    /// Declarative dependency trigger condition (default: `all-succeeded`).
    #[serde(default)]
    pub run_when: RunCondition,
    /// Whether the host supplies a custom `run_when` predicate evaluated via `EvalRunWhen`.
    #[serde(default)]
    pub has_run_when_predicate: bool,
    /// Whether this node has a scheduled `catch` recovery subgraph.
    #[serde(default)]
    pub has_catch: bool,
    /// Optional sibling failure policy override for the expanded child scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_failure: Option<FailurePolicy>,
    /// Whether `discover` runs before `build` and persists a JSON manifest in the checkpoint.
    #[serde(default)]
    pub has_discover: bool,
}

/// Declarative specification of one of the 4 v1.0 graph primitives.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NodeDef {
    /// Leaf scheduled task.
    Task(TaskNodeDef),
    /// Conditional branch barrier.
    Branch(BranchNodeDef),
    /// Bounded iterative loop barrier.
    Loop(LoopNodeDef),
    /// Unified dynamic expand barrier.
    Expand(ExpandNodeDef),
}

impl NodeDef {
    /// Node identifier within its scope.
    pub fn id(&self) -> &str {
        match self {
            Self::Task(n) => &n.id,
            Self::Branch(n) => &n.id,
            Self::Loop(n) => &n.id,
            Self::Expand(n) => &n.id,
        }
    }

    /// Discriminant kind of this node.
    pub const fn kind(&self) -> NodeKind {
        match self {
            Self::Task(_) => NodeKind::Task,
            Self::Branch(_) => NodeKind::Branch,
            Self::Loop(_) => NodeKind::Loop,
            Self::Expand(_) => NodeKind::Expand,
        }
    }

    /// Upstream dependency node IDs in the same scope.
    pub fn depends_on(&self) -> &[String] {
        match self {
            Self::Task(n) => &n.depends_on,
            Self::Branch(n) => &n.depends_on,
            Self::Loop(n) => &n.depends_on,
            Self::Expand(n) => &n.depends_on,
        }
    }

    /// Declarative weight for critical-path priority analysis.
    pub const fn weight(&self) -> f64 {
        match self {
            Self::Task(n) => n.weight,
            Self::Branch(n) => n.weight,
            Self::Loop(n) => n.weight,
            Self::Expand(n) => n.weight,
        }
    }

    /// Declarative dependency trigger condition.
    pub const fn run_when(&self) -> RunCondition {
        match self {
            Self::Task(n) => n.run_when,
            Self::Branch(n) => n.run_when,
            Self::Loop(n) => n.run_when,
            Self::Expand(n) => n.run_when,
        }
    }

    /// Whether a host-evaluated `run_when` predicate is configured.
    pub const fn has_run_when_predicate(&self) -> bool {
        match self {
            Self::Task(n) => n.has_run_when_predicate,
            Self::Branch(n) => n.has_run_when_predicate,
            Self::Loop(n) => n.has_run_when_predicate,
            Self::Expand(n) => n.has_run_when_predicate,
        }
    }

    /// Whether an owner-side `catch` recovery subgraph is configured.
    pub const fn has_catch(&self) -> bool {
        match self {
            Self::Task(n) => n.has_catch,
            Self::Branch(n) => n.has_catch,
            Self::Loop(n) => n.has_catch,
            Self::Expand(n) => n.has_catch,
        }
    }
}

/// Top-level declarative graph definition consumed by [`crate::engine::RunEngine`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphDefinition {
    /// Graph identifier (must be a valid path segment).
    pub id: String,
    /// Optional human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Top-level nodes in declaration order.
    #[serde(default)]
    pub nodes: Vec<NodeDef>,
}
