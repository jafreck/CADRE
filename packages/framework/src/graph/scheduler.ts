/**
 * Dynamic weighted ready-DAG scheduler with named concurrency lanes,
 * zero-slot control splicing (`branch`, `loop`, `expand`), lexical output
 * scoping, failure recovery, and prefix-tree checkpointing.
 *
 * @module graph/scheduler
 */

import { assertValidSegment, cloneJsonData } from './checkpoint.js';
import { analyzeWeightedDag } from './dag.js';
import {
  LanePool,
  type LaneState,
  type SlotLease,
} from './lane-pool.js';
import { executeWithRetry } from './retry.js';
import {
  buildRunResult,
  buildTaskContext,
  persistCheckpoint,
  resolveDepId,
  runWithOptionalTimeout,
  wrapGraphError,
  type ActiveRun,
  type LiveNode,
} from './run-context.js';
import {
  GraphCycleError,
  GraphError,
  GraphLoopExhaustionError,
  type BranchNode,
  type BranchResult,
  type DagNode,
  type DagNodeMetrics,
  type ExpandNode,
  type GraphDefinition,
  type GraphEvent,
  type GraphNode,
  type GraphRunOptions,
  type GraphRunResult,
  type GraphRunStatus,
  type LoopNode,
  type LoopResult,
  type NodeStatus,
  type ReadyTaskInfo,
  type RunCondition,
  type SchedulerOptions,
  type TaskNode,
} from './types.js';

export type { SlotLease };

const DEFAULT_METRICS: DagNodeMetrics = {
  weight: 1,
  criticalPathTail: 1,
  remainingSerialSteps: 1,
  downstreamIds: [],
  downstreamCount: 0,
};

export class Scheduler {
  private readonly pool: LanePool;

  constructor(options: SchedulerOptions = {}) {
    this.pool = new LanePool(options);
  }

  getLaneStats(lane = 'default'): { readonly capacity: number; readonly activeSlots: number; readonly queued: number } {
    return this.pool.getLaneStats(lane);
  }

  /** Acquire a slot directly from a scheduler lane (shares capacity with running graphs). */
  acquireSlot(options?: {
    readonly lane?: string;
    readonly weight?: number;
    readonly slots?: number;
    readonly signal?: AbortSignal;
  }): Promise<SlotLease> {
    return this.pool.acquireSlot(options);
  }

  /** Run a callback inside a bounded scheduler lane slot. */
  runSlot<T>(
    fn: () => T | Promise<T>,
    options?: { readonly lane?: string; readonly weight?: number; readonly slots?: number; readonly signal?: AbortSignal },
  ): Promise<T> {
    return this.pool.runSlot(fn, options);
  }

  /** Execute a `GraphDefinition` on this scheduler's weighted ready-DAG engine. */
  async run<TContext = Record<string, unknown>>(
    graph: GraphDefinition<TContext>,
    context: TContext,
    options: GraphRunOptions = {},
  ): Promise<GraphRunResult<TContext>> {
    assertValidSegment(graph.id, 'graph.id');
    const startedAt = new Date().toISOString();
    const controller = new AbortController();
    const normalController = new AbortController();
    const onGlobalAbort = (): void => {
      if (!normalController.signal.aborted) {
        normalController.abort(controller.signal.reason);
      }
    };
    controller.signal.addEventListener('abort', onGlobalAbort, { once: true });

    const run: ActiveRun<TContext> = {
      graph,
      context,
      options,
      onFailure: options.onFailure ?? 'fail-fast',
      startedAt,
      controller,
      normalController,
      nodes: new Map(),
      checkpointOutputs: {},
      checkpointDecisions: {},
      restoredStatuses: new Map(),
      checkpointWriteTail: Promise.resolve(),
      activeTasks: new Set(),
      activeControls: 0,
      batchHoldingControls: 0,
      nextDeclarationOrder: 0,
      failFastTriggered: false,
      firstError: undefined,
      hadError: false,
      settled: false,
      resolveDone: () => undefined,
      rejectDone: () => undefined,
    };

    // Validate & register top-level scope (checks segment names, duplicate IDs, dangling deps, cycles, lanes)
    this.registerScope(run, graph.nodes, [graph.id], undefined);

    // Load checkpoint if present
    if (options.checkpoint) {
      const saved = await options.checkpoint.load(graph.id);
      if (saved) {
        if (saved.graphId !== graph.id) {
          throw new Error(`Checkpoint graphId '${saved.graphId}' does not match '${graph.id}'`);
        }
        Object.assign(run.checkpointOutputs, saved.outputs);
        Object.assign(run.checkpointDecisions, saved.decisions);
        if (saved.metadata) run.checkpointMetadata = { ...saved.metadata };
      }
    }

    // Wire external abort signal
    let removeExternalAbort: (() => void) | undefined;
    if (options.signal) {
      if (options.signal.aborted) {
        run.abortReason = 'cancelled';
        controller.abort(options.signal.reason);
      } else {
        const onAbort = (): void => {
          if (controller.signal.aborted) return;
          run.abortReason = 'cancelled';
          controller.abort(options.signal!.reason);
        };
        options.signal.addEventListener('abort', onAbort, { once: true });
        removeExternalAbort = () => options.signal!.removeEventListener('abort', onAbort);
      }
    }

    // Wire graph-level timeout
    let timeoutHandle: ReturnType<typeof setTimeout> | undefined;
    if (options.timeoutMs !== undefined && options.timeoutMs > 0) {
      timeoutHandle = setTimeout(() => {
        if (controller.signal.aborted) return;
        run.abortReason = 'timed-out';
        controller.abort(new Error(`Graph '${graph.id}' timed out after ${options.timeoutMs}ms`));
      }, options.timeoutMs);
    }

    const cleanupBoundary = (): void => {
      if (timeoutHandle) {
        clearTimeout(timeoutHandle);
        timeoutHandle = undefined;
      }
      removeExternalAbort?.();
      removeExternalAbort = undefined;
      controller.signal.removeEventListener('abort', onGlobalAbort);
    };

    const donePromise = new Promise<void>((resolve, reject) => {
      run.resolveDone = resolve;
      run.rejectDone = reject;
    });

    try {
      this.recomputeMetrics(run);
      if (controller.signal.aborted) {
        run.settled = true;
        run.resolveDone();
      } else {
        this.scheduleFrontier(run);
      }
      await donePromise;
      await Promise.allSettled(run.activeTasks);
      cleanupBoundary();

      const status: GraphRunStatus = run.abortReason
        ? run.abortReason
        : run.hadError
          ? 'failed'
          : 'completed';
      await persistCheckpoint(run, status, run.firstError?.message);

      if (run.firstError && run.onFailure === 'fail-fast' && !run.abortReason) {
        throw run.firstError;
      }
      return buildRunResult(run, status);
    } catch (error) {
      controller.abort(error);
      await Promise.allSettled(run.activeTasks);
      cleanupBoundary();
      const wrapped = run.firstError ?? wrapGraphError(graph.id, 'graph', graph.id, error);
      const status: GraphRunStatus = run.abortReason ?? 'failed';
      await persistCheckpoint(run, status, wrapped.message);
      if (run.onFailure === 'fail-fast' && !run.abortReason) {
        throw wrapped;
      }
      return buildRunResult(run, status, wrapped);
    }
  }

