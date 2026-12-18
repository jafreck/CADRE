import { setMaxListeners } from 'node:events';
import pLimit from 'p-limit';
import { isExecutionSegment, loadFanOuts, validateFanOutJobs } from './fan-out.js';
import { batchAdmission, PriorityWorkerPool, type PriorityWorkerLease } from './priority-worker-pool.js';
import {
  FlowCycleError,
  FlowExecutionError,
  FlowLoopExhaustionError,
  FlowTimeoutError,
  type FlowCheckpointSnapshot,
  type FlowDefinition,
  type FlowExecutionContext,
  type FlowFanOutJob,
  type FlowNode,
  type FlowLifecycleEvent,
  type FlowLoopResult,
  type FlowRunResult,
  type FlowRunnerOptions,
  type FlowRunStatus,
  type FlowWorkerPool,
} from './types.js';

interface RunnerState<TContext> {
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
    & Pick<FlowRunnerOptions<TContext>, 'checkpoint' | 'hooks' | 'timeoutMs' | 'signal' | 'executionPathPrefix' | 'readyNodeComparator' | 'workerPool' | 'admissionPriority'>
    & { concurrentNodes: boolean; serializeContext: boolean };
}

interface NodeExecutionOutcome {
  output: unknown;
  attempt: number;
  startedAt: string;
}

interface ScheduledNode<TContext> {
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

type FatalHandler = (error: FlowExecutionError) => void;

interface RetryStateSnapshot {
  outputs: Record<string, unknown>;
  outputOwners: Map<string, string>;
  executionOutputs: Record<string, unknown>;
  executionOutputOrder: Map<string, number>;
  completedExecutionIds: Set<string>;
  failedExecutionIds: Set<string>;
  hadError: boolean;
  lastError?: FlowExecutionError;
  terminalError?: FlowExecutionError;
}

export class FlowRunner<TContext = Record<string, unknown>> {
  constructor(private readonly defaults: FlowRunnerOptions<TContext> = {}) {}

