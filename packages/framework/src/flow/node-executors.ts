import pLimit from 'p-limit';
import { validateFanOutJobs } from './fan-out.js';
import { captureRetryState, restoreRetryState } from './retry-state.js';
import {
  buildExecutionContext,
  emitLifecycle,
  persistFlowCheckpoint,
  wrapFlowError,
  type FatalHandler,
  type NodeExecutionOutcome,
  type RunnerState,
} from './runner-state.js';
import { combineSignals, createLinkedController, waitForRetryDelay } from './signals.js';
import {
  FlowExecutionError,
  FlowLoopExhaustionError,
  FlowTimeoutError,
  type FlowDefinition,
  type FlowLifecycleEvent,
  type FlowLoopResult,
  type FlowNode,
  type FlowRunnerOptions,
  type FlowRunResult,
} from './types.js';

export type ExecuteNodeListFn<TContext> = (
  state: RunnerState<TContext>,
  nodes: FlowNode<TContext>[],
  executionPath: string[],
  signal?: AbortSignal,
  onFatal?: FatalHandler,
  continueOnError?: boolean,
) => Promise<Record<string, unknown>>;

export type RunSubflowFn = <TChild>(
  flow: FlowDefinition<TChild>,
  context: TChild,
  options: FlowRunnerOptions<TChild>,
) => Promise<FlowRunResult<TChild>>;

export interface NodeExecutorDeps<TContext> {
  executeNodeList: ExecuteNodeListFn<TContext>;
  runSubflow: RunSubflowFn;
}

export async function executeNodeWithRetry<TContext>(
  state: RunnerState<TContext>,
  node: FlowNode<TContext>,
  executionPath: string[],
  executionId: string,
  signal: AbortSignal,
  deps: NodeExecutorDeps<TContext>,
  onFatal?: FatalHandler,
): Promise<NodeExecutionOutcome> {
  const maxAttempts = (node.retry?.maxAttempts ?? 0) + 1;
  const backoff = node.retry?.backoff ?? 'fixed';
  const baseDelay = node.retry?.delayMs ?? 1000;

  let lastError: unknown;
  for (let attemptIndex = 0; attemptIndex < maxAttempts; attemptIndex++) {
    const attempt = attemptIndex + 1;
    const retryState = captureRetryState(state);
    const attemptFatalHandler = attemptIndex === maxAttempts - 1 ? onFatal : undefined;
    if (signal.aborted) {
      throw new Error(`Flow aborted (${state.abortReason ?? 'cancelled'})`);
    }
    const startedAt = new Date().toISOString();
    try {
      await emitLifecycle(state, {
        type: 'node-start',
        flowId: state.flow.id,
        nodeId: node.id,
        node,
        executionId,
        executionPath,
        attempt,
        startedAt,
      });
      if (signal.aborted) {
        throw new FlowExecutionError(
          `Flow aborted (${state.abortReason ?? 'cancelled'})`,
          state.flow.id,
          node.id,
          executionId,
          signal.reason,
        );
      }
      const output = await executeNodeWithTimeout(
        state,
        node,
        executionPath,
        executionId,
        attempt,
        signal,
        startedAt,
        deps,
        attemptFatalHandler,
      );
      if (signal.aborted) throw new Error(`Flow aborted (${state.abortReason ?? 'cancelled'})`);
      return { output, attempt, startedAt };
    } catch (error) {
      lastError = error;
      const wrapped = wrapFlowError(state.flow.id, node.id, executionId, error);
      const finishedAt = new Date().toISOString();
      if (signal.aborted) {
        await emitLifecycle(state, {
          type: 'node-cancelled',
          flowId: state.flow.id,
          nodeId: node.id,
          node,
          executionId,
          executionPath,
          attempt,
          startedAt,
          finishedAt,
          durationMs: Date.parse(finishedAt) - Date.parse(startedAt),
          error: wrapped,
          reason: state.abortReason === 'timed-out' ? 'timed-out' : 'cancelled',
        });
        throw wrapped;
      }
      const willRetry = attemptIndex < maxAttempts - 1;
      if (!willRetry) onFatal?.(wrapped);
      await emitLifecycle(state, {
        type: 'node-failed',
        flowId: state.flow.id,
        nodeId: node.id,
        node,
        executionId,
        executionPath,
        attempt,
        startedAt,
        finishedAt,
        durationMs: Date.parse(finishedAt) - Date.parse(startedAt),
        error: wrapped,
        willRetry,
        ...(wrapped instanceof FlowTimeoutError ? { reason: 'timed-out' as const } : {}),
      });
      if (willRetry) {
        restoreRetryState(state, retryState, executionId);
        await persistFlowCheckpoint(state, 'running');
        const delay =
          backoff === 'exponential'
            ? baseDelay * Math.pow(2, attemptIndex)
            : backoff === 'linear'
              ? baseDelay * attempt
              : baseDelay;
        try {
          await waitForRetryDelay(delay, signal);
        } catch (backoffError) {
          if (signal.aborted) {
            const cancellation = wrapFlowError(state.flow.id, node.id, executionId, backoffError);
            const cancelledAt = new Date().toISOString();
            await emitLifecycle(state, {
              type: 'node-cancelled',
              flowId: state.flow.id,
              nodeId: node.id,
              node,
              executionId,
              executionPath,
              attempt,
              startedAt,
              finishedAt: cancelledAt,
              durationMs: Date.parse(cancelledAt) - Date.parse(startedAt),
              error: cancellation,
              reason: state.abortReason === 'timed-out' ? 'timed-out' : 'cancelled',
            });
            throw cancellation;
          }
          throw backoffError;
        }
      }
    }
  }
  throw lastError;
}