  private signalForNode<TContext>(run: ActiveRun<TContext>, entry: LiveNode<TContext>): AbortSignal {
    return entry.inCleanupHandler ? run.controller.signal : run.normalController.signal;
  }

  private registerScope<TContext>(
    run: ActiveRun<TContext>,
    nodes: readonly GraphNode<TContext>[],
    scopePath: readonly string[],
    parentBarrier: string | undefined,
  ): string[] {
    const scopePrefix = scopePath.join('/');
    const parentInCleanup = parentBarrier !== undefined && Boolean(run.nodes.get(parentBarrier)?.inCleanupHandler);
    const seen = new Set<string>();
    const dagNodes: DagNode[] = [];
    const resolvedDepIds = new Map<string, string[]>();

    for (const node of nodes) {
      assertValidSegment(node.id, `node in scope '${scopePrefix}'`);
      if (seen.has(node.id)) {
        throw new Error(`Duplicate node id '${node.id}' in scope '${scopePrefix}'`);
      }
      seen.add(node.id);
      const depIds = (node.dependsOn ?? []).map(resolveDepId);
      resolvedDepIds.set(node.id, depIds);

      if (node.recover) {
        const cond = node.runWhen ?? 'all-succeeded';
        if (cond === 'all-succeeded') {
          throw new Error(
            `Node '${scopePrefix}/${node.id}' sets recover: true with runWhen: 'all-succeeded'; use runWhen: 'any-failed' or 'always'`,
          );
        }
        if (depIds.length === 0) {
          throw new Error(
            `Node '${scopePrefix}/${node.id}' sets recover: true without any dependencies to recover`,
          );
        }
      }

      if (node.kind === 'task') {
        const laneName = node.lane ?? 'default';
        const lane = this.pool.getLane(laneName);
        const slots = node.slots ?? 1;
        if (!Number.isInteger(slots) || slots < 0 || (slots > 0 && slots > lane.capacity)) {
          throw new RangeError(
            `Task '${scopePrefix}/${node.id}' slots (${slots}) must be 0 or an integer <= lane '${laneName}' capacity (${lane.capacity})`,
          );
        }
      }
      if (node.kind === 'loop' && (!Number.isInteger(node.maxIterations) || node.maxIterations < 0)) {
        throw new RangeError(`Loop '${scopePrefix}/${node.id}' maxIterations must be an integer >= 0`);
      }
      dagNodes.push({
        id: node.id,
        dependsOn: depIds,
        weight: node.weight ?? 1,
      });
    }

    // Validate edges and acyclicity within this scope immediately
    analyzeWeightedDag({ nodes: dagNodes, label: scopePrefix });

    const registeredPaths: string[] = [];
    for (const node of nodes) {
      const pathSegments = [...scopePath, node.id];
      const executionPath = pathSegments.join('/');
      if (run.nodes.has(executionPath)) {
        throw new Error(`Duplicate execution path '${executionPath}'`);
      }
      const depIds = resolvedDepIds.get(node.id) ?? [];
      const dependencies = depIds.map((dep) => `${scopePrefix}/${dep}`);
      const isCleanupNode = (node.runWhen ?? 'all-succeeded') !== 'all-succeeded';
      run.nodes.set(executionPath, {
        executionPath,
        pathSegments,
        scopePath,
        node,
        dependencies,
        parentBarrier,
        inCleanupHandler: parentInCleanup || isCleanupNode,
        declarationOrder: ++run.nextDeclarationOrder,
        status: 'pending',
        upstreamFailed: false,
        recovered: false,
      });
      registeredPaths.push(executionPath);
    }
    return registeredPaths;
  }

