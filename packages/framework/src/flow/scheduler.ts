import { setMaxListeners } from 'node:events';
import { executeNodeWithRetry, type RunSubflowFn } from './node-executors.js';
import type { PriorityWorkerLease } from './priority-worker-pool.js';
import { joinFanOut } from './retry-state.js';
import {
  compareReadyNodes,
  emitLifecycle,
  orderReadyNodes,
  persistFlowCheckpoint,
  wrapFlowError,
  type FatalHandler,
  type NodeExecutionOutcome,
  type RunnerState,
  type ScheduledNode,
} from './runner-state.js';
import { createLinkedController } from './signals.js';
import {
  FlowCycleError,
  FlowExecutionError,
  type FlowFanOutJob,
  type FlowNode,
  type FlowWorkerPool,
} from './types.js';
import { validateNodeIds } from './validator.js';

export interface AdmittableWorkerPool<TPriority = unknown> extends FlowWorkerPool<TPriority> {
  batchAdmission(submit: () => void): void;
}

export function isAdmittableWorkerPool(pool: FlowWorkerPool<unknown> | undefined): pool is AdmittableWorkerPool<unknown> {
  return pool !== undefined && typeof (pool as Partial<AdmittableWorkerPool<unknown>>).batchAdmission === 'function';
}

export async function executeNodeList<TContext>(
  state: RunnerState<TContext>,
  nodes: FlowNode<TContext>[],
  executionPath: string[],
  runSubflow: RunSubflowFn,
  signal: AbortSignal = state.options.signal!,
  onFatal?: FatalHandler,
  continueOnError = state.options.continueOnError,
): Promise<Record<string, unknown>> {
  if (state.options.concurrentNodes) {
    return executeNodeListConcurrent(state, nodes, executionPath, runSubflow, signal, onFatal, continueOnError);
  }
  return executeNodeListSequential(state, nodes, executionPath, runSubflow, signal, onFatal, continueOnError);
}

