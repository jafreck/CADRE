/**
 * Dynamic weighted ready-DAG scheduler with named concurrency lanes,
 * zero-slot control splicing (`branch`, `loop`, `expand`), lexical output
 * scoping, and prefix-tree checkpointing.
 *
 * @module graph/scheduler
 */

import { assertValidSegment, cloneJsonData } from './checkpoint.js';
import { analyzeWeightedDag } from './dag.js';
import { executeWithRetry } from './retry.js';
import {
  GraphCycleError,
  GraphError,
  GraphLoopExhaustionError,
  GraphTimeoutError,
  type BranchNode,
  type BranchResult,
  type DagNode,
  type DagNodeMetrics,
  type ExpandNode,
  type GraphCheckpoint,
  type GraphDefinition,
  type GraphEvent,
  type GraphNode,
  type GraphRunOptions,
  type GraphRunResult,
  type GraphRunStatus,
  type LoopNode,
  type LoopResult,
  type NodeStatus,
  type ReadyTaskComparator,
  type ReadyTaskInfo,
  type RunCondition,
  type SchedulerOptions,
  type TaskContext,
  type TaskNode,
} from './types.js';

interface LaneWaiter {
  readonly lane: string;
  readonly slots: number;
  info: ReadyTaskInfo;
  exactTail?: bigint;
  exactWeight?: bigint;
  readonly signal: AbortSignal;
  onAbort?: () => void;
  granted: boolean;
  grant(): void;
  abort(error: Error): void;
}

interface LaneState {
  readonly capacity: number;
  activeSlots: number;
  batchDepth: number;
  readonly waiters: LaneWaiter[];
}

export interface SlotLease {
  release(): void;
}

interface LiveNode<TContext> {
  readonly executionPath: string;
  readonly pathSegments: readonly string[];
  readonly scopePath: readonly string[];
  readonly node: GraphNode<TContext>;
  readonly dependencies: readonly string[];
  readonly parentBarrier?: string;
  readonly declarationOrder: number;
  status: NodeStatus;
  upstreamFailed: boolean;
  output?: unknown;
  error?: GraphError;
  metrics?: DagNodeMetrics;
  exactTail?: bigint;
  exactWeight?: bigint;
  activeChildren?: string[];
  branchCase?: string;
  loopState?: {
    iteration: number;
    outputs: Record<string, unknown>[];
    converged: boolean;
  };
  waiter?: LaneWaiter;
}

interface ActiveRun<TContext> {
  readonly graph: GraphDefinition<TContext>;
  readonly context: TContext;
  readonly options: GraphRunOptions;
  readonly onFailure: 'fail-fast' | 'continue';
  readonly startedAt: string;
  readonly controller: AbortController;
  readonly nodes: Map<string, LiveNode<TContext>>;
  readonly checkpointOutputs: Record<string, unknown>;
  readonly checkpointDecisions: Record<string, unknown>;
  checkpointMetadata?: Record<string, unknown>;
  checkpointWriteTail: Promise<void>;
  readonly activeTasks: Set<Promise<void>>;
  activeControls: number;
  batchHoldingControls: number;
  nextDeclarationOrder: number;
  abortReason?: 'cancelled' | 'timed-out';
  firstError?: GraphError;
  hadError: boolean;
  settled: boolean;
  resolveDone: () => void;
  rejectDone: (err: unknown) => void;
}

const DEFAULT_METRICS: DagNodeMetrics = {
  weight: 1,
  criticalPathTail: 1,
  remainingSerialSteps: 1,
  downstreamIds: [],
  downstreamCount: 0,
};

function normalizeCapacity(value: number | undefined): number {
  if (value === undefined || value === Number.POSITIVE_INFINITY) return Number.POSITIVE_INFINITY;
  if (!Number.isFinite(value) || value < 1) {
    throw new RangeError(`Scheduler lane capacity must be >= 1 or Infinity (received ${value})`);
  }
  return Math.floor(value);
}

function abortError(signal: AbortSignal): Error {
  if (signal.reason instanceof Error) return signal.reason;
  const err = new Error('Scheduler operation aborted');
  err.name = 'AbortError';
  return err;
}