async function executeNodeWithTimeout<TContext>(
  state: RunnerState<TContext>,
  node: FlowNode<TContext>,
  executionPath: string[],
  executionId: string,
  attempt: number,
  signal: AbortSignal,
  startedAt: string,
  deps: NodeExecutorDeps<TContext>,
  onFatal?: FatalHandler,
): Promise<unknown> {
  if (!node.timeoutMs || node.timeoutMs <= 0) {
    return executeNode(state, node, executionPath, executionId, attempt, signal, startedAt, deps, onFatal);
  }

  const controller = new AbortController();
  const onParentAbort = (): void => controller.abort(signal.reason);
  if (signal.aborted) controller.abort(signal.reason);
  else signal.addEventListener('abort', onParentAbort, { once: true });
  let timedOut = false;
  const timer = setTimeout(() => {
    if (controller.signal.aborted) return;
    timedOut = true;
    controller.abort(new Error(`Node '${node.id}' timed out after ${node.timeoutMs}ms`));
  }, node.timeoutMs);

  try {
    const output = await executeNode(
      state,
      node,
      executionPath,
      executionId,
      attempt,
      controller.signal,
      startedAt,
      deps,
      onFatal,
    );
    if (timedOut) {
      throw new FlowTimeoutError(
        `Node '${node.id}' timed out after ${node.timeoutMs}ms`,
        state.flow.id,
        node.id,
        executionId,
      );
    }
    return output;
  } catch (error) {
    if (timedOut) {
      throw new FlowTimeoutError(
        `Node '${node.id}' timed out after ${node.timeoutMs}ms`,
        state.flow.id,
        node.id,
        executionId,
        error,
      );
    }
    throw error;
  } finally {
    clearTimeout(timer);
    signal.removeEventListener('abort', onParentAbort);
  }
}