  private recomputeMetrics<TContext>(run: ActiveRun<TContext>): void {
    const activeNodes: DagNode[] = [];
    const activeSet = new Set<string>();
    for (const entry of run.nodes.values()) {
      if (entry.status === 'pending' || entry.status === 'running') {
        activeSet.add(entry.executionPath);
      }
    }
    if (activeSet.size === 0) return;

    for (const entry of run.nodes.values()) {
      if (!activeSet.has(entry.executionPath)) continue;
      const deps: string[] = [];
      for (const dep of entry.dependencies) {
        if (activeSet.has(dep)) deps.push(dep);
      }
      if (entry.activeChildren) {
        for (const childPath of entry.activeChildren) {
          if (activeSet.has(childPath)) deps.push(childPath);
        }
      }
      // Once a composite barrier has spliced children, its children carry the weight.
      const weight = entry.activeChildren !== undefined ? 0 : (entry.node.weight ?? 1);
      activeNodes.push({ id: entry.executionPath, dependsOn: deps, weight });
    }

    const analysis = analyzeWeightedDag({ nodes: activeNodes, label: run.graph.id, skipReadyOrder: true });
    for (const entry of run.nodes.values()) {
      const metrics = analysis.plan.nodes.get(entry.executionPath);
      if (!metrics) continue;
      entry.metrics = metrics;
      entry.exactTail = analysis.exactTails.get(entry.executionPath);
      entry.exactWeight = analysis.exactWeights.get(entry.executionPath);
      if (entry.waiter) {
        entry.waiter.info = { ...entry.waiter.info, metrics };
        entry.waiter.exactTail = entry.exactTail;
        entry.waiter.exactWeight = entry.exactWeight;
      }
    }
  }

  private isDependencySettled<TContext>(entry: LiveNode<TContext> | undefined): boolean {
    return entry !== undefined && (entry.status === 'completed' || entry.status === 'failed' || entry.status === 'skipped');
  }