function wrapGraphError(
  graphId: string,
  nodeId: string,
  executionPath: string,
  error: unknown,
): GraphError {
  if (error instanceof GraphError) return error;
  const message = error instanceof Error ? error.message : String(error);
  return new GraphError(message, graphId, nodeId, executionPath, error);
}

function compareWaiters(
  a: LaneWaiter,
  b: LaneWaiter,
  custom?: ReadyTaskComparator,
): number {
  if (custom) {
    const cmp = custom(a.info, b.info);
    if (cmp !== 0) return cmp;
    return a.info.declarationOrder - b.info.declarationOrder;
  }
  if (
    a.info.graphId === b.info.graphId
    && a.exactTail !== undefined
    && b.exactTail !== undefined
    && a.exactTail !== b.exactTail
  ) {
    return a.exactTail > b.exactTail ? -1 : 1;
  }
  const tailDiff = b.info.metrics.criticalPathTail - a.info.metrics.criticalPathTail;
  if (tailDiff !== 0) return tailDiff < 0 ? -1 : 1;
  const serialDiff = b.info.metrics.remainingSerialSteps - a.info.metrics.remainingSerialSteps;
  if (serialDiff !== 0) return serialDiff;
  const downDiff = b.info.metrics.downstreamCount - a.info.metrics.downstreamCount;
  if (downDiff !== 0) return downDiff;
  if (
    a.info.graphId === b.info.graphId
    && a.exactWeight !== undefined
    && b.exactWeight !== undefined
    && a.exactWeight !== b.exactWeight
  ) {
    return a.exactWeight > b.exactWeight ? -1 : 1;
  }
  const weightDiff = b.info.weight - a.info.weight;
  if (weightDiff !== 0) return weightDiff < 0 ? -1 : 1;
  return a.info.declarationOrder - b.info.declarationOrder;
}

export class Scheduler {
  private readonly lanes = new Map<string, LaneState>();
  private readonly compareReady?: ReadyTaskComparator;
  private externalSeq = 0;

  constructor(options: SchedulerOptions = {}) {
    this.compareReady = options.compareReady;
    if (options.lanes && Object.keys(options.lanes).length > 0) {
      for (const [name, cap] of Object.entries(options.lanes)) {
        this.lanes.set(name, {
          capacity: normalizeCapacity(cap),
          activeSlots: 0,
          batchDepth: 0,
          waiters: [],
        });
      }
      if (!this.lanes.has('default')) {
        this.lanes.set('default', {
          capacity: normalizeCapacity(options.concurrency),
          activeSlots: 0,
          batchDepth: 0,
          waiters: [],
        });
      }
    } else {
      this.lanes.set('default', {
        capacity: normalizeCapacity(options.concurrency),
        activeSlots: 0,
        batchDepth: 0,
        waiters: [],
      });
    }
  }

  getLaneStats(lane = 'default'): { readonly capacity: number; readonly activeSlots: number; readonly queued: number } {
    const state = this.getLane(lane);
    return {
      capacity: state.capacity,
      activeSlots: state.activeSlots,
      queued: state.waiters.length,
    };
  }

  /** Acquire a slot directly from a scheduler lane (shares capacity with running graphs). */
  async acquireSlot(options?: {
    readonly lane?: string;
    readonly weight?: number;
    readonly slots?: number;
    readonly signal?: AbortSignal;
  }): Promise<SlotLease> {
    const laneName = options?.lane ?? 'default';
    const lane = this.getLane(laneName);
    const slots = options?.slots ?? 1;
    const weight = options?.weight ?? 1;
    if (!Number.isInteger(slots) || slots < 1 || slots > lane.capacity) {
      throw new RangeError(`Requested slots (${slots}) must be an integer in [1, ${lane.capacity}]`);
    }
    const signal = options?.signal ?? new AbortController().signal;
    if (signal.aborted) throw abortError(signal);

    const metrics: DagNodeMetrics = {
      weight,
      criticalPathTail: weight,
      remainingSerialSteps: 1,
      downstreamIds: [],
      downstreamCount: 0,
    };
    const info: ReadyTaskInfo = {
      graphId: '__external__',
      nodeId: `slot-${++this.externalSeq}`,
      executionPath: `__external__/slot-${this.externalSeq}`,
      lane: laneName,
      slots,
      weight,
      metrics,
      declarationOrder: this.externalSeq,
    };
    await this.enqueueWaiter(lane, { slots, info, signal });
    let released = false;
    return {
      release: () => {
        if (released) return;
        released = true;
        lane.activeSlots -= slots;
        this.drainLane(lane);
      },
    };
  }