async function executeNode<TContext>(
  state: RunnerState<TContext>,
  node: FlowNode<TContext>,
  executionPath: string[],
  executionId: string,
  attempt: number,
  signal: AbortSignal,
  startedAt: string,
  deps: NodeExecutorDeps<TContext>,
  onFatal?: FatalHandler,
): Promise<unknown> {
  const context = buildExecutionContext(state, executionPath, executionId, attempt, signal, startedAt);

  switch (node.kind) {
    case 'step': {
      return await node.run(context);
    }
    case 'gate': {
      const passed = await node.evaluate(context);
      if (!passed) {
        throw new Error(`Gate ${node.id} failed`);
      }
      return { passed: true };
    }
    case 'conditional': {
      const matches = await node.when(context);
      const branch = matches ? node.then : (node.else ?? []);
      const branchKey = matches ? 'then' : 'else';
      const branchOutputs = await deps.executeNodeList(
        state,
        branch,
        [...executionPath, branchKey],
        signal,
        onFatal,
        false,
      );
      return { branch: branchKey, outputs: branchOutputs };
    }
    case 'loop': {
      const outputs: unknown[] = [];
      let iterations = 0;
      let termination: FlowLoopResult['termination'] = 'max-iterations';
      let converged = false;
      let skipped = false;

      while (iterations < node.maxIterations) {
        if (signal.aborted) {
          termination = 'cancelled';
          break;
        }
        const loopCtx = buildExecutionContext(
          state,
          [...executionPath, `iteration-${iterations + 1}`],
          executionId,
          attempt,
          signal,
          startedAt,
        );
        if (node.while) {
          const shouldContinue = await node.while(loopCtx);
          if (signal.aborted) {
            termination = 'cancelled';
            break;
          }
          if (!shouldContinue) {
            termination = 'while';
            converged = true;
            skipped = iterations === 0;
            break;
          }
        }

        const iterationOutputs = await deps.executeNodeList(
          state,
          node.do,
          [...executionPath, `iteration-${iterations + 1}`],
          signal,
          onFatal,
          false,
        );
        if (signal.aborted) {
          termination = 'cancelled';
          break;
        }
        outputs.push(iterationOutputs);
        iterations += 1;

        if (node.until) {
          const done = await node.until(
            buildExecutionContext(
              state,
              [...executionPath, `iteration-${iterations}`],
              executionId,
              attempt,
              signal,
              startedAt,
            ),
          );
          if (signal.aborted) {
            termination = 'cancelled';
            break;
          }
          if (done) {
            termination = 'until';
            converged = true;
            break;
          }
        }
      }

      if (
        termination === 'max-iterations' &&
        node.while &&
        iterations === node.maxIterations &&
        !signal.aborted
      ) {
        const shouldContinue = await node.while(
          buildExecutionContext(
            state,
            [...executionPath, `iteration-${iterations + 1}`],
            executionId,
            attempt,
            signal,
            startedAt,
          ),
        );
        if (signal.aborted) {
          termination = 'cancelled';
        } else if (!shouldContinue) {
          termination = 'while';
          converged = true;
        }
      }

      if (signal.aborted) termination = 'cancelled';
      skipped = skipped || (iterations === 0 && termination !== 'cancelled');
      const result: FlowLoopResult = {
        iterations,
        outputs,
        termination,
        converged,
        exhausted: termination === 'max-iterations',
      };

      if (skipped) {
        const skipCtx = buildExecutionContext(state, executionPath, executionId, attempt, signal, startedAt);
        const skipOutput = await node.onSkip?.(skipCtx);
        result.skipped = true;
        if (node.onSkip) result.skipOutput = skipOutput;
        const finishedAt = new Date().toISOString();
        await emitLifecycle(state, {
          type: 'node-skipped',
          flowId: state.flow.id,
          nodeId: node.id,
          node,
          executionId,
          executionPath,
          attempt,
          startedAt,
          finishedAt,
          durationMs: Date.parse(finishedAt) - Date.parse(startedAt),
          output: skipOutput,
        });
      }

      if (node.requireConvergence && result.exhausted) {
        throw new FlowLoopExhaustionError(state.flow.id, node.id, executionId, result);
      }
      return result;
    }
    case 'sequence': {
      const wiredNodes = node.nodes.map((child, index) => {
        if (index === 0) return child;
        const prev = node.nodes[index - 1];
        return {
          ...child,
          dependsOn: child.dependsOn ?? [prev.id],
        };
      });
      return await deps.executeNodeList(state, wiredNodes, executionPath, signal, onFatal, false);
    }
    case 'parallel': {
      const entries = Object.entries(node.branches);
      const branchResults: Record<string, unknown> = {};
      const limit = pLimit(Math.max(1, Math.floor(node.concurrency ?? state.options.concurrency)));
      const scope = createLinkedController(signal);
      let hasFirstError = false;
      let firstError: unknown;
      const jobs = entries.map(([branchId, branchNodes]) =>
        limit(async () => {
          if (scope.controller.signal.aborted) return;
          try {
            const result = await deps.executeNodeList(
              state,
              branchNodes,
              [...executionPath, branchId],
              scope.controller.signal,
              (error) => {
                if (!hasFirstError) {
                  hasFirstError = true;
                  firstError = error;
                  onFatal?.(error);
                  scope.controller.abort(error);
                }
              },
              false,
            );
            if (!scope.controller.signal.aborted) branchResults[branchId] = result;
          } catch (error) {
            if (signal.aborted) return;
            if (!hasFirstError) {
              hasFirstError = true;
              firstError = error;
              onFatal?.(wrapFlowError(state.flow.id, node.id, executionId, error));
              scope.controller.abort(error);
            }
          }
        }),
      );
      await Promise.allSettled(jobs);
      scope.unlink();
      if (hasFirstError) throw firstError;
      return branchResults;
    }
    case 'map': {
      const items = typeof node.items === 'function' ? await node.items(context) : node.items;
      if (!Array.isArray(items)) {
        throw new FlowExecutionError(
          `Map node '${node.id}' requires array items, got ${typeof items}`,
          state.flow.id,
          node.id,
          executionId,
        );
      }
      const mapLimit = pLimit(Math.max(1, Math.floor(node.concurrency ?? state.options.concurrency)));
      const scope = createLinkedController(signal);
      let hasFirstError = false;
      let firstError: unknown;
      const results = new Array<unknown>(items.length);
      const jobs = items.map((item, index) =>
        mapLimit(async () => {
          if (scope.controller.signal.aborted) return;
          try {
            const itemCtx = buildExecutionContext(
              state,
              [...executionPath, `item-${index}`],
              `${executionId}/item-${index}`,
              attempt,
              scope.controller.signal,
              startedAt,
            );
            const output = await node.do(itemCtx, item, index);
            if (!scope.controller.signal.aborted) results[index] = output;
          } catch (error) {
            if (!hasFirstError) {
              hasFirstError = true;
              firstError = error;
              onFatal?.(wrapFlowError(state.flow.id, node.id, executionId, error));
              scope.controller.abort(error);
            }
          }
        }),
      );
      await Promise.allSettled(jobs);
      scope.unlink();
      if (hasFirstError) throw firstError;
      return results;
    }
    case 'fan-out':
      return state.fanOuts.get(executionId) ?? validateFanOutJobs(await node.expand(context), executionId);
    case 'catch': {
      let tryOutput: unknown;
      let caughtError: Error | undefined;
      const catchState: RunnerState<TContext> = {
        ...state,
        hadError: false,
        lastError: undefined,
        terminalError: undefined,
        failedExecutionIds: new Set(),
        checkpointWriteTail: Promise.resolve(),
        checkpointUnavailableReason:
          state.checkpointUnavailableReason ??
          (state.options.checkpoint
            ? 'Checkpoint flushing is unavailable inside a catchError try scope; flush from the catch handler or outer flow instead'
            : undefined),
        options: {
          ...state.options,
          continueOnError: false,
          checkpoint: undefined,
        },
      };
      try {
        try {
          tryOutput = await deps.executeNodeList(
            catchState,
            node.try,
            [...executionPath, 'try'],
            signal,
            undefined,
            false,
          );
        } catch (error) {
          if (signal.aborted) throw error;
          caughtError = error instanceof Error ? error : new Error(String(error));
          const catchCtx = buildExecutionContext(
            state,
            [...executionPath, 'catch'],
            executionId,
            attempt,
            signal,
            startedAt,
          );
          tryOutput = await node.catch(catchCtx, caughtError);
        }
      } finally {
        if (node.finally) {
          await deps.executeNodeList(
            state,
            node.finally,
            [...executionPath, 'finally'],
            new AbortController().signal,
            onFatal,
            false,
          );
        }
      }
      return { output: tryOutput, caught: caughtError?.message };
    }
    case 'subflow': {
      const childFlow = (typeof node.flow === 'function' ? await node.flow(context) : node.flow) as FlowDefinition<unknown>;
      const childContext = await node.contextMap(context);
      const configuredChildOptions = (
        typeof node.runnerOptions === 'function'
          ? await node.runnerOptions(context)
          : (node.runnerOptions ?? {})
      ) as FlowRunnerOptions<unknown>;
      const childOptions: FlowRunnerOptions<unknown> = { ...configuredChildOptions };
      if (childOptions.workerPool === undefined && state.options.workerPool) {
        childOptions.workerPool = state.options.workerPool;
      }
      const combinedSignal = combineSignals([signal, childOptions.signal]);
      childOptions.signal = combinedSignal.signal;
      childOptions.executionPathPrefix = executionPath;
      if (state.options.continueOnError && childOptions.continueOnError === undefined) {
        childOptions.continueOnError = state.options.continueOnError;
      }
      const parentEventHook = state.options.hooks?.onEvent;
      const childEventHook = childOptions.hooks?.onEvent;
      if (parentEventHook || childEventHook) {
        childOptions.hooks = {
          ...(childOptions.hooks ?? {}),
          onEvent: async (event) => {
            await parentEventHook?.(event as FlowLifecycleEvent<TContext>);
            if (childEventHook !== parentEventHook) await childEventHook?.(event);
          },
        };
      }
      let result: FlowRunResult<unknown>;
      try {
        result = await deps.runSubflow(childFlow, childContext, childOptions);
      } finally {
        combinedSignal.dispose();
      }
      if (result.status === 'failed' && result.error) {
        throw result.error;
      }
      if (result.status === 'timed-out') {
        throw new FlowTimeoutError(
          `Subflow '${childFlow.id}' timed out`,
          state.flow.id,
          node.id,
          executionId,
          result.error,
        );
      }
      if (result.status === 'cancelled') {
        throw new FlowExecutionError(
          `Subflow '${childFlow.id}' ${result.status}`,
          state.flow.id,
          node.id,
          executionId,
        );
      }
      return { flowId: result.flowId, status: result.status, outputs: result.outputs };
    }
    default: {
      const _exhaustive: never = node;
      throw new Error(`Unsupported node kind ${(_exhaustive as { kind?: string }).kind ?? 'unknown'}`);
    }
  }
}
