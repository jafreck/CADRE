import {
  loadFlowCheckpoint,
  persistFlowCheckpoint,
  wrapFlowError,
  type RunnerState,
} from './runner-state.js';
import { executeNodeList, isAdmittableWorkerPool } from './scheduler.js';
import type {
  FlowDefinition,
  FlowRunResult,
  FlowRunnerOptions,
  FlowRunStatus,
} from './types.js';
import { validateFlowDefinition } from './validator.js';

export class FlowRunner<TContext = Record<string, unknown>> {
  constructor(private readonly defaults: FlowRunnerOptions<TContext> = {}) {}

  async run(
    flow: FlowDefinition<TContext>,
    context: TContext,
    options: FlowRunnerOptions<TContext> = {},
  ): Promise<FlowRunResult<TContext>> {
    const merged: RunnerState<TContext>['options'] = {
      concurrency: options.concurrency ?? this.defaults.concurrency ?? Number.POSITIVE_INFINITY,
      continueOnError: options.continueOnError ?? this.defaults.continueOnError ?? false,
      concurrentNodes: options.concurrentNodes ?? this.defaults.concurrentNodes ?? false,
      serializeContext: options.serializeContext ?? this.defaults.serializeContext ?? false,
      checkpoint: options.checkpoint ?? this.defaults.checkpoint,
      hooks: options.hooks ?? this.defaults.hooks,
      timeoutMs: options.timeoutMs ?? this.defaults.timeoutMs,
      signal: options.signal ?? this.defaults.signal,
      executionPathPrefix: options.executionPathPrefix ?? this.defaults.executionPathPrefix,
      readyNodeComparator: options.readyNodeComparator ?? this.defaults.readyNodeComparator,
      workerPool: options.workerPool ?? this.defaults.workerPool,
      admissionPriority: options.admissionPriority ?? this.defaults.admissionPriority,
    };
    const externalSignal = merged.signal;
    const controller = new AbortController();
    merged.signal = controller.signal;

    const executionRoot = [...(merged.executionPathPrefix ?? []), flow.id];
    const hasFanOut = validateFlowDefinition(flow, executionRoot, merged.concurrentNodes);
    if (
      merged.admissionPriority &&
      (!merged.concurrentNodes ||
        !isAdmittableWorkerPool(merged.workerPool) ||
        flow.nodes.some((node) => !['step', 'gate', 'fan-out'].includes(node.kind)))
    ) {
      throw new Error(
        'admissionPriority requires concurrentNodes, a PriorityWorkerPool, and a flow of steps, gates, or fan-outs',
      );
    }

    const startedAt = new Date().toISOString();
    const state: RunnerState<TContext> = {
      flow,
      checkpointId: executionRoot.join('/'),
      executionRoot,
      context,
      outputs: {},
      outputOwners: new Map(),
      executionOutputs: {},
      executionOutputOrder: new Map(),
      nextOutputOrder: 0,
      completedExecutionIds: new Set(),
      failedExecutionIds: new Set(),
      fanOuts: new Map(),
      hadError: false,
      startedAt,
      aborted: false,
      controller,
      checkpointWriteTail: Promise.resolve(),
      options: merged,
    };

    await loadFlowCheckpoint(state, hasFanOut);

    // Wire up external abort signal
    let removeExternalAbortListener: (() => void) | undefined;
    if (externalSignal) {
      if (externalSignal.aborted) {
        state.aborted = true;
        state.abortReason = 'cancelled';
        controller.abort(externalSignal.reason);
      } else {
        const onAbort = (): void => {
          if (controller.signal.aborted || state.terminalError) return;
          state.aborted = true;
          state.abortReason = 'cancelled';
          controller.abort(externalSignal.reason);
        };
        externalSignal.addEventListener('abort', onAbort, { once: true });
        removeExternalAbortListener = () => externalSignal.removeEventListener('abort', onAbort);
      }
    }

    // Flow-level timeout
    let timeoutHandle: ReturnType<typeof setTimeout> | undefined;
    if (merged.timeoutMs && merged.timeoutMs > 0) {
      timeoutHandle = setTimeout(() => {
        if (controller.signal.aborted || state.terminalError) return;
        state.aborted = true;
        state.abortReason = 'timed-out';
        controller.abort(new Error(`Flow '${flow.id}' timed out after ${merged.timeoutMs}ms`));
      }, merged.timeoutMs);
    }

    let cancellationBoundaryClosed = false;
    const closeCancellationBoundary = (): void => {
      if (cancellationBoundaryClosed) return;
      cancellationBoundaryClosed = true;
      if (timeoutHandle) clearTimeout(timeoutHandle);
      timeoutHandle = undefined;
      removeExternalAbortListener?.();
      removeExternalAbortListener = undefined;
    };

    const runSubflow = <TChild>(
      childFlow: FlowDefinition<TChild>,
      childContext: TChild,
      childOptions: FlowRunnerOptions<TChild>,
    ): Promise<FlowRunResult<TChild>> => new FlowRunner<TChild>().run(childFlow, childContext, childOptions);

    try {
      await executeNodeList(
        state,
        flow.nodes,
        state.executionRoot,
        runSubflow,
        controller.signal,
        (error) => {
          state.terminalError ??= error;
        },
      );
      closeCancellationBoundary();
      const finishedAt = new Date().toISOString();
      const status: FlowRunStatus = state.terminalError
        ? 'failed'
        : state.aborted
          ? (state.abortReason ?? 'cancelled')
          : state.hadError
            ? 'failed'
            : 'completed';
      await persistFlowCheckpoint(state, status, state.lastError?.message);
      return {
        flowId: flow.id,
        status,
        outputs: { ...state.outputs },
        executionOutputs: { ...state.executionOutputs },
        context: state.context,
        startedAt: state.startedAt,
        finishedAt,
        completedExecutionIds: [...state.completedExecutionIds],
        error: state.lastError,
      };
    } catch (error) {
      closeCancellationBoundary();
      const wrapped = state.terminalError ?? wrapFlowError(flow.id, 'flow', state.checkpointId, error);
      const status: FlowRunStatus = state.terminalError
        ? 'failed'
        : state.aborted
          ? (state.abortReason ?? 'cancelled')
          : 'failed';
      await persistFlowCheckpoint(state, status, wrapped.message);
      if (!merged.continueOnError && (state.terminalError || !state.aborted)) {
        throw wrapped;
      }
      return {
        flowId: flow.id,
        status,
        outputs: { ...state.outputs },
        executionOutputs: { ...state.executionOutputs },
        context: state.context,
        startedAt: state.startedAt,
        finishedAt: new Date().toISOString(),
        completedExecutionIds: [...state.completedExecutionIds],
        error: wrapped,
      };
    } finally {
      closeCancellationBoundary();
    }
  }
}