  /** Run a callback inside a bounded scheduler lane slot. */
  async runSlot<T>(
    fn: () => T | Promise<T>,
    options?: { readonly lane?: string; readonly weight?: number; readonly slots?: number; readonly signal?: AbortSignal },
  ): Promise<T> {
    const lease = await this.acquireSlot(options);
    try {
      return await fn();
    } finally {
      lease.release();
    }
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

    const run: ActiveRun<TContext> = {
      graph,
      context,
      options,
      onFailure: options.onFailure ?? 'fail-fast',
      startedAt,
      controller,
      nodes: new Map(),
      checkpointOutputs: {},
      checkpointDecisions: {},
      checkpointWriteTail: Promise.resolve(),
      activeTasks: new Set(),
      activeControls: 0,
      batchHoldingControls: 0,
      nextDeclarationOrder: 0,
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
      await this.persistCheckpoint(run, status, run.firstError?.message);

      if (run.firstError && run.onFailure === 'fail-fast' && !run.abortReason) {
        throw run.firstError;
      }
      return this.buildResult(run, status);
    } catch (error) {
      controller.abort(error);
      await Promise.allSettled(run.activeTasks);
      cleanupBoundary();
      const wrapped = run.firstError ?? wrapGraphError(graph.id, 'graph', graph.id, error);
      const status: GraphRunStatus = run.abortReason ?? 'failed';
      await this.persistCheckpoint(run, status, wrapped.message);
      if (run.onFailure === 'fail-fast' && !run.abortReason) {
        throw wrapped;
      }
      return this.buildResult(run, status, wrapped);
    }
  }

  private getLane(name: string): LaneState {
    const lane = this.lanes.get(name);
    if (!lane) {
      throw new Error(`Unknown scheduler lane '${name}'. Configured lanes: ${[...this.lanes.keys()].join(', ')}`);
    }
    return lane;
  }

