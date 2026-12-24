import { loadFanOuts } from './fan-out.js';
import { isFanOutChild, joinFanOut } from './retry-state.js';
import {
  FlowExecutionError,
  type FlowCheckpointSnapshot,
  type FlowDefinition,
  type FlowExecutionContext,
  type FlowFanOutJob,
  type FlowLifecycleEvent,
  type FlowNode,
  type FlowRunnerOptions,
  type FlowRunStatus,
  type FlowWorkerPool,
} from './types.js';

export interface RunnerState<TContext> {
  flow: FlowDefinition<TContext>;
  checkpointId: string;
  executionRoot: string[];
  context: TContext;
  outputs: Record<string, unknown>;
  outputOwners: Map<string, string>;
  executionOutputs: Record<string, unknown>;
  executionOutputOrder: Map<string, number>;
  nextOutputOrder: number;
  completedExecutionIds: Set<string>;
  failedExecutionIds: Set<string>;
  fanOuts: Map<string, readonly FlowFanOutJob[]>;
  checkpointMetadata?: Record<string, unknown>;
  hadError: boolean;
  lastError?: FlowExecutionError;
  startedAt: string;
  aborted: boolean;
  abortReason?: FlowRunStatus;
  terminalError?: FlowExecutionError;
  controller: AbortController;
  checkpointWriteTail: Promise<void>;
  checkpointUnavailableReason?: string;
  options: Required<Pick<FlowRunnerOptions<TContext>, 'concurrency' | 'continueOnError'>>
    & Pick<
      FlowRunnerOptions<TContext>,
      | 'checkpoint'
      | 'hooks'
      | 'timeoutMs'
      | 'signal'
      | 'executionPathPrefix'
      | 'readyNodeComparator'
      | 'workerPool'
      | 'admissionPriority'
    >
    & { concurrentNodes: boolean; serializeContext: boolean };
}

export interface NodeExecutionOutcome {
  output: unknown;
  attempt: number;
  startedAt: string;
}

export interface ScheduledNode<TContext> {
  node: FlowNode<TContext>;
  path: string[];
  executionId: string;
  dependencies: string[];
  status: 'pending' | 'scheduled' | 'completed' | 'failed';
  declarationIndex: number;
  isChild?: boolean;
  error?: FlowExecutionError;
  group?: { outcome: NodeExecutionOutcome; children: ScheduledNode<TContext>[] };
}

export type FatalHandler = (error: FlowExecutionError) => void;

export function wrapFlowError(
  flowId: string,
  nodeId: string,
  executionId: string,
  error: unknown,
): FlowExecutionError {
  if (error instanceof FlowExecutionError) {
    return error;
  }
  const message = error instanceof Error ? error.message : String(error);
  return new FlowExecutionError(message, flowId, nodeId, executionId, error);
}

export async function emitLifecycle<TContext>(
  state: RunnerState<TContext>,
  event: FlowLifecycleEvent<TContext>,
): Promise<void> {
  await state.options.hooks?.onEvent?.(event);
}

export function compareReadyNodes<TContext>(
  state: RunnerState<TContext>,
  a: FlowNode<TContext>,
  b: FlowNode<TContext>,
): number {
  const custom = state.options.readyNodeComparator;
  if (custom) return custom(a, b, state.context);
  const aPriority = a.priority ?? Number.POSITIVE_INFINITY;
  const bPriority = b.priority ?? Number.POSITIVE_INFINITY;
  return aPriority === bPriority ? 0 : aPriority < bPriority ? -1 : 1;
}

export function orderReadyNodes<TContext>(
  state: RunnerState<TContext>,
  nodes: FlowNode<TContext>[],
): FlowNode<TContext>[] {
  return nodes.sort((a, b) => compareReadyNodes(state, a, b));
}

