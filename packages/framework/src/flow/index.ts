// @cadre-dev/framework/flow — declarative flow graph DSL and runner

export {
  defineFlow,
  step,
  gate,
  conditional,
  loop,
  parallel,
  sequence,
  map,
  fanOut,
  catchError,
  subflow,
  gatedStep,
} from './dsl.js';

export type { GatedStepConfig } from './dsl.js';

export { FlowRunner } from './runner.js';
export { invalidateFlowSnapshot } from './checkpoint.js';
export { PriorityWorkerPool } from './priority-worker-pool.js';
export type { PriorityComparator, PriorityWorkerLease, PriorityWorkerPoolOptions } from './priority-worker-pool.js';
export { planDag } from './weighted-dag.js';
export type { DagNode, DagNodeMetrics, DagPlan, DagPlanOptions } from './weighted-dag.js';

export type {
  MaybePromise,
  FlowNode,
  FlowStepNode,
  FlowGateNode,
  FlowLoopNode,
  FlowParallelNode,
  FlowConditionalNode,
  FlowSequenceNode,
  FlowMapNode,
  FlowFanOutNode,
  FlowFanOutJob,
  FlowCatchNode,
  FlowSubflowNode,
  FlowSubflowNodeBase,
  FlowDefinition,
  FlowExecutionContext,
  FlowRunResult,
  FlowRunStatus,
  FlowRunnerOptions,
  FlowReadyNodeComparator,
  FlowWorkerPool,
  FlowCheckpointAdapter,
  FlowCheckpointSnapshot,
  FlowLifecycleHooks,
  FlowLifecycleEvent,
  FlowLifecycleEventType,
  FlowLoopResult,
  FlowLoopTermination,
} from './types.js';

export {
  FlowExecutionError,
  FlowCycleError,
  FlowLoopExhaustionError,
  FlowTimeoutError,
} from './types.js';