  private registerScope<TContext>(
    run: ActiveRun<TContext>,
    nodes: readonly GraphNode<TContext>[],
    scopePath: readonly string[],
    parentBarrier: string | undefined,
  ): string[] {
    const scopePrefix = scopePath.join('/');
    const seen = new Set<string>();
    const dagNodes: DagNode[] = [];

    for (const node of nodes) {
      assertValidSegment(node.id, `node in scope '${scopePrefix}'`);
      if (seen.has(node.id)) {
        throw new Error(`Duplicate node id '${node.id}' in scope '${scopePrefix}'`);
      }
      seen.add(node.id);
      if (node.kind === 'task') {
        const laneName = node.lane ?? 'default';
        const lane = this.getLane(laneName);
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
        dependsOn: node.dependsOn,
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
      const dependencies = (node.dependsOn ?? []).map((dep) => `${scopePrefix}/${dep}`);
      run.nodes.set(executionPath, {
        executionPath,
        pathSegments,
        scopePath,
        node,
        dependencies,
        parentBarrier,
        declarationOrder: ++run.nextDeclarationOrder,
        status: 'pending',
        upstreamFailed: false,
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

  private buildTaskContext<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
    attempt: number,
    signal: AbortSignal,
    startedAt: string,
    scopeOverride?: readonly string[],
  ): TaskContext<TContext> {
    const searchScope = scopeOverride ?? entry.scopePath;

    const findLexicalPath = (
      id: string,
      predicate: (path: string) => boolean,
    ): string | undefined => {
      for (let len = searchScope.length; len >= 1; len--) {
        const prefix = searchScope.slice(0, len);
        const direct = `${prefix.join('/')}/${id}`;
        if (predicate(direct)) return direct;

        // If inside a loop iteration `iter-N` (N > 1), fall back to previous completed iteration `iter-(N-1)`
        const lastSeg = prefix[prefix.length - 1];
        const iterMatch = lastSeg && /^iter-(\d+)$/.exec(lastSeg);
        if (iterMatch) {
          const iterNum = Number(iterMatch[1]);
          for (let prev = iterNum - 1; prev >= 1; prev--) {
            const prevPath = `${prefix.slice(0, -1).join('/')}/iter-${prev}/${id}`;
            if (predicate(prevPath)) return prevPath;
          }
        }
      }
      return undefined;
    };

    return {
      graphId: run.graph.id,
      nodeId: entry.node.id,
      executionPath: entry.executionPath,
      pathSegments: entry.pathSegments,
      attempt,
      startedAt,
      signal,
      context: run.context,
      output: <T = unknown>(id: string): T | undefined => {
        const found = findLexicalPath(id, (p) => Object.hasOwn(run.checkpointOutputs, p));
        return found !== undefined ? (run.checkpointOutputs[found] as T) : undefined;
      },
      outputAt: <T = unknown>(executionPath: string): T | undefined =>
        Object.hasOwn(run.checkpointOutputs, executionPath)
          ? (run.checkpointOutputs[executionPath] as T)
          : undefined,
      status: (id: string): NodeStatus | undefined => {
        const found = findLexicalPath(
          id,
          (p) => run.nodes.has(p) || Object.hasOwn(run.checkpointOutputs, p),
        );
        if (found === undefined) return undefined;
        return run.nodes.get(found)?.status ?? 'completed';
      },
      statusAt: (executionPath: string): NodeStatus | undefined =>
        run.nodes.get(executionPath)?.status
        ?? (Object.hasOwn(run.checkpointOutputs, executionPath) ? 'completed' : undefined),
      error: (id: string): Error | undefined => {
        const found = findLexicalPath(id, (p) => run.nodes.get(p)?.error !== undefined);
        return found !== undefined ? run.nodes.get(found)?.error : undefined;
      },
      getMetadata: <T = unknown>(key: string): T | undefined =>
        run.checkpointMetadata?.[key] as T | undefined,
      setMetadata: (key: string, value: unknown): void => {
        run.checkpointMetadata = { ...(run.checkpointMetadata ?? {}), [key]: value };
      },
      flushCheckpoint: () => this.persistCheckpoint(run, 'running'),
    };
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
        const lane = this.getLane(laneName);
        lane.batchDepth += 1;
        try {
          for (const entry of entries) {
            if (entry.status !== 'pending' || run.controller.signal.aborted) continue;
            this.launchSlottedTask(run, entry, lane, laneName);
          }
        } finally {
          lane.batchDepth -= 1;
          this.drainLane(lane);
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
        await this.enqueueWaiter(lane, {
          slots,
          info,
          exactTail: entry.exactTail,
          exactWeight: entry.exactWeight,
          signal: run.controller.signal,
          onCreated: (w) => {
            entry.waiter = w;
          },
        });
        entry.waiter = undefined;
        acquired = true;
        if (run.controller.signal.aborted) return;
        await this.executeTaskBody(run, entry);
      } catch (err) {
        entry.waiter = undefined;
        if (!run.controller.signal.aborted) {
          this.failNode(run, entry, err, 0, new Date().toISOString());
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
            this.drainLane(lane);
          }
        } else {
          this.scheduleFrontier(run);
        }
      }
    })();

    run.activeTasks.add(job);
  }

  private async executeTaskBody<TContext>(
    run: ActiveRun<TContext>,
    entry: LiveNode<TContext>,
  ): Promise<void> {
    const taskNode = entry.node as TaskNode<TContext>;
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
          return this.runWithOptionalTimeout(
            taskNode.timeoutMs,
            run.controller.signal,
            run.graph.id,
            taskNode.id,
            entry.executionPath,
            (taskSignal) => {
              const ctx = this.buildTaskContext(run, entry, attempt, taskSignal, startedAt);
              return Promise.resolve(taskNode.run(ctx));
            },
          );
        },
        taskNode.retry,
        run.controller.signal,
      );