export async function loadFlowCheckpoint<TContext>(
  state: RunnerState<TContext>,
  hasFanOut: boolean,
): Promise<void> {
  if (!state.options.checkpoint) return;
  const snapshot = await state.options.checkpoint.load(state.checkpointId);
  if (!snapshot) return;
  if (hasFanOut || snapshot.fanOuts !== undefined) {
    state.fanOuts = loadFanOuts(snapshot, state.flow.nodes, state.checkpointId);
  }
  state.outputs = { ...snapshot.outputs };
  state.executionOutputs = { ...snapshot.executionOutputs };
  for (const executionId of snapshot.completedExecutionIds) {
    state.completedExecutionIds.add(executionId);
    state.executionOutputOrder.set(executionId, ++state.nextOutputOrder);
    const nodeId = executionId.split('/').at(-1);
    if (isFanOutChild(state, executionId)) {
      if (!Object.hasOwn(state.executionOutputs, executionId)) {
        state.executionOutputs[executionId] = undefined;
      }
    } else if (nodeId && Object.hasOwn(snapshot.outputs, nodeId)) {
      state.outputOwners.set(nodeId, executionId);
    }
    if (state.fanOuts.has(executionId)) {
      state.executionOutputs[executionId] = joinFanOut(state, executionId);
    }
  }
  for (const [nodeId, executionId] of state.outputOwners) {
    if (state.fanOuts.has(executionId)) {
      state.outputs[nodeId] = state.executionOutputs[executionId];
    }
  }
  if (snapshot.metadata !== undefined) {
    state.checkpointMetadata = { ...snapshot.metadata };
  }
  if (state.options.serializeContext && snapshot.context !== undefined) {
    state.context = snapshot.context;
  }
}

export async function persistFlowCheckpoint<TContext>(
  state: RunnerState<TContext>,
  status: FlowRunStatus,
  error?: string,
): Promise<void> {
  if (!state.options.checkpoint) return;
  const snapshot: FlowCheckpointSnapshot<TContext> = {
    flowId: state.checkpointId,
    status,
    startedAt: state.startedAt,
    updatedAt: new Date().toISOString(),
    completedExecutionIds: [...state.completedExecutionIds],
    outputs: { ...state.outputs },
    executionOutputs: { ...state.executionOutputs },
    ...(state.fanOuts.size > 0 ? { fanOuts: Object.fromEntries(state.fanOuts) } : {}),
    ...(state.checkpointMetadata !== undefined ? { metadata: { ...state.checkpointMetadata } } : {}),
    ...(state.options.serializeContext ? { context: state.context } : {}),
    error,
  };
  const write = state.checkpointWriteTail.then(() => state.options.checkpoint!.save(snapshot));
  state.checkpointWriteTail = write.catch(() => undefined);
  await write;
}

export function buildExecutionContext<TContext>(
  state: RunnerState<TContext>,
  executionPath: string[],
  executionId = executionPath.join('/'),
  attempt = 1,
  signal: AbortSignal = state.options.signal!,
  startedAt = new Date().toISOString(),
): FlowExecutionContext<TContext> {
  return {
    flowId: state.flow.id,
    executionId,
    executionPath,
    attempt,
    startedAt,
    signal,
    context: state.context,
    outputs: state.outputs,
    executionOutputs: state.executionOutputs,
    getStepOutput: <T = unknown>(stepId: string): T | undefined => state.outputs[stepId] as T | undefined,
    getExecutionOutput: <T = unknown>(id: string): T | undefined => state.executionOutputs[id] as T | undefined,
    getCheckpointMetadata: <T = unknown>(key: string): T | undefined =>
      state.checkpointMetadata?.[key] as T | undefined,
    setCheckpointMetadata: (key: string, value: unknown): void => {
      state.checkpointMetadata = { ...(state.checkpointMetadata ?? {}), [key]: value };
    },
    flushCheckpoint: () =>
      state.checkpointUnavailableReason
        ? Promise.reject(new Error(state.checkpointUnavailableReason))
        : persistFlowCheckpoint(state, 'running'),
    getWorkerPool: <TPriority = number>(): FlowWorkerPool<TPriority> | undefined =>
      state.options.admissionPriority ? undefined : state.options.workerPool,
  };
}
