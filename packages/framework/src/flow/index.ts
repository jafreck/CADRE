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
  catchError,
  subflow,
  gatedStep,
} from './dsl.js';

export type { GatedStepConfig } from './dsl.js';

export { fromStep, fromSteps, fromContext } from './refs.js';
export { FlowRunner } from './runner.js';
export { validateFlowContracts } from './contracts.js';
export { invalidateFlowSnapshot } from './checkpoint.js';

export type {
  MaybePromise,
  DataRef,
  FlowContracts,
  StepContract,
  FlowContractIssue,
  FlowContractValidationResult,
  FlowNode,
  FlowStepNode,
  FlowGateNode,
  FlowLoopNode,
  FlowParallelNode,
  FlowConditionalNode,
  FlowSequenceNode,
  FlowMapNode,
  FlowCatchNode,
  FlowSubflowNode,
  FlowDefinition,
  FlowExecutionContext,
  FlowRunResult,
  FlowRunStatus,
  FlowRunnerOptions,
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
  FlowContractError,
  FlowLoopExhaustionError,
  FlowTimeoutError,
} from './types.js';

export {
  phaseExecutorAsStep,
  phaseGateAsFlowGate,
  manifestToFlow,
  type FlowPhaseContext,
} from './bridge.js';