      if (run.controller.signal.aborted) {
        await this.emitCancelled(run, entry, finalAttempt, startedAt);
        return;
      }

      completedValue = outcome.value;
      finalAttempt = outcome.attempt;
      succeeded = true;
    } catch (error) {
      if (run.controller.signal.aborted) {
        await this.emitCancelled(run, entry, finalAttempt, startedAt);
        return;
      }
      if (taskNode.onError) {
        try {
          const errObj = error instanceof Error ? error : new Error(String(error));
          const ctx = this.buildTaskContext(run, entry, finalAttempt, run.controller.signal, startedAt);
          completedValue = await taskNode.onError(ctx, errObj);
          if (run.controller.signal.aborted) {
            await this.emitCancelled(run, entry, finalAttempt, startedAt);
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
        if (run.controller.signal.aborted) return;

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
        if (!run.controller.signal.aborted) {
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
    let chosen: string | undefined;
    const saved = run.checkpointDecisions[entry.executionPath] as { case?: string | null } | undefined;
    if (saved && Object.hasOwn(saved, 'case')) {
      chosen = saved.case ?? undefined;
    } else {
      const ctx = this.buildTaskContext(run, entry, 1, run.controller.signal, startedAt);
      const raw = await node.select(ctx);
      if (run.controller.signal.aborted) return;
      chosen = typeof raw === 'boolean' ? (raw ? 'then' : 'else') : raw;
      run.checkpointDecisions[entry.executionPath] = { case: chosen ?? null };
      await this.persistCheckpoint(run, 'running');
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
    const ctx = this.buildTaskContext(run, entry, 1, run.controller.signal, startedAt);
    let children: readonly GraphNode<TContext>[];

    if (node.discover && node.build) {
      let manifest: unknown;
      const saved = run.checkpointDecisions[entry.executionPath] as { manifest: unknown } | undefined;
      if (saved && Object.hasOwn(saved, 'manifest')) {
        manifest = cloneJsonData(saved.manifest);
      } else {
        manifest = cloneJsonData(await node.discover(ctx));
        if (run.controller.signal.aborted) return;
        run.checkpointDecisions[entry.executionPath] = { manifest };
        await this.persistCheckpoint(run, 'running');
      }
      children = await node.build(cloneJsonData(manifest), ctx);
    } else {
      children = await node.plan!(ctx);
    }

    if (run.controller.signal.aborted) return;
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
    } | undefined;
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

    while (true) {
      if (run.controller.signal.aborted) return;

      if (justFinishedIteration && node.until) {
        const untilScope = [...entry.pathSegments, `iter-${state.iteration}`];
        const ctx = this.buildTaskContext(run, entry, 1, run.controller.signal, startedAt, untilScope);
        const done = await node.until(ctx, state.iteration);
        if (run.controller.signal.aborted) return;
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
        await this.persistCheckpoint(run, 'running');
      }
      justFinishedIteration = false;

      if (state.iteration >= node.maxIterations) {
        let converged = false;
        let termination: LoopResult['termination'] = 'max-iterations';
        if (node.while) {
          const checkScope = state.iteration > 0
            ? [...entry.pathSegments, `iter-${state.iteration}`]
            : entry.scopePath;
          const ctx = this.buildTaskContext(run, entry, 1, run.controller.signal, startedAt, checkScope);
          const shouldContinue = await node.while(ctx, state.iteration);
          if (run.controller.signal.aborted) return;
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
        const ctx = this.buildTaskContext(run, entry, 1, run.controller.signal, startedAt, prevScope);
        const shouldContinue = await node.while(ctx, state.iteration);
        if (run.controller.signal.aborted) return;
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
      const bodyCtx = this.buildTaskContext(run, entry, 1, run.controller.signal, startedAt, prevScope);
      const bodyNodes = typeof node.body === 'function'
        ? await node.body(state.iteration, bodyCtx)
        : node.body;
      if (run.controller.signal.aborted) return;

      if (bodyNodes.length === 0) {
        state.outputs.push({});
        state.iteration = nextIter;
        run.checkpointDecisions[entry.executionPath] = {
          completedIterations: state.iteration,
          outputs: state.outputs,
          needsUntilCheck: true,
        };
        await this.persistCheckpoint(run, 'running');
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
    const failed = children.filter((c) => c.status === 'failed');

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

        const collected: Record<string, unknown> = {};
        for (const c of children) {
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
          };
          await this.persistCheckpoint(run, 'running');
          await this.advanceLoop(run, barrier, barrier.node, startedAt, true);
        }
      } catch (err) {
        if (!run.controller.signal.aborted) {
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
    run.checkpointOutputs[entry.executionPath] = output;
    await this.persistCheckpoint(run, 'running');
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
    run.hadError = true;
    run.firstError ??= wrapped;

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

    if (run.onFailure === 'fail-fast') {
      run.controller.abort(wrapped);
      return;
    }

    await this.persistCheckpoint(run, 'running', wrapped.message);
    this.onChildSettled(run, entry);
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

  private enqueueWaiter(
    lane: LaneState,
    params: {
      readonly slots: number;
      readonly info: ReadyTaskInfo;
      readonly exactTail?: bigint;
      readonly exactWeight?: bigint;
      readonly signal: AbortSignal;
      readonly onCreated?: (waiter: LaneWaiter) => void;
    },
  ): Promise<void> {
    if (params.signal.aborted) return Promise.reject(abortError(params.signal));
    if (
      lane.batchDepth === 0
      && lane.waiters.length === 0
      && lane.activeSlots + params.slots <= lane.capacity
    ) {
      lane.activeSlots += params.slots;
      return Promise.resolve();
    }

    return new Promise<void>((resolve, reject) => {
      const waiter: LaneWaiter = {
        lane: params.info.lane,
        slots: params.slots,
        info: params.info,
        exactTail: params.exactTail,
        exactWeight: params.exactWeight,
        signal: params.signal,
        granted: false,
        grant: () => {
          if (waiter.granted) return;
          waiter.granted = true;
          if (waiter.onAbort) params.signal.removeEventListener('abort', waiter.onAbort);
          resolve();
        },
        abort: (error: Error) => {
          if (waiter.granted) return;
          const idx = lane.waiters.indexOf(waiter);
          if (idx >= 0) lane.waiters.splice(idx, 1);
          if (waiter.onAbort) params.signal.removeEventListener('abort', waiter.onAbort);
          reject(error);
        },
      };
      waiter.onAbort = () => waiter.abort(abortError(params.signal));
      params.signal.addEventListener('abort', waiter.onAbort, { once: true });
      lane.waiters.push(waiter);
      params.onCreated?.(waiter);
      if (lane.batchDepth === 0) {
        this.drainLane(lane);
      }
    });
  }

  private drainLane(lane: LaneState): void {
    if (lane.batchDepth > 0) return;
    while (lane.waiters.length > 0 && lane.activeSlots < lane.capacity) {
      let bestIdx = -1;
      for (let i = 0; i < lane.waiters.length; i++) {
        const candidate = lane.waiters[i]!;
        if (candidate.signal.aborted) {
          candidate.abort(abortError(candidate.signal));
          i -= 1;
          continue;
        }
        if (bestIdx === -1 || compareWaiters(candidate, lane.waiters[bestIdx]!, this.compareReady) < 0) {
          bestIdx = i;
        }
      }
      if (bestIdx === -1) break;
      // Head-of-line reservation: if the highest-priority waiter needs more slots
      // than currently available, wait for running slots to drain rather than
      // starving it with lower-priority 1-slot backfill.
      if (lane.activeSlots + lane.waiters[bestIdx]!.slots > lane.capacity) break;
      const next = lane.waiters.splice(bestIdx, 1)[0]!;
      lane.activeSlots += next.slots;
      next.grant();
    }
  }

  private async runWithOptionalTimeout<T>(
    timeoutMs: number | undefined,
    parentSignal: AbortSignal,
    graphId: string,
    nodeId: string,
    executionPath: string,
    fn: (signal: AbortSignal) => Promise<T>,
  ): Promise<T> {
    if (timeoutMs === undefined || timeoutMs <= 0) {
      return fn(parentSignal);
    }
    const localController = new AbortController();
    const onParentAbort = (): void => localController.abort(parentSignal.reason);
    if (parentSignal.aborted) localController.abort(parentSignal.reason);
    else parentSignal.addEventListener('abort', onParentAbort, { once: true });

    let timedOut = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const timeoutPromise = new Promise<never>((_resolve, reject) => {
      timer = setTimeout(() => {
        if (localController.signal.aborted) return;
        timedOut = true;
        const timeoutErr = new GraphTimeoutError(
          `Task '${nodeId}' timed out after ${timeoutMs}ms`,
          graphId,
          nodeId,
          executionPath,
        );
        localController.abort(timeoutErr);
        reject(timeoutErr);
      }, timeoutMs);
    });

    const taskPromise = fn(localController.signal);
    // Avoid unhandled rejection if the underlying promise rejects after timeout wins.
    taskPromise.catch(() => undefined);

    try {
      const value = await Promise.race([taskPromise, timeoutPromise]);
      if (timedOut) {
        throw new GraphTimeoutError(`Task '${nodeId}' timed out after ${timeoutMs}ms`, graphId, nodeId, executionPath);
      }
      return value;
    } catch (error) {
      if (timedOut) {
        if (error instanceof GraphTimeoutError) throw error;
        throw new GraphTimeoutError(
          `Task '${nodeId}' timed out after ${timeoutMs}ms`,
          graphId,
          nodeId,
          executionPath,
          error,
        );
      }
      throw error;
    } finally {
      if (timer) clearTimeout(timer);
      parentSignal.removeEventListener('abort', onParentAbort);
    }
  }

  private async persistCheckpoint<TContext>(
    run: ActiveRun<TContext>,
    status: GraphRunStatus,
    error?: string,
  ): Promise<void> {
    if (!run.options.checkpoint) return;
    const snapshot: GraphCheckpoint = {
      graphId: run.graph.id,
      status,
      startedAt: run.startedAt,
      updatedAt: new Date().toISOString(),
      outputs: { ...run.checkpointOutputs },
      decisions: { ...run.checkpointDecisions },
      ...(run.checkpointMetadata !== undefined ? { metadata: { ...run.checkpointMetadata } } : {}),
      ...(error !== undefined ? { error } : {}),
    };
    const write = run.checkpointWriteTail.then(() => run.options.checkpoint!.save(snapshot));
    run.checkpointWriteTail = write.catch(() => undefined);
    await write;
  }

  private async emitEvent<TContext>(run: ActiveRun<TContext>, event: GraphEvent): Promise<void> {
    await run.options.onEvent?.(event);
  }

  private emitEventAsync<TContext>(run: ActiveRun<TContext>, event: GraphEvent): void {
    if (!run.options.onEvent) return;
    void Promise.resolve(run.options.onEvent(event)).catch(() => undefined);
  }

  private buildResult<TContext>(
    run: ActiveRun<TContext>,
    status: GraphRunStatus,
    overrideError?: GraphError,
  ): GraphRunResult<TContext> {
    const rootOutputs: Record<string, unknown> = {};
    const statuses: Record<string, NodeStatus> = {};
    for (const entry of run.nodes.values()) {
      statuses[entry.executionPath] = entry.status;
      if (entry.parentBarrier === undefined && entry.status === 'completed') {
        rootOutputs[entry.node.id] = entry.output;
      }
    }
    const err = overrideError ?? run.firstError;
    return {
      graphId: run.graph.id,
      status,
      outputs: { ...run.checkpointOutputs },
      rootOutputs,
      statuses,
      context: run.context,
      startedAt: run.startedAt,
      finishedAt: new Date().toISOString(),
      ...(err ? { error: err } : {}),
    };
  }
}
