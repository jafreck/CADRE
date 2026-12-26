// @cadre-dev/framework/graph — weighted ready-DAG scheduler & 4 composable primitives

export { Scheduler, type SlotLease } from './scheduler.js';
export {
  defineGraph,
  task,
  branch,
  loop,
  expand,
  chain,
  forEach,
  agentTask,
  AgentTaskError,
  type AgentTaskConfig,
} from './dsl.js';
export { planDag } from './dag.js';
export { executeWithRetry, type RetryExecutionOutcome } from './retry.js';
export {
  invalidateCheckpoint,
  isValidSegment,
  type InvalidateCheckpointOptions,
} from './checkpoint.js';

export {
  GraphError,
  GraphCycleError,
  GraphTimeoutError,
  GraphLoopExhaustionError,
  type MaybePromise,
  type RunCondition,
  type FailurePolicy,
  type NodeStatus,
  type NodeRef,
  type NodeDependency,
  type GraphRunStatus,
  type RetryEvent,
  type RetryPolicy,
  type DagNode,
  type DagNodeMetrics,
  type DagPlanOptions,
  type DagPlan,
  type TaskContext,
  type GraphNodeBase,
  type TaskNode,
  type BranchNode,
  type BranchResult,
  type LoopTermination,
  type LoopResult,
  type LoopNode,
  type ExpandPlanNode,
  type ExpandManifestNode,
  type ExpandNode,
  type GraphNode,
  type GraphDefinition,
  type ReadyTaskInfo,
  type ReadyTaskComparator,
  type SchedulerOptions,
  type GraphCheckpoint,
  type GraphCheckpointAdapter,
  type GraphEventType,
  type GraphEvent,
  type GraphRunOptions,
  type GraphRunResult,
} from './types.js';