  private evaluateRunCondition<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
  ): { readonly shouldRun: boolean; readonly upstreamFailed: boolean } {
    const deps = entry.dependencies.map((id) => run.nodes.get(id)!);
    const anyFailed = deps.some((d) => d.status === 'failed' || d.upstreamFailed);
    const anySkipped = deps.some((d) => d.status === 'skipped');
    const cond: RunCondition = entry.node.runWhen ?? 'all-succeeded';
    if (cond === 'always') return { shouldRun: true, upstreamFailed: anyFailed };
    if (cond === 'any-failed') return { shouldRun: anyFailed, upstreamFailed: anyFailed };
    return { shouldRun: !anyFailed && !anySkipped, upstreamFailed: anyFailed };
  }

  private hasPendingRecovery<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
  ): boolean {
    let current: LiveNode<TContext> | undefined = entry;
    while (current) {
      const visited = new Set<string>([current.executionPath]);
      const queue = [current.executionPath];
      while (queue.length > 0) {
        const path = queue.pop()!;
        for (const candidate of run.nodes.values()) {
          if (candidate.status !== 'pending' && candidate.status !== 'running') continue;
          if (!candidate.dependencies.includes(path)) continue;
          const cond = candidate.node.runWhen ?? 'all-succeeded';
          if (candidate.node.recover && (cond === 'any-failed' || cond === 'always')) {
            return true;
          }
          if (cond === 'all-succeeded' && !visited.has(candidate.executionPath)) {
            visited.add(candidate.executionPath);
            queue.push(candidate.executionPath);
          }
        }
      }
      current = current.parentBarrier ? run.nodes.get(current.parentBarrier) : undefined;
    }
    return false;
  }

  private markDependenciesRecovered<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
  ): void {
    const visited = new Set<string>();
    const queue = [...entry.dependencies];
    while (queue.length > 0) {
      const depPath = queue.pop()!;
      if (visited.has(depPath)) continue;
      visited.add(depPath);
      const dep = run.nodes.get(depPath);
      if (!dep) continue;
      if (dep.status === 'failed') {
        dep.recovered = true;
        const prefix = `${dep.executionPath}/`;
        for (const nested of run.nodes.values()) {
          if (nested.status === 'failed' && nested.executionPath.startsWith(prefix)) {
            nested.recovered = true;
          }
        }
      } else if (dep.status === 'skipped' && dep.upstreamFailed) {
        for (const upstream of dep.dependencies) {
          queue.push(upstream);
        }
      }
    }
  }

  private triggerFailFast<TContext>(run: ActiveRun<TContext>, error: GraphError): void {
    if (run.onFailure !== 'fail-fast' || run.failFastTriggered) return;
    run.failFastTriggered = true;
    run.hadError = true;
    run.firstError ??= error;
    if (!run.normalController.signal.aborted) {
      run.normalController.abort(error);
    }
  }

  private scheduleFrontier<TContext>(run: ActiveRun<TContext>): void {
    if (run.settled) return;
    if (run.controller.signal.aborted) {
      this.checkRunCompletion(run);
      return;
    }

    // Iteratively resolve skips, checkpoint restorations, zero-slot tasks, and
    // control nodes without recursive stack growth on large cascades.
    let progressed = true;
    while (progressed) {
      progressed = false;
      if (run.settled || run.controller.signal.aborted) break;

      for (const entry of run.nodes.values()) {
        if (entry.status !== 'pending') continue;
        const depsReady = entry.dependencies.every((id) => this.isDependencySettled(run.nodes.get(id)));
        if (!depsReady) continue;

        if (run.failFastTriggered && !entry.inCleanupHandler) {
          entry.status = 'skipped';
          entry.upstreamFailed = true;
          this.emitEventAsync(run, {
            type: 'node-skipped',
            graphId: run.graph.id,
            nodeId: entry.node.id,
            nodeKind: entry.node.kind,
            executionPath: entry.executionPath,
            attempt: 0,
            startedAt: new Date().toISOString(),
            finishedAt: new Date().toISOString(),
            durationMs: 0,
            reason: 'cancelled',
          });
          this.onChildSettled(run, entry);
          progressed = true;
          continue;
        }

        const { shouldRun, upstreamFailed } = this.evaluateRunCondition(run, entry);
        if (!shouldRun) {
          entry.status = 'skipped';
          entry.upstreamFailed = upstreamFailed;
          this.emitEventAsync(run, {
            type: 'node-skipped',
            graphId: run.graph.id,
            nodeId: entry.node.id,
            nodeKind: entry.node.kind,
            executionPath: entry.executionPath,
            attempt: 0,
            startedAt: new Date().toISOString(),
            finishedAt: new Date().toISOString(),
            durationMs: 0,
            reason: 'run-condition',
          });
          this.onChildSettled(run, entry);
          progressed = true;
          continue;
        }

        // Already completed in checkpoint
        if (Object.hasOwn(run.checkpointOutputs, entry.executionPath)) {
          entry.output = run.checkpointOutputs[entry.executionPath];
          entry.status = 'completed';
          if (entry.node.recover) {
            this.markDependenciesRecovered(run, entry);
          }
          this.emitEventAsync(run, {
            type: 'node-skipped',
            graphId: run.graph.id,
            nodeId: entry.node.id,
            nodeKind: entry.node.kind,
            executionPath: entry.executionPath,
            attempt: 0,
            startedAt: new Date().toISOString(),
            finishedAt: new Date().toISOString(),
            durationMs: 0,
            output: entry.output,
            reason: 'checkpoint',
          });
          this.onChildSettled(run, entry);
          progressed = true;
          continue;
        }

        if (entry.node.kind === 'task') {
          if ((entry.node.slots ?? 1) === 0) {
            this.launchZeroSlotTask(run, entry);
          }
        } else {
          this.launchControlNode(run, entry);
        }
      }
    }

    // Defer slotted task submission briefly while fast sibling control splices
    // expand the frontier in microtasks, without stalling on slow async I/O.
    if (!run.settled && !run.controller.signal.aborted && run.batchHoldingControls === 0) {
      const readyTasksByLane = new Map<string, LiveNode<TContext>[]>();
      for (const entry of run.nodes.values()) {
        if (entry.status !== 'pending' || entry.node.kind !== 'task') continue;
        if ((entry.node.slots ?? 1) === 0) continue;
        if (run.failFastTriggered && !entry.inCleanupHandler) continue;
        const depsReady = entry.dependencies.every((id) => this.isDependencySettled(run.nodes.get(id)));
        if (!depsReady) continue;
        const laneName = entry.node.lane ?? 'default';
        let list = readyTasksByLane.get(laneName);
        if (!list) {
          list = [];
          readyTasksByLane.set(laneName, list);
        }
        list.push(entry);
      }

      // Batch-submit all newly ready tasks per lane so the full frontier competes atomically
      for (const [laneName, entries] of readyTasksByLane) {
        const lane = this.pool.getLane(laneName);
        lane.batchDepth += 1;
        try {
          for (const entry of entries) {
            if (entry.status !== 'pending' || this.signalForNode(run, entry).aborted) continue;
            this.launchSlottedTask(run, entry, lane, laneName);
          }
        } finally {
          lane.batchDepth -= 1;
          this.pool.drainLane(lane);
        }
      }
    }

    this.checkRunCompletion(run);
  }

  private launchZeroSlotTask<TContext>(run: ActiveRun<TContext>, entry: LiveNode<TContext>): void {
    entry.status = 'running';
    const job = this.executeTaskBody(run, entry)
      .finally(() => {
        run.activeTasks.delete(job);
        this.scheduleFrontier(run);
      });
    run.activeTasks.add(job);
  }

  private launchSlottedTask<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
    lane: LaneState,
    laneName: string,
  ): void {
    const taskNode = entry.node as TaskNode<TContext>;
    const slots = taskNode.slots ?? 1;
    const nodeSignal = this.signalForNode(run, entry);
    entry.status = 'running';

    const info: ReadyTaskInfo = {
      graphId: run.graph.id,
      nodeId: taskNode.id,
      executionPath: entry.executionPath,
      lane: laneName,
      slots,
      weight: taskNode.weight ?? 1,
      metrics: entry.metrics ?? DEFAULT_METRICS,
      declarationOrder: entry.declarationOrder,
      metadata: taskNode.metadata,
    };

    let job!: Promise<void>;
    job = (async () => {
      let acquired = false;
      try {
        await this.pool.enqueueWaiter(lane, {
          slots,
          info,
          exactTail: entry.exactTail,
          exactWeight: entry.exactWeight,
          signal: nodeSignal,
          onCreated: (w) => {
            entry.waiter = w;
          },
        });
        entry.waiter = undefined;
        acquired = true;
        if (nodeSignal.aborted) {
          await this.handleNodeCancelled(run, entry, 0, new Date().toISOString());
          return;
        }
        await this.executeTaskBody(run, entry);
      } catch (err) {
        entry.waiter = undefined;
        if (nodeSignal.aborted) {
          await this.handleNodeCancelled(run, entry, 0, new Date().toISOString());
        } else {
          await this.failNode(run, entry, err, 0, new Date().toISOString());
        }
      } finally {
        run.activeTasks.delete(job);
        if (acquired) {
          // Atomic frontier handoff: enqueue newly ready successors BEFORE releasing our slot
          lane.batchDepth += 1;
          try {
            this.scheduleFrontier(run);
          } finally {
            lane.activeSlots -= slots;
            lane.batchDepth -= 1;
            this.pool.drainLane(lane);
          }
        } else {
          this.scheduleFrontier(run);
        }
      }
    })();

    run.activeTasks.add(job);
  }

  private async handleNodeCancelled<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
    attempt: number,
    startedAt: string,
  ): Promise<void> {
    await this.emitCancelled(run, entry, attempt, startedAt);
    if (run.failFastTriggered && !run.controller.signal.aborted && entry.status === 'running') {
      entry.status = 'skipped';
      entry.upstreamFailed = true;
      this.onChildSettled(run, entry);
    }
  }

  private async executeTaskBody<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
  ): Promise<void> {
    const taskNode = entry.node as TaskNode<TContext>;
    const nodeSignal = this.signalForNode(run, entry);
    const startedAt = new Date().toISOString();
    let finalAttempt = 1;

    await this.emitEvent(run, {
      type: 'node-start',
      graphId: run.graph.id,
      nodeId: taskNode.id,
      nodeKind: 'task',
      executionPath: entry.executionPath,
      attempt: 1,
      startedAt,
    });

    let completedValue: unknown;
    let succeeded = false;

    try {
      const outcome = await executeWithRetry(
        async (attempt) => {
          finalAttempt = attempt;
          return runWithOptionalTimeout(
            taskNode.timeoutMs,
            nodeSignal,
            run.graph.id,
            taskNode.id,
            entry.executionPath,
            (taskSignal) => {
              const ctx = buildTaskContext(run, entry, attempt, taskSignal, startedAt);
              return Promise.resolve(taskNode.run(ctx));
            },
          );
        },
        taskNode.retry,
        nodeSignal,
      );

      if (nodeSignal.aborted) {
        await this.handleNodeCancelled(run, entry, finalAttempt, startedAt);
        return;
      }

      completedValue = outcome.value;
      finalAttempt = outcome.attempt;
      succeeded = true;
    } catch (error) {
      if (nodeSignal.aborted) {
        await this.handleNodeCancelled(run, entry, finalAttempt, startedAt);
        return;
      }
      if (taskNode.onError) {
        try {
          const errObj = error instanceof Error ? error : new Error(String(error));
          const ctx = buildTaskContext(run, entry, finalAttempt, nodeSignal, startedAt);
          completedValue = await taskNode.onError(ctx, errObj);
          if (nodeSignal.aborted) {
            await this.handleNodeCancelled(run, entry, finalAttempt, startedAt);
            return;
          }
          succeeded = true;
        } catch (recoveryError) {
          await this.failNode(run, entry, recoveryError, finalAttempt, startedAt);
          return;
        }
      } else {
        await this.failNode(run, entry, error, finalAttempt, startedAt);
        return;
      }
    }

    if (succeeded) {
      try {
        await this.completeNode(run, entry, completedValue, finalAttempt, startedAt);
      } catch (persistError) {
        await this.failNode(run, entry, persistError, finalAttempt, startedAt);
      }
    }
  }

  private launchControlNode<TContext>(run: ActiveRun<TContext>, entry: LiveNode<TContext>): void {
    entry.status = 'running';
    const nodeSignal = this.signalForNode(run, entry);
    run.activeControls += 1;
    let holdingBatch = true;
    run.batchHoldingControls += 1;
    const releaseBatchHold = (reschedule: boolean): void => {
      if (!holdingBatch) return;
      holdingBatch = false;
      run.batchHoldingControls -= 1;
      if (reschedule && run.batchHoldingControls === 0) {
        this.scheduleFrontier(run);
      }
    };
    const batchReleaseTimer = setTimeout(() => releaseBatchHold(true), 0);
    batchReleaseTimer.unref();

    const startedAt = new Date().toISOString();

    let job!: Promise<void>;
    job = (async () => {
      try {
        await this.emitEvent(run, {
          type: 'node-start',
          graphId: run.graph.id,
          nodeId: entry.node.id,
          nodeKind: entry.node.kind,
          executionPath: entry.executionPath,
          attempt: 1,
          startedAt,
        });
        if (nodeSignal.aborted) {
          await this.handleNodeCancelled(run, entry, 1, startedAt);
          return;
        }

        switch (entry.node.kind) {
          case 'branch':
            await this.startBranch(run, entry, entry.node, startedAt);
            break;
          case 'expand':
            await this.startExpand(run, entry, entry.node, startedAt);
            break;
          case 'loop':
            await this.startLoop(run, entry, entry.node, startedAt);
            break;
        }
      } catch (err) {
        if (nodeSignal.aborted) {
          await this.handleNodeCancelled(run, entry, 1, startedAt);
        } else {
          await this.failNode(run, entry, err, 1, startedAt);
        }
      } finally {
        clearTimeout(batchReleaseTimer);
        releaseBatchHold(false);
        run.activeControls -= 1;
        run.activeTasks.delete(job);
        this.scheduleFrontier(run);
      }
    })();

    run.activeTasks.add(job);
  }

  private async startBranch<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
    node: BranchNode<TContext>,
    startedAt: string,
  ): Promise<void> {
    const nodeSignal = this.signalForNode(run, entry);
    let chosen: string | undefined;
    const saved = run.checkpointDecisions[entry.executionPath] as { case?: string | null } | undefined;
    if (saved && Object.hasOwn(saved, 'case')) {
      chosen = saved.case ?? undefined;
    } else {
      const ctx = buildTaskContext(run, entry, 1, nodeSignal, startedAt);
      const raw = await node.select(ctx);
      if (nodeSignal.aborted) {
        await this.handleNodeCancelled(run, entry, 1, startedAt);
        return;
      }
      chosen = typeof raw === 'boolean' ? (raw ? 'then' : 'else') : raw;
      run.checkpointDecisions[entry.executionPath] = { case: chosen ?? null };
      await persistCheckpoint(run, 'running');
    }

    entry.branchCase = chosen;
    if (chosen !== undefined && !Object.hasOwn(node.cases, chosen)) {
      const validCases = Object.keys(node.cases).join(', ') || 'none';
      throw new GraphError(
        `Unknown branch case '${chosen}' for branch '${node.id}' (valid cases: ${validCases})`,
        run.graph.id,
        node.id,
        entry.executionPath,
      );
    }
    const caseNodes = chosen !== undefined ? node.cases[chosen]! : [];
    if (caseNodes.length === 0) {
      const result: BranchResult = { branch: chosen, outputs: {} };
      await this.completeNode(run, entry, result, 1, startedAt);
      return;
    }

    assertValidSegment(chosen!, `branch case of '${entry.executionPath}'`);
    const childPaths = this.registerScope(run, caseNodes, [...entry.pathSegments, chosen!], entry.executionPath);
    entry.activeChildren = childPaths;
    this.recomputeMetrics(run);
  }

  private async startExpand<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
    node: ExpandNode<TContext>,
    startedAt: string,
  ): Promise<void> {
    const nodeSignal = this.signalForNode(run, entry);
    const ctx = buildTaskContext(run, entry, 1, nodeSignal, startedAt);
    let children: readonly GraphNode<TContext>[];

    if (node.discover && node.build) {
      let manifest: unknown;
      const saved = run.checkpointDecisions[entry.executionPath] as { manifest: unknown } | undefined;
      if (saved && Object.hasOwn(saved, 'manifest')) {
        manifest = cloneJsonData(saved.manifest);
      } else {
        manifest = cloneJsonData(await node.discover(ctx));
        if (nodeSignal.aborted) {
          await this.handleNodeCancelled(run, entry, 1, startedAt);
          return;
        }
        run.checkpointDecisions[entry.executionPath] = { manifest };
        await persistCheckpoint(run, 'running');
      }
      children = await node.build(cloneJsonData(manifest), ctx);
    } else {
      children = await node.plan!(ctx);
    }

    if (nodeSignal.aborted) {
      await this.handleNodeCancelled(run, entry, 1, startedAt);
      return;
    }
    if (children.length === 0) {
      await this.completeNode(run, entry, {}, 1, startedAt);
      return;
    }

    const childPaths = this.registerScope(run, children, entry.pathSegments, entry.executionPath);
    entry.activeChildren = childPaths;
    this.recomputeMetrics(run);
  }

  private async startLoop<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
    node: LoopNode<TContext>,
    startedAt: string,
  ): Promise<void> {
    const saved = run.checkpointDecisions[entry.executionPath] as {
      completedIterations?: number;
      outputs?: Record<string, unknown>[];
      needsUntilCheck?: boolean;
      lastChildStatuses?: Record<string, NodeStatus>;
    } | undefined;
    if (saved?.lastChildStatuses) {
      for (const [path, status] of Object.entries(saved.lastChildStatuses)) {
        run.restoredStatuses.set(path, status);
      }
    }
    entry.loopState = {
      iteration: saved?.completedIterations ?? 0,
      outputs: saved?.outputs ? [...saved.outputs] : [],
      converged: false,
    };
    await this.advanceLoop(run, entry, node, startedAt, Boolean(saved?.needsUntilCheck));
  }

  private async advanceLoop<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
    node: LoopNode<TContext>,
    startedAt: string,
    justFinishedIteration: boolean,
  ): Promise<void> {
    const state = entry.loopState!;
    const nodeSignal = this.signalForNode(run, entry);

    while (true) {
      if (nodeSignal.aborted) {
        await this.handleNodeCancelled(run, entry, 1, startedAt);
        return;
      }

      if (justFinishedIteration && node.until) {
        const untilScope = [...entry.pathSegments, `iter-${state.iteration}`];
        const ctx = buildTaskContext(run, entry, 1, nodeSignal, startedAt, untilScope);
        const done = await node.until(ctx, state.iteration);
        if (nodeSignal.aborted) {
          await this.handleNodeCancelled(run, entry, 1, startedAt);
          return;
        }
        if (done) {
          const result: LoopResult = {
            iterations: state.iteration,
            outputs: state.outputs,
            termination: 'until',
            converged: true,
            exhausted: false,
            skipped: false,
          };
          await this.completeNode(run, entry, result, 1, startedAt);
          return;
        }
        run.checkpointDecisions[entry.executionPath] = {
          completedIterations: state.iteration,
          outputs: state.outputs,
          needsUntilCheck: false,
        };
        await persistCheckpoint(run, 'running');
      }
      justFinishedIteration = false;

      if (state.iteration >= node.maxIterations) {
        let converged = false;
        let termination: LoopResult['termination'] = 'max-iterations';
        if (node.while) {
          const checkScope = state.iteration > 0
            ? [...entry.pathSegments, `iter-${state.iteration}`]
            : entry.scopePath;
          const ctx = buildTaskContext(run, entry, 1, nodeSignal, startedAt, checkScope);
          const shouldContinue = await node.while(ctx, state.iteration);
          if (nodeSignal.aborted) {
            await this.handleNodeCancelled(run, entry, 1, startedAt);
            return;
          }
          if (!shouldContinue) {
            converged = true;
            termination = 'while';
          }
        }
        const result: LoopResult = {
          iterations: state.iteration,
          outputs: state.outputs,
          termination,
          converged,
          exhausted: termination === 'max-iterations',
          skipped: state.iteration === 0 && converged,
        };
        if (node.requireConvergence && result.exhausted) {
          throw new GraphLoopExhaustionError(run.graph.id, node.id, entry.executionPath, result);
        }
        await this.completeNode(run, entry, result, 1, startedAt);
        return;
      }

      const prevScope = state.iteration > 0
        ? [...entry.pathSegments, `iter-${state.iteration}`]
        : entry.scopePath;
      if (node.while) {
        const ctx = buildTaskContext(run, entry, 1, nodeSignal, startedAt, prevScope);
        const shouldContinue = await node.while(ctx, state.iteration);
        if (nodeSignal.aborted) {
          await this.handleNodeCancelled(run, entry, 1, startedAt);
          return;
        }
        if (!shouldContinue) {
          const result: LoopResult = {
            iterations: state.iteration,
            outputs: state.outputs,
            termination: 'while',
            converged: true,
            exhausted: false,
            skipped: state.iteration === 0,
          };
          await this.completeNode(run, entry, result, 1, startedAt);
          return;
        }
      }

      const nextIter = state.iteration + 1;
      const bodyCtx = buildTaskContext(run, entry, 1, nodeSignal, startedAt, prevScope);
      const bodyNodes = typeof node.body === 'function'
        ? await node.body(state.iteration, bodyCtx)
        : node.body;
      if (nodeSignal.aborted) {
        await this.handleNodeCancelled(run, entry, 1, startedAt);
        return;
      }

      if (bodyNodes.length === 0) {
        state.outputs.push({});
        state.iteration = nextIter;
        run.checkpointDecisions[entry.executionPath] = {
          completedIterations: state.iteration,
          outputs: state.outputs,
          needsUntilCheck: true,
        };
        await persistCheckpoint(run, 'running');
        justFinishedIteration = true;
        continue;
      }

      const iterScope = [...entry.pathSegments, `iter-${nextIter}`];
      const childPaths = this.registerScope(run, bodyNodes, iterScope, entry.executionPath);
      entry.activeChildren = childPaths;
      this.recomputeMetrics(run);
      return;
    }
  }

  private onChildSettled<TContext>(run: ActiveRun<TContext>, child: LiveNode<TContext>): void {
    if (!child.parentBarrier) return;
    const barrier = run.nodes.get(child.parentBarrier);
    if (!barrier || barrier.status !== 'running' || !barrier.activeChildren) return;
    if (!barrier.activeChildren.every((p) => this.isDependencySettled(run.nodes.get(p)))) return;

    const children = barrier.activeChildren.map((p) => run.nodes.get(p)!);
    barrier.activeChildren = undefined;
    const failed = children.filter((c) => c.status === 'failed' && !c.recovered);

    run.activeControls += 1;
    let holdingBatch = true;
    run.batchHoldingControls += 1;
    const releaseBatchHold = (reschedule: boolean): void => {
      if (!holdingBatch) return;
      holdingBatch = false;
      run.batchHoldingControls -= 1;
      if (reschedule && run.batchHoldingControls === 0) {
        this.scheduleFrontier(run);
      }
    };
    const batchReleaseTimer = setTimeout(() => releaseBatchHold(true), 0);
    batchReleaseTimer.unref();

    const startedAt = new Date().toISOString();
    let job!: Promise<void>;
    job = (async () => {
      try {
        if (run.controller.signal.aborted) return;
        if (failed.length > 0) {
          const firstChildErr = failed.find((c) => c.error)?.error;
          const err = new GraphError(
            `${barrier.node.kind} '${barrier.node.id}' failed due to child failure: ${failed.map((c) => c.node.id).join(', ')}`,
            run.graph.id,
            barrier.node.id,
            barrier.executionPath,
            firstChildErr,
          );
          await this.failNode(run, barrier, err, 1, startedAt);
          return;
        }

        if (run.failFastTriggered && !barrier.inCleanupHandler) {
          await this.handleNodeCancelled(run, barrier, 1, startedAt);
          return;
        }

        const collected: Record<string, unknown> = {};
        const childStatuses: Record<string, NodeStatus> = {};
        for (const c of children) {
          childStatuses[c.executionPath] = c.status;
          if (c.status === 'completed') collected[c.node.id] = c.output;
        }

        if (barrier.node.kind === 'branch') {
          const result: BranchResult = { branch: barrier.branchCase, outputs: collected };
          await this.completeNode(run, barrier, result, 1, startedAt);
        } else if (barrier.node.kind === 'expand') {
          await this.completeNode(run, barrier, collected, 1, startedAt);
        } else if (barrier.node.kind === 'loop') {
          const loopState = barrier.loopState!;
          loopState.outputs.push(collected);
          loopState.iteration += 1;
          run.checkpointDecisions[barrier.executionPath] = {
            completedIterations: loopState.iteration,
            outputs: loopState.outputs,
            needsUntilCheck: true,
            lastChildStatuses: childStatuses,
          };
          await persistCheckpoint(run, 'running');
          await this.advanceLoop(run, barrier, barrier.node, startedAt, true);
        }
      } catch (err) {
        if (this.signalForNode(run, barrier).aborted) {
          await this.handleNodeCancelled(run, barrier, 1, startedAt);
        } else {
          await this.failNode(run, barrier, err, 1, startedAt);
        }
      } finally {
        clearTimeout(batchReleaseTimer);
        releaseBatchHold(false);
        run.activeControls -= 1;
        run.activeTasks.delete(job);
        this.scheduleFrontier(run);
      }
    })();

    run.activeTasks.add(job);
  }

  private async completeNode<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
    output: unknown,
    attempt: number,
    startedAt: string,
  ): Promise<void> {
    entry.output = output;
    entry.status = 'completed';
    if (entry.node.recover) {
      this.markDependenciesRecovered(run, entry);
    }
    run.checkpointOutputs[entry.executionPath] = output;
    await persistCheckpoint(run, 'running');
    const finishedAt = new Date().toISOString();
    await this.emitEvent(run, {
      type: 'node-complete',
      graphId: run.graph.id,
      nodeId: entry.node.id,
      nodeKind: entry.node.kind,
      executionPath: entry.executionPath,
      attempt,
      startedAt,
      finishedAt,
      durationMs: Math.max(0, Date.parse(finishedAt) - Date.parse(startedAt)),
      output,
    });
    this.onChildSettled(run, entry);
  }

  private async failNode<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
    error: unknown,
    attempt: number,
    startedAt: string,
  ): Promise<void> {
    const wrapped = wrapGraphError(run.graph.id, entry.node.id, entry.executionPath, error);
    entry.status = 'failed';
    entry.error = wrapped;

    const deferredForRecovery = this.hasPendingRecovery(run, entry);
    if (!deferredForRecovery) {
      run.hadError = true;
      run.firstError ??= wrapped;
    }

    const finishedAt = new Date().toISOString();
    await this.emitEvent(run, {
      type: 'node-failed',
      graphId: run.graph.id,
      nodeId: entry.node.id,
      nodeKind: entry.node.kind,
      executionPath: entry.executionPath,
      attempt,
      startedAt,
      finishedAt,
      durationMs: Math.max(0, Date.parse(finishedAt) - Date.parse(startedAt)),
      error: wrapped,
    });

    if (!deferredForRecovery && run.onFailure === 'fail-fast') {
      this.triggerFailFast(run, wrapped);
    }

    if (!run.controller.signal.aborted) {
      await persistCheckpoint(run, 'running', wrapped.message).catch(() => undefined);
      this.onChildSettled(run, entry);
    }
  }

  private async emitCancelled<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
    attempt: number,
    startedAt: string,
  ): Promise<void> {
    const finishedAt = new Date().toISOString();
    await this.emitEvent(run, {
      type: 'node-cancelled',
      graphId: run.graph.id,
      nodeId: entry.node.id,
      nodeKind: entry.node.kind,
      executionPath: entry.executionPath,
      attempt,
      startedAt,
      finishedAt,
      durationMs: Math.max(0, Date.parse(finishedAt) - Date.parse(startedAt)),
      reason: run.abortReason === 'timed-out' ? 'timed-out' : 'cancelled',
    });
  }

  private checkRunCompletion<TContext>(run: ActiveRun<TContext>): void {
    if (run.settled) return;
    if (run.activeTasks.size > 0 || run.activeControls > 0) return;

    if (run.controller.signal.aborted) {
      run.settled = true;
      run.resolveDone();
      return;
    }

    const remaining = [...run.nodes.values()].filter((n) => !this.isDependencySettled(n));
    if (remaining.length === 0) {
      // Ensure any failure whose recovery handler did not complete is reflected as a run error.
      for (const node of run.nodes.values()) {
        if (node.status === 'failed' && !node.recovered) {
          run.hadError = true;
          run.firstError ??= node.error;
        }
      }
      run.settled = true;
      run.resolveDone();
      return;
    }

    // No active tasks or controls, yet unresolved nodes remain -> deadlock/cycle
    run.settled = true;
    run.rejectDone(
      new GraphCycleError(
        `No executable nodes remain in graph '${run.graph.id}' (pending: ${remaining.map((n) => n.executionPath).join(', ')})`,
      ),
    );
  }

  private async emitEvent<TContext>(run: ActiveRun<TContext>, event: GraphEvent): Promise<void> {
    await run.options.onEvent?.(event);
  }

  private emitEventAsync<TContext>(run: ActiveRun<TContext>, event: GraphEvent): void {
    if (!run.options.onEvent) return;
    void Promise.resolve(run.options.onEvent(event)).catch(() => undefined);
  }
}