  async run(flow: FlowDefinition<TContext>, context: TContext, options: FlowRunnerOptions<TContext> = {}): Promise<FlowRunResult<TContext>> {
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
    const hasFanOut = this.validateDefinition(flow, executionRoot, merged.concurrentNodes);
    if (merged.admissionPriority && (!merged.concurrentNodes || !(merged.workerPool instanceof PriorityWorkerPool) ||
        flow.nodes.some(node => !['step', 'gate', 'fan-out'].includes(node.kind)))) {
      throw new Error('admissionPriority requires concurrentNodes, a PriorityWorkerPool, and a flow of steps, gates, or fan-outs');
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

    await this.loadCheckpoint(state, hasFanOut);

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

    try {
      await this.executeNodeList(
        state,
        flow.nodes,
        state.executionRoot,
        controller.signal,
        error => { state.terminalError ??= error; },
      );
      closeCancellationBoundary();
      const finishedAt = new Date().toISOString();
      const status: FlowRunStatus = state.terminalError
        ? 'failed'
        : state.aborted
        ? (state.abortReason ?? 'cancelled')
        : state.hadError ? 'failed' : 'completed';
      await this.persistCheckpoint(state, status, state.lastError?.message);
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
      const wrapped = state.terminalError ?? this.wrapError(flow.id, 'flow', state.checkpointId, error);
      const status: FlowRunStatus = state.terminalError
        ? 'failed'
        : state.aborted
        ? (state.abortReason ?? 'cancelled')
        : 'failed';
      await this.persistCheckpoint(state, status, wrapped.message);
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

  private async loadCheckpoint(state: RunnerState<TContext>, hasFanOut: boolean): Promise<void> {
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
      if (this.isFanOutChild(state, executionId)) {
        if (!Object.hasOwn(state.executionOutputs, executionId)) state.executionOutputs[executionId] = undefined;
      } else if (nodeId && Object.hasOwn(snapshot.outputs, nodeId)) {
        state.outputOwners.set(nodeId, executionId);
      }
      if (state.fanOuts.has(executionId)) state.executionOutputs[executionId] = this.joinFanOut(state, executionId);
    }
    for (const [nodeId, executionId] of state.outputOwners) {
      if (state.fanOuts.has(executionId)) state.outputs[nodeId] = state.executionOutputs[executionId];
    }
    // Restore consumer-owned metadata from checkpoint if present
    if (snapshot.metadata !== undefined) {
      state.checkpointMetadata = { ...snapshot.metadata };
    }
    // Restore context from checkpoint only when serializeContext is enabled
    if (state.options.serializeContext && snapshot.context !== undefined) {
      state.context = snapshot.context;
    }
  }

  private async persistCheckpoint(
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

  private buildExecutionContext(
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
      getExecutionOutput: <T = unknown>(executionId: string): T | undefined => state.executionOutputs[executionId] as T | undefined,
      getCheckpointMetadata: <T = unknown>(key: string): T | undefined =>
        state.checkpointMetadata?.[key] as T | undefined,
      setCheckpointMetadata: (key: string, value: unknown): void => {
        state.checkpointMetadata = { ...(state.checkpointMetadata ?? {}), [key]: value };
      },
      flushCheckpoint: () => state.checkpointUnavailableReason
        ? Promise.reject(new Error(state.checkpointUnavailableReason))
        : this.persistCheckpoint(state, 'running'),
      getWorkerPool: <TPriority = number>(): FlowWorkerPool<TPriority> | undefined =>
        state.options.admissionPriority ? undefined : state.options.workerPool,
    };
  }

  private orderReadyNodes(
    state: RunnerState<TContext>,
    nodes: FlowNode<TContext>[],
  ): FlowNode<TContext>[] {
    return nodes.sort((a, b) => this.compareReadyNodes(state, a, b));
  }

  private compareReadyNodes(state: RunnerState<TContext>, a: FlowNode<TContext>, b: FlowNode<TContext>): number {
    const custom = state.options.readyNodeComparator;
    if (custom) return custom(a, b, state.context);
    const aPriority = a.priority ?? Number.POSITIVE_INFINITY;
    const bPriority = b.priority ?? Number.POSITIVE_INFINITY;
    return aPriority === bPriority ? 0 : aPriority < bPriority ? -1 : 1;
  }

  private async executeNodeList(
    state: RunnerState<TContext>,
    nodes: FlowNode<TContext>[],
    executionPath: string[],
    signal: AbortSignal = state.options.signal!,
    onFatal?: FatalHandler,
    continueOnError = state.options.continueOnError,
  ): Promise<Record<string, unknown>> {
    if (state.options.concurrentNodes) {
      return this.executeNodeListConcurrent(
        state, nodes, executionPath, signal, onFatal, continueOnError,
      );
    }
    return this.executeNodeListSequential(
      state, nodes, executionPath, signal, onFatal, continueOnError,
    );
  }

  // ── Sequential path (default — preserves declaration-order execution) ─────

  private async executeNodeListSequential(
    state: RunnerState<TContext>,
    nodes: FlowNode<TContext>[],
    executionPath: string[],
    signal: AbortSignal,
    onFatal?: FatalHandler,
    continueOnError = state.options.continueOnError,
  ): Promise<Record<string, unknown>> {
    this.validateNodeIds(nodes, executionPath.join('/'));

    const pending = [...nodes];
    const localResolved = new Set<string>();
    const localFailed = new Set<string>();
    const localOutputs: Record<string, unknown> = {};

    while (pending.length > 0) {
      // Check for abort
      if (signal.aborted) break;

      const ready = this.orderReadyNodes(state, pending.filter(
        (node) => (node.dependsOn ?? []).every((dependency) => localResolved.has(dependency)),
      ));

      if (ready.length === 0) {
        const unresolved = pending.map((node) => node.id).join(', ');
        throw new FlowCycleError(`No executable nodes remain in scope ${executionPath.join('/')} (pending: ${unresolved})`);
      }

      const ordered = state.options.readyNodeComparator || ready.some((node) => node.priority !== undefined)
        ? ready.slice(0, 1)
        : ready;
      for (const node of ordered) {
        if (signal.aborted) break;

        const executionId = `${executionPath.join('/')}/${node.id}`;

        // ── Upstream failure propagation ───────────────────────────────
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
          await this.emitLifecycle(state, {
            type: 'node-upstream-failed', flowId: state.flow.id, nodeId: node.id, node,
            executionId, executionPath: [...executionPath, node.id], attempt: 0,
            startedAt: now, finishedAt: now, durationMs: 0,
            reason: 'upstream-failure', failedDependencies: failedDeps,
          });
          await this.persistCheckpoint(state, 'failed');
          const index = pending.findIndex((candidate) => candidate.id === node.id);
          pending.splice(index, 1);
          continue;
        }

        if (state.completedExecutionIds.has(executionId)) {
          await state.options.hooks?.onNodeSkip?.(node.id, node);
          const now = new Date().toISOString();
          await this.emitLifecycle(state, {
            type: 'node-skipped', flowId: state.flow.id, nodeId: node.id, node,
            executionId, executionPath: [...executionPath, node.id], attempt: 0,
            startedAt: now, finishedAt: now, durationMs: 0, reason: 'checkpoint',
          });
          localResolved.add(node.id);
          localOutputs[node.id] = state.executionOutputs[executionId];
          const index = pending.findIndex((candidate) => candidate.id === node.id);
          pending.splice(index, 1);
          continue;
        }

        let completedOutcome: NodeExecutionOutcome | undefined;
        try {
          const outcome = await this.executeNodeWithRetry(
            state,
            node,
            [...executionPath, node.id],
            executionId,
            signal,
            continueOnError ? undefined : onFatal,
          );
          completedOutcome = outcome;
          const output = outcome.output;
          await state.options.hooks?.onNodeComplete?.(node.id, node, output);
          const finishedAt = new Date().toISOString();
          await this.emitLifecycle(state, {
            type: 'node-complete', flowId: state.flow.id, nodeId: node.id, node,
            executionId, executionPath: [...executionPath, node.id],
            attempt: outcome.attempt, startedAt: outcome.startedAt, finishedAt,
            durationMs: Date.parse(finishedAt) - Date.parse(outcome.startedAt), output,
          });
          state.outputs[node.id] = output;
          state.outputOwners.set(node.id, executionId);
          state.executionOutputs[executionId] = output;
          state.executionOutputOrder.set(executionId, ++state.nextOutputOrder);
          state.completedExecutionIds.add(executionId);
          localOutputs[node.id] = output;
          localResolved.add(node.id);
          await this.persistCheckpoint(state, 'completed');
        } catch (error) {
          const wrapped = this.wrapError(state.flow.id, node.id, executionId, error);
          if (signal.aborted) {
            state.lastError = wrapped;
            throw wrapped;
          }
          state.hadError = true;
          state.lastError = wrapped;
          if (completedOutcome) {
            const finishedAt = new Date().toISOString();
            try {
              await this.emitLifecycle(state, {
                type: 'node-failed', flowId: state.flow.id, nodeId: node.id, node,
                executionId, executionPath: [...executionPath, node.id],
                attempt: completedOutcome.attempt, startedAt: completedOutcome.startedAt,
                finishedAt,
                durationMs: Date.parse(finishedAt) - Date.parse(completedOutcome.startedAt),
                error: wrapped, willRetry: false,
              });
            } catch { /* preserve the original completion-hook failure */ }
          }
          localResolved.add(node.id);
          localFailed.add(node.id);
          state.failedExecutionIds.add(executionId);
          if (!continueOnError) {
            state.terminalError ??= wrapped;
            onFatal?.(wrapped);
            throw wrapped;
          }
          await this.persistCheckpoint(state, 'failed', wrapped.message);
        }

        const index = pending.findIndex((candidate) => candidate.id === node.id);
        pending.splice(index, 1);
      }
    }

    return localOutputs;
  }

  // ── Concurrent path (event-driven, fine-grained dep scheduling) ───────────

  private async executeNodeListConcurrent(
    state: RunnerState<TContext>,
    nodes: FlowNode<TContext>[],
    executionPath: string[],
    signal: AbortSignal,
    onFatal?: FatalHandler,
    continueOnError = state.options.continueOnError,
  ): Promise<Record<string, unknown>> {
    this.validateNodeIds(nodes, executionPath.join('/'));

    const scopeId = executionPath.join('/');
    const entries = new Map<string, ScheduledNode<TContext>>(nodes.map((node, declarationIndex) => {
      const executionId = `${scopeId}/${node.id}`;
      return [executionId, {
        node,
        path: [...executionPath, node.id],
        executionId,
        dependencies: (node.dependsOn ?? []).map(id => `${scopeId}/${id}`),
        status: 'pending',
        declarationIndex,
      }];
    }));
    const localOutputs: Record<string, unknown> = {};
    const active = new Set<Promise<void>>();
    const scope = this.createLinkedController(signal);
    const scopeSignal = scope.controller.signal;
    const sharedPool = state.options.admissionPriority
      ? state.options.workerPool as PriorityWorkerPool<unknown>
      : undefined;
    if (sharedPool) setMaxListeners(0, scopeSignal);
    const hasControls = sharedPool !== undefined || nodes.some(node => node.kind === 'fan-out');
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
          await this.emitLifecycle(state, {
            type: 'node-upstream-failed', flowId: state.flow.id, nodeId: node.id, node,
            executionId, executionPath: nodePath, attempt: 0,
            startedAt: now, finishedAt: now, durationMs: 0,
            reason: 'upstream-failure', failedDependencies: failedDeps,
          });
          await this.persistCheckpoint(state, 'failed');
          markResolved(entry, 'failed');
          return;
        }

        if (state.completedExecutionIds.has(executionId)) {
          await state.options.hooks?.onNodeSkip?.(node.id, node);
          const now = new Date().toISOString();
          await this.emitLifecycle(state, {
            type: 'node-skipped', flowId: state.flow.id, nodeId: node.id, node,
            executionId, executionPath: nodePath, attempt: 0,
            startedAt: now, finishedAt: now, durationMs: 0, reason: 'checkpoint',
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
            const failed = children.filter(child => child.status === 'failed');
            if (failed.length > 0) {
              throw new FlowExecutionError(
                `Fan-out '${executionId}' has failed jobs: ${failed.map(child => child.node.id).join(', ')}`,
                state.flow.id, node.id, executionId, failed.find(child => child.error)?.error,
              );
            }
            completedOutcome = { ...outcome, output: this.joinFanOut(state, executionId) };
          } else {
            completedOutcome = await this.executeNodeWithRetry(
              state, node, nodePath, executionId, scopeSignal, continueOnError ? undefined : selectFatal,
            );
            if (scopeSignal.aborted) return;
            if (node.kind === 'fan-out') {
              const jobs = completedOutcome.output as readonly FlowFanOutJob[];
              const children = jobs.map((job): ScheduledNode<TContext> => ({
                node: {
                  kind: 'step',
                  id: job.key,
                  priority: job.priority,
                  dependsOn: job.dependsOn ? [...job.dependsOn] : undefined,
                  run: ctx => node.run(ctx, structuredClone(job)),
                },
                path: [...nodePath, job.key],
                executionId: `${executionId}/${job.key}`,
                dependencies: (job.dependsOn ?? []).map(key => `${executionId}/${key}`),
                status: 'pending',
                declarationIndex: entry.declarationIndex,
                isChild: true,
              }));
              for (const child of children) {
                if (entries.has(child.executionId)) throw new Error(`Duplicate execution ID '${child.executionId}'`);
              }
              entry.group = { outcome: completedOutcome, children };
              if (!state.fanOuts.has(executionId)) {
                state.fanOuts.set(executionId, jobs);
                await this.persistCheckpoint(state, 'running');
              }
              if (scopeSignal.aborted) return;
              for (const child of children) entries.set(child.executionId, child);
              entry.status = 'pending';
              return;
            }
          }
          const { output, attempt, startedAt } = completedOutcome;
          await state.options.hooks?.onNodeComplete?.(node.id, node, output);
          if (scopeSignal.aborted) return;
          const finishedAt = new Date().toISOString();
          await this.emitLifecycle(state, {
            type: 'node-complete', flowId: state.flow.id, nodeId: node.id, node,
            executionId, executionPath: nodePath, attempt, startedAt, finishedAt,
            durationMs: Date.parse(finishedAt) - Date.parse(startedAt), output,
          });
          if (scopeSignal.aborted) return;
          saveLocalOutput(entry, output);
          state.executionOutputs[executionId] = output;
          state.executionOutputOrder.set(executionId, ++state.nextOutputOrder);
          state.completedExecutionIds.add(executionId);
          await this.persistCheckpoint(state, 'completed');
          markResolved(entry, 'completed');
        } catch (error) {
          const wrapped = this.wrapError(state.flow.id, node.id, executionId, error);
          if (scopeSignal.aborted) return;
          state.hadError = true;
          state.lastError = wrapped;
          entry.error = wrapped;
          state.failedExecutionIds.add(executionId);
          if (!continueOnError) selectFatal(wrapped);
          if (completedOutcome) {
            const finishedAt = new Date().toISOString();
            try {
              await this.emitLifecycle(state, {
                type: 'node-failed', flowId: state.flow.id, nodeId: node.id, node,
                executionId, executionPath: nodePath,
                attempt: completedOutcome.attempt, startedAt: completedOutcome.startedAt,
                finishedAt,
                durationMs: Date.parse(finishedAt) - Date.parse(completedOutcome.startedAt),
                error: wrapped, willRetry: false,
              });
            } catch { /* preserve the original failure */ }
          }
          if (continueOnError) await this.persistCheckpoint(state, 'failed', wrapped.message);
          markResolved(entry, 'failed');
        }
      } catch (error) {
        if (!scopeSignal.aborted) selectFatal(this.wrapError(state.flow.id, node.id, executionId, error));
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
          if (!scopeSignal.aborted) selectFatal(this.wrapError(state.flow.id, entry.node.id, entry.executionId, error));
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
        const ready = [...entries.values()].filter(entry => entry.status === 'pending' &&
          entry.dependencies.every(id => isResolved(entries.get(id))) &&
          (!entry.group || entry.group.children.every(isResolved)));
        if (!sharedPool) {
          ready.sort((a, b) => this.compareReadyNodes(state, a.node, b.node) || a.declarationIndex - b.declarationIndex);
        }

        const control = hasControls && ready.find(entry => entry.node.kind === 'fan-out' ||
          state.completedExecutionIds.has(entry.executionId) || failedDepsFor(entry).length > 0);
        if (control) {
          control.status = 'scheduled';
          await processNode(control);
          continue;
        }

        if (sharedPool) {
          // A completion can make higher-priority work ready. Submit the whole
          // frontier before handing its slot back to the pool's existing waiters.
          sharedPool[batchAdmission](() => {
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
          const unresolved = [...entries.values()].filter(entry => !isResolved(entry)).map(entry => entry.node.id).join(', ');
          throw new FlowCycleError(
            `No executable nodes remain in scope ${scopeId} (pending: ${unresolved})`,
          );
        }

        await new Promise<void>(resolve => { notify = resolve; });
        notify = undefined;
      }
    } catch (error) {
      scope.controller.abort(error);
      throw error;
    } finally {
      closing = true;
      try {
        if (sharedPool && finishedLeases.length > 0) sharedPool[batchAdmission](releaseFinished);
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
          await this.emitLifecycle(state, {
            type: 'node-cancelled', flowId: state.flow.id, nodeId: node.id, node,
            executionId, executionPath: path, attempt, startedAt, finishedAt,
            durationMs: Date.parse(finishedAt) - Date.parse(startedAt),
            reason: state.abortReason === 'timed-out' ? 'timed-out' : 'cancelled',
          });
        } catch { /* preserve the selected terminal outcome */ }
      }
    }
    if (firstFatalError) {
      await this.persistCheckpoint(state, 'failed', firstFatalError.message);
      throw firstFatalError;
    }
    return localOutputs;
  }