async function executeNodeListSequential<TContext>(
  state: RunnerState<TContext>,
  nodes: FlowNode<TContext>[],
  executionPath: string[],
  runSubflow: RunSubflowFn,
  signal: AbortSignal,
  onFatal?: FatalHandler,
  continueOnError = state.options.continueOnError,
): Promise<Record<string, unknown>> {
  validateNodeIds(nodes, executionPath.join('/'));

  const nodeDeps = {
    executeNodeList: (
      s: RunnerState<TContext>,
      n: FlowNode<TContext>[],
      p: string[],
      sig?: AbortSignal,
      fatal?: FatalHandler,
      cont?: boolean,
    ) => executeNodeList(s, n, p, runSubflow, sig, fatal, cont),
    runSubflow,
  };

  const pending = [...nodes];
  const localResolved = new Set<string>();
  const localFailed = new Set<string>();
  const localOutputs: Record<string, unknown> = {};

  while (pending.length > 0) {
    if (signal.aborted) break;

    const ready = orderReadyNodes(
      state,
      pending.filter((node) => (node.dependsOn ?? []).every((dependency) => localResolved.has(dependency))),
    );

    if (ready.length === 0) {
      const unresolved = pending.map((node) => node.id).join(', ');
      throw new FlowCycleError(`No executable nodes remain in scope ${executionPath.join('/')} (pending: ${unresolved})`);
    }

    const ordered =
      state.options.readyNodeComparator || ready.some((node) => node.priority !== undefined)
        ? ready.slice(0, 1)
        : ready;
    for (const node of ordered) {
      if (signal.aborted) break;

      const executionId = `${executionPath.join('/')}/${node.id}`;

      const failedDeps = (node.dependsOn ?? []).filter((d) => localFailed.has(d));
      if (failedDeps.length > 0) {
        const now = new Date().toISOString();
        if (state.options.hooks?.onUpstreamFailure) {
          const output = await state.options.hooks.onUpstreamFailure(node.id, node, failedDeps);
          localOutputs[node.id] = output;
          state.outputs[node.id] = output;
          state.outputOwners.set(node.id, executionId);
        }
        state.hadError = true;
        localResolved.add(node.id);
        localFailed.add(node.id);
        state.failedExecutionIds.add(executionId);
        await emitLifecycle(state, {
          type: 'node-upstream-failed',
          flowId: state.flow.id,
          nodeId: node.id,
          node,
          executionId,
          executionPath: [...executionPath, node.id],
          attempt: 0,
          startedAt: now,
          finishedAt: now,
          durationMs: 0,
          reason: 'upstream-failure',
          failedDependencies: failedDeps,
        });
        await persistFlowCheckpoint(state, 'failed');
        const index = pending.findIndex((candidate) => candidate.id === node.id);
        pending.splice(index, 1);
        continue;
      }

      if (state.completedExecutionIds.has(executionId)) {
        const now = new Date().toISOString();
        await emitLifecycle(state, {
          type: 'node-skipped',
          flowId: state.flow.id,
          nodeId: node.id,
          node,
          executionId,
          executionPath: [...executionPath, node.id],
          attempt: 0,
          startedAt: now,
          finishedAt: now,
          durationMs: 0,
          reason: 'checkpoint',
        });
        localResolved.add(node.id);
        localOutputs[node.id] = state.executionOutputs[executionId];
        const index = pending.findIndex((candidate) => candidate.id === node.id);
        pending.splice(index, 1);
        continue;
      }

      let completedOutcome: NodeExecutionOutcome | undefined;
      try {
        const outcome = await executeNodeWithRetry(
          state,
          node,
          [...executionPath, node.id],
          executionId,
          signal,
          nodeDeps,
          continueOnError ? undefined : onFatal,
        );
        completedOutcome = outcome;
        const output = outcome.output;
        const finishedAt = new Date().toISOString();
        await emitLifecycle(state, {
          type: 'node-complete',
          flowId: state.flow.id,
          nodeId: node.id,
          node,
          executionId,
          executionPath: [...executionPath, node.id],
          attempt: outcome.attempt,
          startedAt: outcome.startedAt,
          finishedAt,
          durationMs: Date.parse(finishedAt) - Date.parse(outcome.startedAt),
          output,
        });
        state.outputs[node.id] = output;
        state.outputOwners.set(node.id, executionId);
        state.executionOutputs[executionId] = output;
        state.executionOutputOrder.set(executionId, ++state.nextOutputOrder);
        state.completedExecutionIds.add(executionId);
        localOutputs[node.id] = output;
        localResolved.add(node.id);
        await persistFlowCheckpoint(state, 'completed');
      } catch (error) {
        const wrapped = wrapFlowError(state.flow.id, node.id, executionId, error);
        if (signal.aborted) {
          state.lastError = wrapped;
          throw wrapped;
        }
        state.hadError = true;
        state.lastError = wrapped;
        if (completedOutcome) {
          const finishedAt = new Date().toISOString();
          try {
            await emitLifecycle(state, {
              type: 'node-failed',
              flowId: state.flow.id,
              nodeId: node.id,
              node,
              executionId,
              executionPath: [...executionPath, node.id],
              attempt: completedOutcome.attempt,
              startedAt: completedOutcome.startedAt,
              finishedAt,
              durationMs: Date.parse(finishedAt) - Date.parse(completedOutcome.startedAt),
              error: wrapped,
              willRetry: false,
            });
          } catch {
            /* preserve the original completion-hook failure */
          }
        }
        localResolved.add(node.id);
        localFailed.add(node.id);
        state.failedExecutionIds.add(executionId);
        if (!continueOnError) {
          state.terminalError ??= wrapped;
          onFatal?.(wrapped);
          throw wrapped;
        }
        await persistFlowCheckpoint(state, 'failed', wrapped.message);
      }

      const index = pending.findIndex((candidate) => candidate.id === node.id);
      pending.splice(index, 1);
    }
  }

  return localOutputs;
}

async function executeNodeListConcurrent<TContext>(
  state: RunnerState<TContext>,
  nodes: FlowNode<TContext>[],
  executionPath: string[],
  runSubflow: RunSubflowFn,
  signal: AbortSignal,
  onFatal?: FatalHandler,
  continueOnError = state.options.continueOnError,
): Promise<Record<string, unknown>> {
  validateNodeIds(nodes, executionPath.join('/'));

  const nodeDeps = {
    executeNodeList: (
      s: RunnerState<TContext>,
      n: FlowNode<TContext>[],
      p: string[],
      sig?: AbortSignal,
      fatal?: FatalHandler,
      cont?: boolean,
    ) => executeNodeList(s, n, p, runSubflow, sig, fatal, cont),
    runSubflow,
  };

  const scopeId = executionPath.join('/');
  const entries = new Map<string, ScheduledNode<TContext>>(
    nodes.map((node, declarationIndex) => {
      const executionId = `${scopeId}/${node.id}`;
      return [
        executionId,
        {
          node,
          path: [...executionPath, node.id],
          executionId,
          dependencies: (node.dependsOn ?? []).map((id) => `${scopeId}/${id}`),
          status: 'pending',
          declarationIndex,
        },
      ];
    }),
  );
  const localOutputs: Record<string, unknown> = {};
  const active = new Set<Promise<void>>();
  const scope = createLinkedController(signal);
  const scopeSignal = scope.controller.signal;
  const sharedPool =
    state.options.admissionPriority && isAdmittableWorkerPool(state.options.workerPool)
      ? state.options.workerPool
      : undefined;
  if (sharedPool) setMaxListeners(0, scopeSignal);
  const hasControls = sharedPool !== undefined || nodes.some((node) => node.kind === 'fan-out');
  const concurrency = Number.isFinite(state.options.concurrency)
    ? Math.max(1, Math.floor(state.options.concurrency))
    : Number.POSITIVE_INFINITY;
  const finishedLeases: PriorityWorkerLease<unknown>[] = [];
  const releaseFinished = (): void => {
    for (const lease of finishedLeases.splice(0)) lease.release();
  };
  let closing = false;
  let notify: (() => void) | undefined;
  let resolved = 0;
  let firstFatalError: FlowExecutionError | undefined;

  const selectFatal = (error: FlowExecutionError): void => {
    if (firstFatalError) return;
    firstFatalError = error;
    state.hadError = true;
    state.lastError = error;
    onFatal?.(error);
    scope.controller.abort(error);
  };

  const markResolved = (entry: ScheduledNode<TContext>, status: 'completed' | 'failed'): void => {
    entry.status = status;
    resolved += 1;
  };
  const isResolved = (entry?: ScheduledNode<TContext>): boolean =>
    entry?.status === 'completed' || entry?.status === 'failed';
  const failedDepsFor = (entry: ScheduledNode<TContext>): string[] =>
    (entry.node.dependsOn ?? []).filter((_, i) => entries.get(entry.dependencies[i])?.status === 'failed');

  const saveLocalOutput = (entry: ScheduledNode<TContext>, output: unknown): void => {
    if (entry.isChild) return;
    localOutputs[entry.node.id] = output;
    state.outputs[entry.node.id] = output;
    state.outputOwners.set(entry.node.id, entry.executionId);
  };

  const processNode = async (entry: ScheduledNode<TContext>): Promise<void> => {
    if (scopeSignal.aborted) return;
    const { node, executionId, path: nodePath } = entry;
    try {
      const failedDeps = failedDepsFor(entry);
      if (failedDeps.length > 0) {
        const now = new Date().toISOString();
        const output = await state.options.hooks?.onUpstreamFailure?.(node.id, node, failedDeps);
        if (scopeSignal.aborted) return;
        if (output !== undefined) saveLocalOutput(entry, output);
        state.hadError = true;
        state.failedExecutionIds.add(executionId);
        await emitLifecycle(state, {
          type: 'node-upstream-failed',
          flowId: state.flow.id,
          nodeId: node.id,
          node,
          executionId,
          executionPath: nodePath,
          attempt: 0,
          startedAt: now,
          finishedAt: now,
          durationMs: 0,
          reason: 'upstream-failure',
          failedDependencies: failedDeps,
        });
        await persistFlowCheckpoint(state, 'failed');
        markResolved(entry, 'failed');
        return;
      }

      if (state.completedExecutionIds.has(executionId)) {
        const now = new Date().toISOString();
        await emitLifecycle(state, {
          type: 'node-skipped',
          flowId: state.flow.id,
          nodeId: node.id,
          node,
          executionId,
          executionPath: nodePath,
          attempt: 0,
          startedAt: now,
          finishedAt: now,
          durationMs: 0,
          reason: 'checkpoint',
        });
        if (!entry.isChild) localOutputs[node.id] = state.executionOutputs[executionId];
        markResolved(entry, 'completed');
        return;
      }

      let completedOutcome: NodeExecutionOutcome | undefined;
      try {
        if (entry.group) {
          const { children, outcome } = entry.group;
          completedOutcome = outcome;
          const failed = children.filter((child) => child.status === 'failed');
          if (failed.length > 0) {
            throw new FlowExecutionError(
              `Fan-out '${executionId}' has failed jobs: ${failed.map((child) => child.node.id).join(', ')}`,
              state.flow.id,
              node.id,
              executionId,
              failed.find((child) => child.error)?.error,
            );
          }
          completedOutcome = { ...outcome, output: joinFanOut(state, executionId) };
        } else {
          completedOutcome = await executeNodeWithRetry(
            state,
            node,
            nodePath,
            executionId,
            scopeSignal,
            nodeDeps,
            continueOnError ? undefined : selectFatal,
          );
          if (scopeSignal.aborted) return;
          if (node.kind === 'fan-out') {
            const jobs = completedOutcome.output as readonly FlowFanOutJob[];
            const children = jobs.map(
              (job): ScheduledNode<TContext> => ({
                node: {
                  kind: 'step',
                  id: job.key,
                  priority: job.priority,
                  dependsOn: job.dependsOn ? [...job.dependsOn] : undefined,
                  run: (ctx) => node.run(ctx, structuredClone(job)),
                },
                path: [...nodePath, job.key],
                executionId: `${executionId}/${job.key}`,
                dependencies: (job.dependsOn ?? []).map((key) => `${executionId}/${key}`),
                status: 'pending',
                declarationIndex: entry.declarationIndex,
                isChild: true,
              }),
            );
            for (const child of children) {
              if (entries.has(child.executionId)) throw new Error(`Duplicate execution ID '${child.executionId}'`);
            }
            entry.group = { outcome: completedOutcome, children };
            if (!state.fanOuts.has(executionId)) {
              state.fanOuts.set(executionId, jobs);
              await persistFlowCheckpoint(state, 'running');
            }
            if (scopeSignal.aborted) return;
            for (const child of children) entries.set(child.executionId, child);
            entry.status = 'pending';
            return;
          }
        }
        const { output, attempt, startedAt } = completedOutcome;
        const finishedAt = new Date().toISOString();
        await emitLifecycle(state, {
          type: 'node-complete',
          flowId: state.flow.id,
          nodeId: node.id,
          node,
          executionId,
          executionPath: nodePath,
          attempt,
          startedAt,
          finishedAt,
          durationMs: Date.parse(finishedAt) - Date.parse(startedAt),
          output,
        });
        if (scopeSignal.aborted) return;
        saveLocalOutput(entry, output);
        state.executionOutputs[executionId] = output;
        state.executionOutputOrder.set(executionId, ++state.nextOutputOrder);
        state.completedExecutionIds.add(executionId);
        await persistFlowCheckpoint(state, 'completed');
        markResolved(entry, 'completed');
      } catch (error) {
        const wrapped = wrapFlowError(state.flow.id, node.id, executionId, error);
        if (scopeSignal.aborted) return;
        state.hadError = true;
        state.lastError = wrapped;
        entry.error = wrapped;
        state.failedExecutionIds.add(executionId);
        if (!continueOnError) selectFatal(wrapped);
        if (completedOutcome) {
          const finishedAt = new Date().toISOString();
          try {
            await emitLifecycle(state, {
              type: 'node-failed',
              flowId: state.flow.id,
              nodeId: node.id,
              node,
              executionId,
              executionPath: nodePath,
              attempt: completedOutcome.attempt,
              startedAt: completedOutcome.startedAt,
              finishedAt,
              durationMs: Date.parse(finishedAt) - Date.parse(completedOutcome.startedAt),
              error: wrapped,
              willRetry: false,
            });
          } catch {
            /* preserve the original failure */
          }
        }
        if (continueOnError) await persistFlowCheckpoint(state, 'failed', wrapped.message);
        markResolved(entry, 'failed');
      }
    } catch (error) {
      if (!scopeSignal.aborted) selectFatal(wrapFlowError(state.flow.id, node.id, executionId, error));
    }
  };

  const scheduleWorker = (entry: ScheduledNode<TContext>): void => {
    const priority = state.options.admissionPriority?.(entry.node, state.context, entry.executionId);
    entry.status = 'scheduled';
    const work = async (): Promise<void> => {
      let lease: PriorityWorkerLease<unknown> | undefined;
      try {
        if (sharedPool) lease = await sharedPool.acquire(priority, scopeSignal);
        await processNode(entry);
      } catch (error) {
        if (!scopeSignal.aborted) selectFatal(wrapFlowError(state.flow.id, entry.node.id, entry.executionId, error));
      } finally {
        if (lease) {
          if (closing) lease.release();
          else finishedLeases.push(lease);
        }
      }
    };
    const job = work().finally(() => {
      active.delete(job);
      notify?.();
    });
    active.add(job);
  };

  try {
    while (resolved < entries.size && !scopeSignal.aborted) {
      const ready = [...entries.values()].filter(
        (entry) =>
          entry.status === 'pending' &&
          entry.dependencies.every((id) => isResolved(entries.get(id))) &&
          (!entry.group || entry.group.children.every(isResolved)),
      );
      if (!sharedPool) {
        ready.sort((a, b) => compareReadyNodes(state, a.node, b.node) || a.declarationIndex - b.declarationIndex);
      }

      const control =
        hasControls &&
        ready.find(
          (entry) =>
            entry.node.kind === 'fan-out' ||
            state.completedExecutionIds.has(entry.executionId) ||
            failedDepsFor(entry).length > 0,
        );
      if (control) {
        control.status = 'scheduled';
        await processNode(control);
        continue;
      }

      if (sharedPool) {
        sharedPool.batchAdmission(() => {
          for (const entry of ready) {
            if (scopeSignal.aborted) break;
            scheduleWorker(entry);
          }
          releaseFinished();
        });
      } else {
        for (const entry of ready) {
          if (active.size >= concurrency || scopeSignal.aborted) break;
          scheduleWorker(entry);
        }
      }
      if (active.size === 0) {
        if (scopeSignal.aborted) break;
        const unresolved = [...entries.values()]
          .filter((entry) => !isResolved(entry))
          .map((entry) => entry.node.id)
          .join(', ');
        throw new FlowCycleError(`No executable nodes remain in scope ${scopeId} (pending: ${unresolved})`);
      }

      await new Promise<void>((resolve) => {
        notify = resolve;
      });
      notify = undefined;
    }
  } catch (error) {
    scope.controller.abort(error);
    throw error;
  } finally {
    closing = true;
    try {
      if (sharedPool && finishedLeases.length > 0) sharedPool.batchAdmission(releaseFinished);
    } finally {
      await Promise.allSettled(active);
      scope.unlink();
    }
  }
  if (scopeSignal.aborted) {
    for (const { group, node, executionId, path, status } of entries.values()) {
      if (!group || status === 'completed' || status === 'failed') continue;
      const { attempt, startedAt } = group.outcome;
      const finishedAt = new Date().toISOString();
      try {
        await emitLifecycle(state, {
          type: 'node-cancelled',
          flowId: state.flow.id,
          nodeId: node.id,
          node,
          executionId,
          executionPath: path,
          attempt,
          startedAt,
          finishedAt,
          durationMs: Date.parse(finishedAt) - Date.parse(startedAt),
          reason: state.abortReason === 'timed-out' ? 'timed-out' : 'cancelled',
        });
      } catch {
        /* preserve the selected terminal outcome */
      }
    }
  }
  if (firstFatalError) {
    await persistFlowCheckpoint(state, 'failed', firstFatalError.message);
    throw firstFatalError;
  }
  return localOutputs;
}