  // ── Per-node retry + timeout wrapper ───────────────────────────────────────

  private async executeNodeWithRetry(
    state: RunnerState<TContext>,
    node: FlowNode<TContext>,
    executionPath: string[],
    executionId: string,
    signal: AbortSignal,
    onFatal?: FatalHandler,
  ): Promise<NodeExecutionOutcome> {
    const maxAttempts = (node.retry?.maxAttempts ?? 0) + 1;
    const backoff = node.retry?.backoff ?? 'fixed';
    const baseDelay = node.retry?.delayMs ?? 1000;

    let lastError: unknown;
    for (let attemptIndex = 0; attemptIndex < maxAttempts; attemptIndex++) {
      const attempt = attemptIndex + 1;
      const retryState = this.captureRetryState(state);
      const attemptFatalHandler = attemptIndex === maxAttempts - 1 ? onFatal : undefined;
      if (signal.aborted) {
        throw new Error(`Flow aborted (${state.abortReason ?? 'cancelled'})`);
      }
      const startedAt = new Date().toISOString();
      try {
        await state.options.hooks?.onNodeStart?.(node.id, node);
        await this.emitLifecycle(state, {
          type: 'node-start', flowId: state.flow.id, nodeId: node.id, node,
          executionId, executionPath, attempt, startedAt,
        });
        if (signal.aborted) {
          throw new FlowExecutionError(
            `Flow aborted (${state.abortReason ?? 'cancelled'})`,
            state.flow.id, node.id, executionId, signal.reason,
          );
        }
        const output = await this.executeNodeWithTimeout(
          state, node, executionPath, executionId, attempt, signal, startedAt,
          attemptFatalHandler,
        );
        if (signal.aborted) throw new Error(`Flow aborted (${state.abortReason ?? 'cancelled'})`);
        return { output, attempt, startedAt };
      } catch (error) {
        lastError = error;
        const wrapped = this.wrapError(state.flow.id, node.id, executionId, error);
        const finishedAt = new Date().toISOString();
        if (signal.aborted) {
          await this.emitLifecycle(state, {
            type: 'node-cancelled', flowId: state.flow.id, nodeId: node.id, node,
            executionId, executionPath, attempt, startedAt, finishedAt,
            durationMs: Date.parse(finishedAt) - Date.parse(startedAt),
            error: wrapped,
            reason: state.abortReason === 'timed-out' ? 'timed-out' : 'cancelled',
          });
          throw wrapped;
        }
        const willRetry = attemptIndex < maxAttempts - 1;
        if (!willRetry) onFatal?.(wrapped);
        await this.emitLifecycle(state, {
          type: 'node-failed', flowId: state.flow.id, nodeId: node.id, node,
          executionId, executionPath, attempt, startedAt, finishedAt,
          durationMs: Date.parse(finishedAt) - Date.parse(startedAt),
          error: wrapped, willRetry,
          ...(wrapped instanceof FlowTimeoutError ? { reason: 'timed-out' as const } : {}),
        });
        if (willRetry) {
          this.restoreRetryState(state, retryState, executionId);
          await this.persistCheckpoint(state, 'running');
          const delay = backoff === 'exponential'
            ? baseDelay * Math.pow(2, attemptIndex)
            : backoff === 'linear'
              ? baseDelay * attempt
              : baseDelay;
          try {
            await this.waitForDelay(delay, signal);
          } catch (backoffError) {
            if (signal.aborted) {
              const cancellation = this.wrapError(
                state.flow.id, node.id, executionId, backoffError,
              );
              const cancelledAt = new Date().toISOString();
              await this.emitLifecycle(state, {
                type: 'node-cancelled', flowId: state.flow.id, nodeId: node.id, node,
                executionId, executionPath, attempt, startedAt, finishedAt: cancelledAt,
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

  private async executeNodeWithTimeout(
    state: RunnerState<TContext>,
    node: FlowNode<TContext>,
    executionPath: string[],
    executionId: string,
    attempt: number,
    signal: AbortSignal,
    startedAt: string,
    onFatal?: FatalHandler,
  ): Promise<unknown> {
    if (!node.timeoutMs || node.timeoutMs <= 0) {
      return this.executeNode(
        state, node, executionPath, executionId, attempt, signal, startedAt, onFatal,
      );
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
      const output = await this.executeNode(
        state, node, executionPath, executionId, attempt, controller.signal, startedAt, onFatal,
      );
      if (timedOut) {
        throw new FlowTimeoutError(
          `Node '${node.id}' timed out after ${node.timeoutMs}ms`,
          state.flow.id, node.id, executionId,
        );
      }
      return output;
    } catch (error) {
      if (timedOut) {
        throw new FlowTimeoutError(
          `Node '${node.id}' timed out after ${node.timeoutMs}ms`,
          state.flow.id, node.id, executionId, error,
        );
      }
      throw error;
    } finally {
      clearTimeout(timer);
      signal.removeEventListener('abort', onParentAbort);
    }
  }

  private async executeNode(
    state: RunnerState<TContext>,
    node: FlowNode<TContext>,
    executionPath: string[],
    executionId: string,
    attempt: number,
    signal: AbortSignal,
    startedAt: string,
    onFatal?: FatalHandler,
  ): Promise<unknown> {
    const context = this.buildExecutionContext(state, executionPath, executionId, attempt, signal, startedAt);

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
        const branchOutputs = await this.executeNodeList(
          state, branch, [...executionPath, branchKey], signal, onFatal, false,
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
          const loopCtx = this.buildExecutionContext(
            state, [...executionPath, `iteration-${iterations + 1}`],
            executionId, attempt, signal, startedAt,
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

          const iterationOutputs = await this.executeNodeList(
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
            const done = await node.until(this.buildExecutionContext(
              state, [...executionPath, `iteration-${iterations}`],
              executionId, attempt, signal, startedAt,
            ));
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
          const shouldContinue = await node.while(this.buildExecutionContext(
            state, [...executionPath, `iteration-${iterations + 1}`],
            executionId, attempt, signal, startedAt,
          ));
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
          const skipCtx = this.buildExecutionContext(
            state, executionPath, executionId, attempt, signal, startedAt,
          );
          const skipOutput = await node.onSkip?.(skipCtx);
          result.skipped = true;
          if (node.onSkip) result.skipOutput = skipOutput;
          await state.options.hooks?.onNodeSkip?.(node.id, node);
          const finishedAt = new Date().toISOString();
          await this.emitLifecycle(state, {
            type: 'node-skipped', flowId: state.flow.id, nodeId: node.id, node,
            executionId, executionPath, attempt, startedAt, finishedAt,
            durationMs: Date.parse(finishedAt) - Date.parse(startedAt), output: skipOutput,
          });
        }

        if (node.requireConvergence && result.exhausted) {
          throw new FlowLoopExhaustionError(state.flow.id, node.id, executionId, result);
        }
        return result;
      }
      case 'sequence': {
        // Expand sequence: auto-wire dependsOn to previous sibling
        const wiredNodes = node.nodes.map((child, index) => {
          if (index === 0) return child;
          const prev = node.nodes[index - 1];
          return {
            ...child,
            dependsOn: child.dependsOn ?? [prev.id],
          };
        });
        const seqOutputs = await this.executeNodeList(
          state, wiredNodes, executionPath, signal, onFatal, false,
        );
        return seqOutputs;
      }
      case 'parallel': {
        const entries = Object.entries(node.branches);
        const branchResults: Record<string, unknown> = {};
        const limit = pLimit(Math.max(1, Math.floor(node.concurrency ?? state.options.concurrency)));
        const scope = this.createLinkedController(signal);
        let hasFirstError = false;
        let firstError: unknown;
        const jobs = entries.map(([branchId, branchNodes]) => limit(async () => {
          if (scope.controller.signal.aborted) return;
          try {
            const result = await this.executeNodeList(
              state,
              branchNodes,
              [...executionPath, branchId],
              scope.controller.signal,
              error => {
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
              onFatal?.(this.wrapError(state.flow.id, node.id, executionId, error));
              scope.controller.abort(error);
            }
          }
        }));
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
        const scope = this.createLinkedController(signal);
        let hasFirstError = false;
        let firstError: unknown;
        const results = new Array<unknown>(items.length);
        const jobs = items.map((item, index) => mapLimit(async () => {
          if (scope.controller.signal.aborted) return;
          try {
            const itemCtx = this.buildExecutionContext(
              state, [...executionPath, `item-${index}`],
              `${executionId}/item-${index}`, attempt, scope.controller.signal, startedAt,
            );
            const output = await node.do(itemCtx, item, index);
            if (!scope.controller.signal.aborted) results[index] = output;
          } catch (error) {
            if (!hasFirstError) {
              hasFirstError = true;
              firstError = error;
              onFatal?.(this.wrapError(state.flow.id, node.id, executionId, error));
              scope.controller.abort(error);
            }
          }
        }));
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
          checkpointUnavailableReason: state.checkpointUnavailableReason ?? (state.options.checkpoint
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
            tryOutput = await this.executeNodeList(
              catchState, node.try, [...executionPath, 'try'], signal, undefined, false,
            );
          } catch (error) {
            if (signal.aborted) throw error;
            caughtError = error instanceof Error ? error : new Error(String(error));
            const catchCtx = this.buildExecutionContext(
              state, [...executionPath, 'catch'], executionId, attempt, signal, startedAt,
            );
            tryOutput = await node.catch(catchCtx, caughtError);
          }
        } finally {
          if (node.finally) {
            // Cleanup receives a fresh non-aborted scope so it can release
            // resources after cancellation without starting recovery work.
            await this.executeNodeList(
              state, node.finally, [...executionPath, 'finally'], new AbortController().signal,
              onFatal,
              false,
            );
          }
        }
        return { output: tryOutput, caught: caughtError?.message };
      }
      case 'subflow': {
        const childFlow = typeof node.flow === 'function'
          ? await node.flow(context)
          : node.flow;
        const childContext = await node.contextMap(context);
        const childRunner = new FlowRunner();
        const configuredChildOptions = typeof node.runnerOptions === 'function'
          ? await node.runnerOptions(context)
          : (node.runnerOptions ?? {});
        const childOptions: FlowRunnerOptions = { ...configuredChildOptions };
        if (childOptions.workerPool === undefined && state.options.workerPool) {
          childOptions.workerPool = state.options.workerPool;
        }
        const combinedSignal = this.combineSignals([signal, childOptions.signal]);
        childOptions.signal = combinedSignal.signal;
        childOptions.executionPathPrefix = executionPath;
        // Inherit continueOnError from parent when not explicitly set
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
        let result;
        try {
          result = await childRunner.run(childFlow, childContext, childOptions);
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

  private createLinkedController(parent: AbortSignal): {
    controller: AbortController;
    unlink: () => void;
  } {
    const controller = new AbortController();
    const onAbort = (): void => controller.abort(parent.reason);
    if (parent.aborted) controller.abort(parent.reason);
    else parent.addEventListener('abort', onAbort, { once: true });
    return {
      controller,
      unlink: () => parent.removeEventListener('abort', onAbort),
    };
  }

  private captureRetryState(state: RunnerState<TContext>): RetryStateSnapshot {
    return {
      outputs: { ...state.outputs },
      outputOwners: new Map(state.outputOwners),
      executionOutputs: { ...state.executionOutputs },
      executionOutputOrder: new Map(state.executionOutputOrder),
      completedExecutionIds: new Set(state.completedExecutionIds),
      failedExecutionIds: new Set(state.failedExecutionIds),
      hadError: state.hadError,
      lastError: state.lastError,
      terminalError: state.terminalError,
    };
  }

  private isFanOutChild(state: RunnerState<TContext>, executionId: string): boolean {
    return state.fanOuts.has(executionId.slice(0, executionId.lastIndexOf('/')));
  }

  private joinFanOut(state: RunnerState<TContext>, executionId: string): Record<string, unknown> {
    return Object.fromEntries(state.fanOuts.get(executionId)!.map(({ key }) =>
      [key, state.executionOutputs[`${executionId}/${key}`]],
    ));
  }

  private restoreRetryState(
    state: RunnerState<TContext>,
    snapshot: RetryStateSnapshot,
    executionId: string,
  ): void {
    const prefix = `${executionId}/`;
    const isAttemptLocal = (id: string): boolean => id === executionId || id.startsWith(prefix);
    const affectedStepIds = new Set<string>();

    for (const id of [
      ...state.completedExecutionIds,
      ...state.failedExecutionIds,
      ...Object.keys(state.executionOutputs),
      ...snapshot.completedExecutionIds,
      ...snapshot.failedExecutionIds,
      ...Object.keys(snapshot.executionOutputs),
    ]) {
      if (isAttemptLocal(id) && !this.isFanOutChild(state, id)) {
        const stepId = id.split('/').at(-1);
        if (stepId) affectedStepIds.add(stepId);
      }
    }

    for (const id of [...state.completedExecutionIds]) {
      if (isAttemptLocal(id)) state.completedExecutionIds.delete(id);
    }
    for (const id of snapshot.completedExecutionIds) {
      if (isAttemptLocal(id)) state.completedExecutionIds.add(id);
    }
    for (const id of [...state.failedExecutionIds]) {
      if (isAttemptLocal(id)) state.failedExecutionIds.delete(id);
    }
    for (const id of snapshot.failedExecutionIds) {
      if (isAttemptLocal(id)) state.failedExecutionIds.add(id);
    }
    for (const id of Object.keys(state.executionOutputs)) {
      if (isAttemptLocal(id)) {
        delete state.executionOutputs[id];
        state.executionOutputOrder.delete(id);
      }
    }
    for (const [id, output] of Object.entries(snapshot.executionOutputs)) {
      if (isAttemptLocal(id)) {
        state.executionOutputs[id] = output;
        const order = snapshot.executionOutputOrder.get(id);
        if (order !== undefined) state.executionOutputOrder.set(id, order);
      }
    }

    for (const stepId of affectedStepIds) {
      const currentOwner = state.outputOwners.get(stepId);
      if (currentOwner && !isAttemptLocal(currentOwner)) continue;
      const snapshotOwner = snapshot.outputOwners.get(stepId);
      if (snapshotOwner && Object.prototype.hasOwnProperty.call(snapshot.outputs, stepId)) {
        state.outputs[stepId] = snapshot.outputs[stepId];
        state.outputOwners.set(stepId, snapshotOwner);
      } else {
        const survivingOwner = [...state.completedExecutionIds]
          .filter(id => id.split('/').at(-1) === stepId && !this.isFanOutChild(state, id) && Object.hasOwn(state.executionOutputs, id))
          .sort((left, right) =>
            (state.executionOutputOrder.get(right) ?? 0) - (state.executionOutputOrder.get(left) ?? 0),
          )[0];
        if (survivingOwner) {
          state.outputs[stepId] = state.executionOutputs[survivingOwner];
          state.outputOwners.set(stepId, survivingOwner);
        } else {
          delete state.outputs[stepId];
          state.outputOwners.delete(stepId);
        }
      }
    }

    state.hadError = snapshot.hadError || state.failedExecutionIds.size > 0;
    if (state.lastError && isAttemptLocal(state.lastError.executionId)) {
      state.lastError = snapshot.lastError;
    }
    if (state.terminalError && isAttemptLocal(state.terminalError.executionId)) {
      state.terminalError = snapshot.terminalError;
    }
  }

  private combineSignals(signals: Array<AbortSignal | undefined>): {
    signal: AbortSignal;
    dispose: () => void;
  } {
    const controller = new AbortController();
    const cleanups: Array<() => void> = [];
    for (const signal of signals) {
      if (!signal) continue;
      if (signal.aborted) {
        controller.abort(signal.reason);
        break;
      }
      const onAbort = (): void => controller.abort(signal.reason);
      signal.addEventListener('abort', onAbort, { once: true });
      cleanups.push(() => signal.removeEventListener('abort', onAbort));
    }
    return {
      signal: controller.signal,
      dispose: () => cleanups.forEach(cleanup => cleanup()),
    };
  }

  private async waitForDelay(delayMs: number, signal: AbortSignal): Promise<void> {
    if (signal.aborted) throw new Error('Flow aborted during retry backoff');
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => {
        signal.removeEventListener('abort', onAbort);
        resolve();
      }, delayMs);
      const onAbort = (): void => {
        clearTimeout(timer);
        reject(new Error('Flow aborted during retry backoff'));
      };
      signal.addEventListener('abort', onAbort, { once: true });
    });
  }

  private async emitLifecycle(
    state: RunnerState<TContext>,
    event: FlowLifecycleEvent<TContext>,
  ): Promise<void> {
    await state.options.hooks?.onEvent?.(event);
  }

  private validateDefinition(flow: FlowDefinition<TContext>, root: string[], concurrentNodes: boolean): boolean {
    const allNodeIds = new Set<string>();
    const danglingRefs: Array<{ nodeId: string; missingDep: string }> = [];
    const scopes: Array<{ items: FlowNode<TContext>[]; path: string[] }> = [];
    let hasFanOut = false;

    const collectIds = (items: FlowNode<TContext>[], path: string[], inCatchTry = false): void => {
      scopes.push({ items, path });
      for (const node of items) {
        allNodeIds.add(node.id);
        const nodePath = [...path, node.id];
        switch (node.kind) {
          case 'fan-out':
            hasFanOut = true;
            if (!concurrentNodes || inCatchTry) {
              throw new Error(`Fan-out '${nodePath.join('/')}' requires concurrentNodes and cannot run in a catchError try scope`);
            }
            if ((node.dependsOn ?? []).some(id => !items.some(candidate => candidate.id === id))) {
              throw new FlowCycleError(`Fan-out '${nodePath.join('/')}' dependsOn must name sibling nodes`);
            }
            break;
          case 'conditional':
            collectIds(node.then, [...nodePath, 'then'], inCatchTry);
            if (node.else) collectIds(node.else, [...nodePath, 'else'], inCatchTry);
            break;
          case 'loop':
            collectIds(node.do, [...nodePath, 'iteration-1'], inCatchTry);
            break;
          case 'sequence':
            collectIds(node.nodes, nodePath, inCatchTry);
            break;
          case 'parallel':
            for (const [key, branch] of Object.entries(node.branches)) collectIds(branch, [...nodePath, key], inCatchTry);
            break;
          case 'catch':
            collectIds(node.try, [...nodePath, 'try'], true);
            if (node.finally) collectIds(node.finally, [...nodePath, 'finally'], inCatchTry);
            break;
        }
        // subflow nodes are opaque — child node IDs are not in parent scope
      }
    };
    collectIds(flow.nodes, root);

    for (const { items, path } of scopes) {
      if (hasFanOut) {
        this.validateNodeIds(items, path.join('/'));
        for (const segment of [...path, ...items.map(node => node.id)]) {
          if (!isExecutionSegment(segment)) throw new Error(`Invalid execution path segment '${segment}' in flow '${flow.id}' with fan-out`);
        }
      }
      for (const node of items) {
        for (const dep of node.dependsOn ?? []) {
          if (!allNodeIds.has(dep)) {
            danglingRefs.push({ nodeId: node.id, missingDep: dep });
          }
        }
      }
    }

    if (danglingRefs.length > 0) {
      const details = danglingRefs.map((r) => `node '${r.nodeId}' depends on non-existent '${r.missingDep}'`).join('; ');
      throw new FlowCycleError(`Invalid dependsOn references in flow '${flow.id}': ${details}`);
    }
    return hasFanOut;
  }

  private validateNodeIds(nodes: FlowNode<TContext>[], scope: string): void {
    const seen = new Set<string>();
    for (const node of nodes) {
      if (seen.has(node.id)) {
        throw new Error(`Duplicate node id '${node.id}' in scope ${scope}`);
      }
      if (node.priority !== undefined && !Number.isFinite(node.priority)) {
        throw new Error(`Node '${node.id}' priority must be finite in scope ${scope}`);
      }
      seen.add(node.id);
    }
  }

  private wrapError(flowId: string, nodeId: string, executionId: string, error: unknown): FlowExecutionError {
    if (error instanceof FlowExecutionError) {
      return error;
    }
    const message = error instanceof Error ? error.message : String(error);
    return new FlowExecutionError(message, flowId, nodeId, executionId, error);
  }
}
