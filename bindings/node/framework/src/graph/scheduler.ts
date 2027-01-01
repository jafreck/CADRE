import {
  native,
  type NativeLanePool,
  type NativeRunEngine,
  type NativeSlotLease,
  type NativeSlotPriority,
  type NativeSlotRequest,
} from '@cadre-dev/native';
import { cloneJsonData, tryCloneFiniteJson } from './checkpoint.js';
import {
  GraphError,
  GraphLoopExhaustionError,
  GraphTimeoutError,
  isValidGraphErrorCode,
  rethrowGraphError,
  toGraphError,
  type GraphErrorCode,
} from './errors.js';
import { serializeGraphDefinition, serializeNodeDef } from './serialize.js';
import type {
  BranchNode,
  ExpandNode,
  FailurePolicy,
  GraphCheckpoint,
  GraphDefinition,
  GraphEvent,
  GraphNode,
  GraphRunOptions,
  GraphRunResult,
  GraphRunStatus,
  LaneStats,
  LoopNode,
  NodeRef,
  NodeStatus,
  SchedulerOptions,
  SlotLease,
  TaskContext,
  TaskNode,
} from './types.js';

interface WaiterCallbacks {
  resolve: (lease: NativeSlotLease) => void;
  reject: (err: Error) => void;
  signal?: AbortSignal;
  onAbort?: () => void;
}

interface FailureDetailWire {
  readonly code: string;
  readonly message: string;
  readonly graphId: string;
  readonly nodeId: string;
  readonly executionPath: string;
  readonly causes?: readonly FailureDetailWire[];
}

function abortToGraphError(signal: AbortSignal, fallbackMessage = 'Operation aborted'): GraphError {
  const cause = signal.reason;
  const msg = cause instanceof Error ? cause.message : typeof cause === 'string' ? cause : fallbackMessage;
  return new GraphError(msg, { code: 'GRAPH_CANCELLED', cause });
}

/**
 * Standalone top-level deterministic `LanePool` backed by Rust `cadre-graph::LanePool`.
 * Can be shared directly or via [`Scheduler`].
 */
export class LanePool {
  readonly #native: NativeLanePool;
  readonly #waiters = new Map<number, WaiterCallbacks>();
  #externalSeq = 0;

  constructor(options: SchedulerOptions = {}) {
    try {
      this.#native = new native.NativeLanePool({
        ...(options.concurrency !== undefined ? { defaultConcurrency: options.concurrency } : {}),
        ...(options.lanes !== undefined ? { lanes: { ...options.lanes } } : {}),
      });
    } catch (err) {
      rethrowGraphError(err);
    }
  }

  /** @internal */
  _laneCapacities(): Record<string, number | null> {
    const out: Record<string, number | null> = {};
    for (const name of this.#native.laneNames()) {
      out[name] = this.#native.laneCapacity(name);
    }
    return out;
  }

  getLaneStats(lane = 'default'): LaneStats {
    try {
      const s = this.#native.laneStats(lane);
      return {
        capacity: s.capacity ?? Number.POSITIVE_INFINITY,
        activeSlots: s.activeSlots,
        queued: s.queued,
      };
    } catch (err) {
      rethrowGraphError(err);
    }
  }

  laneCapacity(lane = 'default'): number {
    try {
      return this.#native.laneCapacity(lane) ?? Number.POSITIVE_INFINITY;
    } catch (err) {
      rethrowGraphError(err);
    }
  }

  availableSlots(lane = 'default'): number {
    try {
      return this.#native.availableSlots(lane) ?? Number.POSITIVE_INFINITY;
    } catch (err) {
      rethrowGraphError(err);
    }
  }

  async acquireSlot(options?: {
    readonly lane?: string;
    readonly weight?: number;
    readonly slots?: number;
    readonly signal?: AbortSignal;
  }): Promise<SlotLease> {
    const lane = options?.lane ?? 'default';
    const slots = options?.slots ?? 1;
    const weight = options?.weight ?? 1;
    const signal = options?.signal;

    if (!Number.isInteger(slots) || slots < 1) {
      throw new GraphError(`Requested slots (${slots}) must be an integer >= 1`, {
        code: 'GRAPH_INVALID_SLOTS',
      });
    }
    if (!Number.isFinite(weight) || weight < 0) {
      throw new GraphError(`Slot weight (${weight}) must be a finite non-negative number`, {
        code: 'GRAPH_NON_FINITE_VALUE',
      });
    }
    if (signal?.aborted) {
      throw abortToGraphError(signal, 'Slot acquisition aborted');
    }

    const seq = ++this.#externalSeq;
    const request: NativeSlotRequest = {
      lane,
      slots,
      priority: {
        criticalPathTail: weight,
        remainingSerialSteps: 1,
        downstreamCount: 0,
        weight,
        declarationOrder: seq,
      },
      tag: `__external__/slot-${seq}`,
    };

    let outcome;
    try {
      outcome = this.#native.requestSlot(request);
    } catch (err) {
      rethrowGraphError(err);
    }

    let lease: NativeSlotLease;
    if (outcome.status === 'granted') {
      lease = outcome.lease;
    } else {
      const waiterId = outcome.waiterId;
      lease = await new Promise<NativeSlotLease>((resolve, reject) => {
        const entry: WaiterCallbacks = { resolve, reject, signal };
        if (signal) {
          entry.onAbort = () => {
            this.#waiters.delete(waiterId);
            const res = this.#native.cancelWaiter(waiterId);
            this.#dispatchGrants(res.granted);
            reject(abortToGraphError(signal, 'Slot acquisition aborted'));
          };
          signal.addEventListener('abort', entry.onAbort, { once: true });
        }
        this.#waiters.set(waiterId, entry);
      });
    }

    let released = false;
    return {
      lane: lease.lane,
      slots: lease.slots,
      release: () => {
        if (released) return;
        released = true;
        const granted = this.#native.releaseSlot(lease.leaseId);
        this.#dispatchGrants(granted);
      },
    };
  }

  async runSlot<T>(
    fn: () => T | Promise<T>,
    options?: {
      readonly lane?: string;
      readonly weight?: number;
      readonly slots?: number;
      readonly signal?: AbortSignal;
    },
  ): Promise<T> {
    const lease = await this.acquireSlot(options);
    try {
      return await fn();
    } finally {
      lease.release();
    }
  }

  /** @internal */
  _submitBatch(
    requests: NativeSlotRequest[],
    onGranted: (index: number, lease: NativeSlotLease) => void,
    onQueued?: (index: number, waiterId: number) => void,
  ): number[] {
    const batch = this.#native.submitBatch(requests);
    const grantedByWaiter = new Map<number, NativeSlotLease>();
    for (const lease of batch.granted) {
      grantedByWaiter.set(lease.waiterId, lease);
    }

    for (let i = 0; i < batch.waiterIds.length; i++) {
      const waiterId = batch.waiterIds[i]!;
      const immediate = grantedByWaiter.get(waiterId);
      if (immediate) {
        grantedByWaiter.delete(waiterId);
        onGranted(i, immediate);
      } else {
        onQueued?.(i, waiterId);
        this.#waiters.set(waiterId, {
          resolve: (lease) => onGranted(i, lease),
          reject: () => undefined,
        });
      }
    }
    if (grantedByWaiter.size > 0) {
      this.#dispatchGrants([...grantedByWaiter.values()]);
    }
    return batch.waiterIds;
  }

  /** @internal */
  _releaseSlot(leaseId: number): void {
    const granted = this.#native.releaseSlot(leaseId);
    this.#dispatchGrants(granted);
  }

  /** @internal */
  _cancelWaiter(waiterId: number): void {
    const waiter = this.#waiters.get(waiterId);
    if (waiter?.signal && waiter.onAbort) {
      waiter.signal.removeEventListener('abort', waiter.onAbort);
    }
    this.#waiters.delete(waiterId);
    const res = this.#native.cancelWaiter(waiterId);
    this.#dispatchGrants(res.granted);
  }

  /** @internal */
  _updatePriority(waiterId: number, priority: NativeSlotPriority): void {
    const granted = this.#native.updateWaiterPriority(waiterId, priority);
    this.#dispatchGrants(granted);
  }

  #dispatchGrants(leases: NativeSlotLease[]): void {
    const queue = [...leases];
    while (queue.length > 0) {
      const lease = queue.shift()!;
      const waiter = this.#waiters.get(lease.waiterId);
      if (!waiter) {
        // Waiter was already cancelled; release immediately to conserve slots!
        queue.push(...this.#native.releaseSlot(lease.leaseId));
        continue;
      }
      this.#waiters.delete(lease.waiterId);
      if (waiter.signal && waiter.onAbort) {
        waiter.signal.removeEventListener('abort', waiter.onAbort);
      }
      waiter.resolve(lease);
    }
  }
}

/**
 * Thin ~250 LOC TypeScript async driver over Rust `NativeLanePool` + `NativeRunEngine`.
 * Handles native `Promise`s, `AbortSignal`, `setTimeout`, arbitrary non-JSON JS task
 * outputs (`Map`, class instances), and genuine JS `GraphError` stack traces.
 */
export class Scheduler {
  readonly #pool: LanePool;

  constructor(options: SchedulerOptions = {}) {
    this.#pool = new LanePool(options);
  }

  getLaneStats(lane = 'default'): LaneStats {
    return this.#pool.getLaneStats(lane);
  }

  acquireSlot(options?: {
    readonly lane?: string;
    readonly weight?: number;
    readonly slots?: number;
    readonly signal?: AbortSignal;
  }): Promise<SlotLease> {
    return this.#pool.acquireSlot(options);
  }

  runSlot<T>(
    fn: () => T | Promise<T>,
    options?: {
      readonly lane?: string;
      readonly weight?: number;
      readonly slots?: number;
      readonly signal?: AbortSignal;
    },
  ): Promise<T> {
    return this.#pool.runSlot(fn, options);
  }

  async run<TContext = Record<string, unknown>>(
    graph: GraphDefinition<TContext>,
    context: TContext,
    options: GraphRunOptions = {},
  ): Promise<GraphRunResult<TContext>> {
    if (options.checkpoint) {
      const saved = await options.checkpoint.load(graph.id);
      if (saved !== null) {
        return this.resume(graph, saved, context, options);
      }
    }
    return this.#execute(graph, null, context, options);
  }

  async resume<TContext = Record<string, unknown>>(
    graph: GraphDefinition<TContext>,
    checkpoint: GraphCheckpoint,
    context: TContext,
    options: GraphRunOptions = {},
  ): Promise<GraphRunResult<TContext>> {
    return this.#execute(graph, checkpoint, context, options);
  }

  async #execute<TContext>(
    graph: GraphDefinition<TContext>,
    checkpoint: GraphCheckpoint | null,
    context: TContext,
    options: GraphRunOptions,
  ): Promise<GraphRunResult<TContext>> {
    const startedAt = checkpoint?.startedAt || new Date().toISOString();
    const onFailure: FailurePolicy = options.onFailure ?? 'fail-fast';
    const serializedDef = serializeGraphDefinition(graph);
    const engineOpts = {
      onFailure,
      laneCapacities: this.#pool._laneCapacities(),
      startedAt,
    };

    let engine: NativeRunEngine;
    try {
      engine = checkpoint
        ? native.NativeRunEngine.fromCheckpoint(
            serializedDef,
            checkpoint as unknown as Record<string, unknown>,
            engineOpts,
          )
        : new native.NativeRunEngine(serializedDef, engineOpts);
    } catch (err) {
      rethrowGraphError(err);
    }

    const nodeRegistry = new Map<string, GraphNode<TContext>>();
    const staticLoopBodies = new Map<string, readonly GraphNode<TContext>[]>();
    const registeredLoopIters = new Set<string>();
    const registerNodes = (prefixSegments: readonly string[], nodes: readonly GraphNode<TContext>[]) => {
      const prefix = prefixSegments.join('/');
      for (const n of nodes) {
        const path = `${prefix}/${n.id}`;
        nodeRegistry.set(path, n);
        if (n.kind === 'branch') {
          for (const [caseKey, children] of Object.entries(n.cases)) {
            registerNodes([...prefixSegments, n.id, caseKey], children);
          }
        } else if (n.kind === 'loop' && Array.isArray(n.body)) {
          staticLoopBodies.set(path, n.body);
        }
      }
    };
    const ensureNodeRegistered = (executionPath: string): GraphNode<TContext> | undefined => {
      const existing = nodeRegistry.get(executionPath);
      if (existing) return existing;
      const segments = executionPath.split('/');
      for (let i = 1; i < segments.length - 1; i++) {
        const seg = segments[i]!;
        if (!/^iter-\d+$/.test(seg)) continue;
        const loopPath = segments.slice(0, i).join('/');
        const iterPath = segments.slice(0, i + 1).join('/');
        if (registeredLoopIters.has(iterPath)) continue;
        const body = staticLoopBodies.get(loopPath);
        if (body) {
          registeredLoopIters.add(iterPath);
          registerNodes(segments.slice(0, i + 1), body);
        }
      }
      return nodeRegistry.get(executionPath);
    };
    registerNodes([graph.id], graph.nodes);

    // Native JS state (never forced through JSON unless checkpointed!)
    const outputs = new Map<string, unknown>();
    if (checkpoint) {
      for (const [p, v] of Object.entries(checkpoint.outputs)) {
        outputs.set(p, v);
      }
    }
    const jsErrors = new Map<string, GraphError>();
    const nodeControllers = new Map<string, AbortController>();
    const nodeStartTimes = new Map<string, string>();
    const reqToWaiter = new Map<number, number>();
    const activeLeases = new Set<number>();
    const timers = new Map<number, ReturnType<typeof setTimeout>>();
    const pendingTaskErrors = new Map<string, unknown>();
    const childPathsByParent = new Map<string, string[]>();
    const branchCaseByPath = new Map<string, string | undefined>();
    const loopIterOutputs = new Map<string, Record<string, unknown>[]>();
    if (checkpoint) {
      for (const [lp, decision] of Object.entries(checkpoint.decisions)) {
        if (decision.kind === 'loop' && Array.isArray(decision.iterationOutputs)) {
          loopIterOutputs.set(
            lp,
            decision.iterationOutputs.map((entry) =>
              entry && typeof entry === 'object' && !Array.isArray(entry)
                ? { ...(entry as Record<string, unknown>) }
                : {},
            ),
          );
        }
      }
    }
    const inCatchSet = new Set<string>();
    const metadata = new Map<string, unknown>(
      checkpoint?.metadata ? Object.entries(checkpoint.metadata) : [],
    );

    let checkpointWriteTail: Promise<void> = Promise.resolve();
    let checkpointWriteError: unknown;
    let eventTail: Promise<void> = Promise.resolve();
    let runSettled = false;
    const runOutcome: { status: GraphRunStatus; error?: GraphError } = { status: 'completed' };

    let resolveDone!: () => void;
    const donePromise = new Promise<void>((res) => {
      resolveDone = res;
    });

    const releaseAllResources = (abortReason?: string): void => {
      for (const handle of timers.values()) clearTimeout(handle);
      timers.clear();
      if (abortReason !== undefined) {
        for (const [p, ac] of nodeControllers) {
          if (!ac.signal.aborted) {
            ac.abort(new GraphError(abortReason, { code: 'GRAPH_CANCELLED', graphId: graph.id, executionPath: p }));
          }
        }
      }
      const queuedWaiters = [...reqToWaiter.values()];
      reqToWaiter.clear();
      for (const wid of queuedWaiters) {
        this.#pool._cancelWaiter(wid);
      }
      const leasesToRelease = [...activeLeases];
      activeLeases.clear();
      for (const lid of leasesToRelease) {
        this.#pool._releaseSlot(lid);
      }
    };

    const queueSaveCheckpoint = (snapshot: GraphCheckpoint): void => {
      if (!options.checkpoint) return;
      const write = checkpointWriteTail.then(() => options.checkpoint!.save(snapshot));
      checkpointWriteTail = write.catch((err) => {
        if (checkpointWriteError === undefined) checkpointWriteError = err;
      });
    };

    const resolveLexical = (
      scopePath: readonly string[],
      target: string | NodeRef<any>,
      pred: (path: string) => boolean,
    ): string | undefined => {
      const id = typeof target === 'string' ? target : target.id;
      for (let len = scopePath.length; len >= 1; len--) {
        const prefix = scopePath.slice(0, len);
        const direct = `${prefix.join('/')}/${id}`;
        if (pred(direct)) return direct;
        const last = prefix[prefix.length - 1];
        const m = last && /^iter-(\d+)$/.exec(last);
        if (m) {
          const iterNum = Number(m[1]);
          const parentPrefix = prefix.slice(0, -1).join('/');
          for (let prev = iterNum - 1; prev >= 1; prev--) {
            const candidate = `${parentPrefix}/iter-${prev}/${id}`;
            if (pred(candidate)) return candidate;
          }
        }
      }
      return undefined;
    };

    const buildJsError = (detail: FailureDetailWire): GraphError => {
      const existing = jsErrors.get(detail.executionPath);
      if (existing && (!detail.causes || detail.causes.length === 0)) {
        return existing;
      }
      const causes = (detail.causes ?? []).map((c) => buildJsError(c));
      const code: GraphErrorCode = isValidGraphErrorCode(detail.code)
        ? detail.code
        : 'GRAPH_NODE_FAILED';
      const cause = causes[0] ?? pendingTaskErrors.get(detail.executionPath);
      if (code === 'GRAPH_CONVERGENCE_FAILED') {
        return new GraphLoopExhaustionError(detail.message, {
          graphId: detail.graphId,
          nodeId: detail.nodeId,
          executionPath: detail.executionPath,
          cause,
          causes,
        });
      }
      if (code === 'GRAPH_TIMEOUT') {
        return new GraphTimeoutError(detail.message, {
          graphId: detail.graphId,
          nodeId: detail.nodeId,
          executionPath: detail.executionPath,
          cause,
          causes,
        });
      }
      return new GraphError(detail.message, {
        code,
        graphId: detail.graphId,
        nodeId: detail.nodeId,
        executionPath: detail.executionPath,
        cause,
        causes,
      });
    };

    const makeContext = (
      executionPath: string,
      nodeId: string,
      scopePath: readonly string[],
      attempt: number,
      signal: AbortSignal,
    ): TaskContext<TContext> => ({
      graphId: graph.id,
      nodeId,
      executionPath,
      pathSegments: executionPath.split('/'),
      attempt,
      startedAt: nodeStartTimes.get(executionPath) ?? new Date().toISOString(),
      signal,
      context,
      output: ((target: string | NodeRef<any>) => {
        const found = resolveLexical(scopePath, target, (p) => outputs.has(p));
        return found !== undefined ? outputs.get(found) : undefined;
      }) as TaskContext<TContext>['output'],
      outputAt: <T = unknown>(p: string): T | undefined => outputs.get(p) as T | undefined,
      status: (target: string | NodeRef<any>) => {
        const found = resolveLexical(
          scopePath,
          target,
          (p) => engine.statusAt(p) !== null || outputs.has(p),
        );
        return found !== undefined
          ? ((engine.statusAt(found) ?? 'completed') as NodeStatus)
          : undefined;
      },
      statusAt: (p: string) => (engine.statusAt(p) ?? undefined) as NodeStatus | undefined,
      error: (target: string | NodeRef<any>) => {
        const found = resolveLexical(scopePath, target, (p) => jsErrors.has(p));
        return found !== undefined ? jsErrors.get(found) : undefined;
      },
      getMetadata: <T = unknown>(key: string) => metadata.get(key) as T | undefined,
      setMetadata: (key: string, value: unknown) => {
        const cloned = value === undefined ? null : cloneJsonData(value);
        if (value === undefined) metadata.delete(key);
        else metadata.set(key, cloned);
        stepEngine({
          type: 'checkpointMetadataUpdated',
          key,
          value: cloned,
          timestamp: new Date().toISOString(),
        });
      },
      flushCheckpoint: async () => {
        stepEngine({ type: 'flushCheckpoint', timestamp: new Date().toISOString() });
        await checkpointWriteTail;
        if (checkpointWriteError !== undefined) {
          throw checkpointWriteError;
        }
      },
    });

    const getController = (path: string): AbortController => {
      let ac = nodeControllers.get(path);
      if (!ac) {
        ac = new AbortController();
        nodeControllers.set(path, ac);
      }
      return ac;
    };

    const collectChildrenOutputs = (parentPath: string): Record<string, unknown> => {
      const childPaths = childPathsByParent.get(parentPath) ?? [];
      const rec: Record<string, unknown> = {};
      for (const cp of childPaths) {
        if (engine.statusAt(cp) === 'completed') {
          const seg = cp.slice(cp.lastIndexOf('/') + 1);
          rec[seg] = outputs.get(cp);
        }
      }
      return rec;
    };

    const assembleCompositeOutput = (path: string, nodeKind: string): void => {
      if (inCatchSet.has(path)) {
        if (!outputs.has(path)) {
          outputs.set(path, collectChildrenOutputs(path));
        }
        return;
      }
      if (nodeKind === 'branch') {
        const chosen = branchCaseByPath.get(path);
        const snap = engine.snapshot() as unknown as GraphCheckpoint;
        const snapOut = snap.outputs[path] as { branch?: string | null } | undefined;
        const branchName = chosen !== undefined ? chosen : (snapOut?.branch ?? undefined);
        outputs.set(path, {
          branch: branchName,
          outputs: collectChildrenOutputs(path),
        });
      } else if (nodeKind === 'expand') {
        outputs.set(path, collectChildrenOutputs(path));
      } else if (nodeKind === 'loop') {
        const snap = engine.snapshot() as unknown as GraphCheckpoint;
        const snapOut = snap.outputs[path] as Record<string, unknown> | undefined;
        const nativeIters = loopIterOutputs.get(path);
        if (snapOut) {
          outputs.set(path, {
            ...snapOut,
            ...(nativeIters && nativeIters.length === snapOut['iterations']
              ? { outputs: nativeIters }
              : {}),
          });
        }
      }
    };

    const stepQueue: Array<Record<string, unknown>> = [];
    let stepping = false;

    const stepEngine = (event: Record<string, unknown>): void => {
      if (runSettled) return;
      stepQueue.push(event);
      if (stepping) return;
      stepping = true;
      try {
        while (stepQueue.length > 0 && !runSettled) {
          const next = stepQueue.shift()!;
          let actions: Array<Record<string, unknown>>;
          try {
            actions = engine.step(next);
          } catch (err) {
            runSettled = true;
            stepQueue.length = 0;
            const gErr = toGraphError(err, { graphId: graph.id });
            runOutcome.status = 'failed';
            runOutcome.error = gErr;
            releaseAllResources(gErr.message);
            resolveDone();
            return;
          }
          handleActions(actions);
        }
      } finally {
        stepping = false;
      }
    };

    const handleActions = (actions: Array<Record<string, unknown>>): void => {
      const slotRequests: NativeSlotRequest[] = [];
      const slotReqIds: number[] = [];
      const releases: number[] = [];

      for (const action of actions) {
        const type = action['type'] as string;
        switch (type) {
          case 'requestSlot': {
            slotReqIds.push(action['requestId'] as number);
            slotRequests.push({
              lane: action['lane'] as string,
              slots: action['slots'] as number,
              priority: action['priority'] as NativeSlotPriority,
              tag: action['executionPath'] as string,
            });
            break;
          }
          case 'updateSlotPriority': {
            const wid = reqToWaiter.get(action['requestId'] as number);
            if (wid !== undefined) {
              this.#pool._updatePriority(wid, action['priority'] as NativeSlotPriority);
            }
            break;
          }
          case 'releaseSlot': {
            releases.push(action['leaseId'] as number);
            break;
          }
          case 'runTask': {
            const executionPath = action['executionPath'] as string;
            const nodeId = action['nodeId'] as string;
            const scopePath = action['scopePath'] as string[];
            const attempt = action['attempt'] as number;
            const timeoutMs = action['timeoutMs'] as number | undefined;
            const node = ensureNodeRegistered(executionPath) as TaskNode<TContext> | undefined;
            if (!node) {
              stepEngine({
                type: 'taskFailed',
                executionPath,
                message: `Missing JS task handler for '${executionPath}'`,
                code: 'GRAPH_ENGINE_PROTOCOL',
                shouldRetry: false,
              });
              break;
            }
            const nodeAc = getController(executionPath);
            void runTaskAsync(node, executionPath, nodeId, scopePath, attempt, timeoutMs, nodeAc.signal);
            break;
          }
          case 'evalRunWhen': {
            const executionPath = action['executionPath'] as string;
            const nodeId = action['nodeId'] as string;
            const scopePath = action['scopePath'] as string[];
            const node = ensureNodeRegistered(executionPath);
            const pred = node && typeof node.runWhen === 'function' ? node.runWhen : undefined;
            const ctx = makeContext(executionPath, nodeId, scopePath, 1, getController(executionPath).signal);
            void Promise.resolve()
              .then(() => (pred ? pred(ctx) : true))
              .then(
                (shouldRun) =>
                  stepEngine({
                    type: 'runWhenEvaluated',
                    executionPath,
                    shouldRun: Boolean(shouldRun),
                    timestamp: new Date().toISOString(),
                  }),
                (err) => reportControlFailure(executionPath, nodeId, err),
              );
            break;
          }
          case 'evalBranch': {
            const executionPath = action['executionPath'] as string;
            const nodeId = action['nodeId'] as string;
            const scopePath = action['scopePath'] as string[];
            const node = ensureNodeRegistered(executionPath) as BranchNode<TContext>;
            const ctx = makeContext(executionPath, nodeId, scopePath, 1, getController(executionPath).signal);
            void Promise.resolve()
              .then(() => node.select(ctx))
              .then(
                (raw) => {
                  const selectedCase =
                    typeof raw === 'boolean' ? (raw ? 'then' : 'else') : (raw ?? null);
                  branchCaseByPath.set(executionPath, selectedCase ?? undefined);
                  if (selectedCase && Object.hasOwn(node.cases, selectedCase)) {
                    const children = node.cases[selectedCase]!;
                    childPathsByParent.set(
                      executionPath,
                      children.map((c) => `${executionPath}/${selectedCase}/${c.id}`),
                    );
                  }
                  stepEngine({
                    type: 'branchSelected',
                    executionPath,
                    selectedCase,
                    timestamp: new Date().toISOString(),
                  });
                },
                (err) => reportControlFailure(executionPath, nodeId, err),
              );
            break;
          }
          case 'evalExpandDiscover': {
            const executionPath = action['executionPath'] as string;
            const nodeId = action['nodeId'] as string;
            const scopePath = action['scopePath'] as string[];
            const node = ensureNodeRegistered(executionPath) as ExpandNode<TContext>;
            const ctx = makeContext(executionPath, nodeId, scopePath, 1, getController(executionPath).signal);
            void Promise.resolve()
              .then(() => node.discover!(ctx))
              .then(
                (manifest) => {
                  const cloned = cloneJsonData(manifest);
                  stepEngine({
                    type: 'expandDiscovered',
                    executionPath,
                    manifest: cloned,
                    timestamp: new Date().toISOString(),
                  });
                },
                (err) => reportControlFailure(executionPath, nodeId, err),
              );
            break;
          }
          case 'evalExpandBuild': {
            const executionPath = action['executionPath'] as string;
            const nodeId = action['nodeId'] as string;
            const scopePath = action['scopePath'] as string[];
            const manifest = action['manifest'];
            const node = ensureNodeRegistered(executionPath) as ExpandNode<TContext>;
            const ctx = makeContext(executionPath, nodeId, scopePath, 1, getController(executionPath).signal);
            void Promise.resolve()
              .then(() =>
                node.discover
                  ? (node.build as (m: unknown, c: TaskContext<TContext>) => unknown)(
                      cloneJsonData(manifest),
                      ctx,
                    )
                  : (node.build as (c: TaskContext<TContext>) => unknown)(ctx),
              )
              .then(
                (built) => {
                  const children = built as readonly GraphNode<TContext>[];
                  registerNodes(executionPath.split('/'), children);
                  childPathsByParent.set(
                    executionPath,
                    children.map((c) => `${executionPath}/${c.id}`),
                  );
                  stepEngine({
                    type: 'expandBuilt',
                    executionPath,
                    nodes: children.map((c) => serializeNodeDef(c)),
                    timestamp: new Date().toISOString(),
                  });
                },
                (err) => reportControlFailure(executionPath, nodeId, err),
              );
            break;
          }
          case 'evalLoopCondition': {
            const executionPath = action['executionPath'] as string;
            const nodeId = action['nodeId'] as string;
            const scopePath = action['scopePath'] as string[];
            const kind = action['kind'] as 'while' | 'until';
            const iteration = action['iteration'] as number;
            const node = ensureNodeRegistered(executionPath) as LoopNode<TContext>;
            const ctx = makeContext(executionPath, nodeId, scopePath, 1, getController(executionPath).signal);
            const fn = kind === 'while' ? node.while! : node.until!;
            void Promise.resolve()
              .then(() => fn(ctx, iteration))
              .then(
                (res) =>
                  stepEngine({
                    type: 'loopConditionEvaluated',
                    executionPath,
                    result: Boolean(res),
                    timestamp: new Date().toISOString(),
                  }),
                (err) => reportControlFailure(executionPath, nodeId, err),
              );
            break;
          }
          case 'evalLoopBody': {
            const executionPath = action['executionPath'] as string;
            const nodeId = action['nodeId'] as string;
            const scopePath = action['scopePath'] as string[];
            const iteration = action['iteration'] as number;
            const node = ensureNodeRegistered(executionPath) as LoopNode<TContext>;
            const ctx = makeContext(executionPath, nodeId, scopePath, 1, getController(executionPath).signal);
            const bodyFn = node.body as (i: number, c: TaskContext<TContext>) => unknown;
            void Promise.resolve()
              .then(() => bodyFn(iteration, ctx))
              .then(
                (built) => {
                  const children = built as readonly GraphNode<TContext>[];
                  const iterNum = iteration + 1;
                  const iterPath = `${executionPath}/iter-${iterNum}`;
                  const iterPrefix = [...executionPath.split('/'), `iter-${iterNum}`];
                  registerNodes(iterPrefix, children);
                  childPathsByParent.set(
                    iterPath,
                    children.map((c) => `${iterPath}/${c.id}`),
                  );
                  stepEngine({
                    type: 'loopBodyBuilt',
                    executionPath,
                    nodes: children.map((c) => serializeNodeDef(c)),
                    timestamp: new Date().toISOString(),
                  });
                },
                (err) => reportControlFailure(executionPath, nodeId, err),
              );
            break;
          }
          case 'evalCatch': {
            const executionPath = action['executionPath'] as string;
            const nodeId = action['nodeId'] as string;
            const scopePath = action['scopePath'] as string[];
            const detail = action['error'] as FailureDetailWire;
            const node = ensureNodeRegistered(executionPath)!;
            const gErr = buildJsError(detail);
            inCatchSet.add(executionPath);
            const ctx = makeContext(executionPath, nodeId, scopePath, 1, getController(executionPath).signal);
            void Promise.resolve()
              .then(() => node.catch!(ctx, gErr))
              .then(
                (catchNodes) => {
                  const catchPrefix = [...executionPath.split('/'), 'catch'];
                  registerNodes(catchPrefix, catchNodes);
                  childPathsByParent.set(
                    executionPath,
                    catchNodes.map((c) => `${catchPrefix.join('/')}/${c.id}`),
                  );
                  stepEngine({
                    type: 'catchCompleted',
                    executionPath,
                    nodes: catchNodes.map((c) => serializeNodeDef(c)),
                    timestamp: new Date().toISOString(),
                  });
                },
                (err) => {
                  const catchErr = toGraphError(err, { graphId: graph.id, nodeId, executionPath });
                  jsErrors.set(executionPath, catchErr);
                  stepEngine({
                    type: 'catchFailed',
                    executionPath,
                    message: catchErr.message,
                    code: catchErr.code,
                    timestamp: new Date().toISOString(),
                  });
                },
              );
            break;
          }
          case 'scheduleTimer': {
            const timerId = action['timerId'] as number;
            const executionPath = action['executionPath'] as string;
            const delayMs = action['delayMs'] as number;
            const attempt = action['attempt'] as number;
            const infra = action['infra'] as boolean;
            const node = ensureNodeRegistered(executionPath) as TaskNode<TContext> | undefined;
            const lastErr = pendingTaskErrors.get(executionPath);
            const fire = () => {
              timers.delete(timerId);
              stepEngine({
                type: 'retryTimerFired',
                timerId,
                timestamp: new Date().toISOString(),
              });
            };
            void Promise.resolve()
              .then(() => node?.retry?.onRetry?.({ attempt, infra, delayMs, error: lastErr }))
              .catch(() => undefined)
              .then(() => {
                if (runSettled || engine.isFinished || getController(executionPath).signal.aborted) return;
                const handle = setTimeout(fire, delayMs);
                timers.set(timerId, handle);
              });
            break;
          }
          case 'cancelNode': {
            const executionPath = action['executionPath'] as string;
            const requestId = action['requestId'] as number | undefined;
            const timerId = action['timerId'] as number | undefined;
            const reason = action['reason'] as string;
            const ac = getController(executionPath);
            if (!ac.signal.aborted) {
              ac.abort(new GraphError(reason, { code: 'GRAPH_CANCELLED', graphId: graph.id, executionPath }));
            }
            if (requestId !== undefined) {
              const wid = reqToWaiter.get(requestId);
              if (wid !== undefined) {
                reqToWaiter.delete(requestId);
                this.#pool._cancelWaiter(wid);
              }
            }
            if (timerId !== undefined) {
              const handle = timers.get(timerId);
              if (handle) {
                clearTimeout(handle);
                timers.delete(timerId);
              }
            }
            break;
          }
          case 'saveCheckpoint': {
            const snap = action['snapshot'] as unknown as GraphCheckpoint;
            // Snapshot any newly completed loop iteration outputs into native JS list
            for (const [lp, decision] of Object.entries(snap.decisions)) {
              if (decision.kind === 'loop') {
                const count = decision.completedIterations;
                const existing = loopIterOutputs.get(lp) ?? [];
                while (existing.length < count) {
                  const iterNum = existing.length + 1;
                  const iterPath = `${lp}/iter-${iterNum}`;
                  const node = ensureNodeRegistered(lp) as LoopNode<TContext> | undefined;
                  const iterChildPaths =
                    childPathsByParent.get(iterPath)
                    ?? (node && Array.isArray(node.body)
                      ? node.body.map((c) => `${iterPath}/${c.id}`)
                      : undefined);
                  if (iterChildPaths !== undefined) {
                    const rec: Record<string, unknown> = {};
                    for (const cp of iterChildPaths) {
                      if (outputs.has(cp)) {
                        rec[cp.slice(cp.lastIndexOf('/') + 1)] = outputs.get(cp);
                      }
                    }
                    existing.push(rec);
                  } else {
                    const snapIter = decision.iterationOutputs?.[iterNum - 1];
                    existing.push(
                      snapIter && typeof snapIter === 'object' && !Array.isArray(snapIter)
                        ? { ...(snapIter as Record<string, unknown>) }
                        : {},
                    );
                  }
                }
                loopIterOutputs.set(lp, existing);
              }
            }
            queueSaveCheckpoint(snap);
            break;
          }
          case 'emitEvent': {
            const raw = action['event'] as Record<string, unknown>;
            const evType = raw['type'] as GraphEvent['type'];
            const executionPath = raw['executionPath'] as string;
            const nodeId = raw['nodeId'] as string;
            const nodeKind = raw['nodeKind'] as GraphEvent['nodeKind'];
            const now = new Date().toISOString();
            if (evType === 'node-start') {
              nodeStartTimes.set(executionPath, now);
              if (nodeKind === 'branch') {
                // Pre-populate childPathsByParent when resuming from checkpointed branch decision
                const snap = engine.snapshot() as unknown as GraphCheckpoint;
                const dec = snap.decisions[executionPath];
                const bNode = ensureNodeRegistered(executionPath) as BranchNode<TContext> | undefined;
                if (dec?.kind === 'branch' && dec.case && bNode && Object.hasOwn(bNode.cases, dec.case)) {
                  branchCaseByPath.set(executionPath, dec.case);
                  childPathsByParent.set(
                    executionPath,
                    bNode.cases[dec.case]!.map((c) => `${executionPath}/${dec.case}/${c.id}`),
                  );
                }
              }
            } else if (evType === 'node-complete') {
              assembleCompositeOutput(executionPath, nodeKind);
            } else if (evType === 'node-failed') {
              const detail = raw['error'] as FailureDetailWire;
              jsErrors.set(executionPath, buildJsError(detail));
            }
            if (options.onEvent) {
              const startTs = nodeStartTimes.get(executionPath) ?? now;
              const ev: GraphEvent = {
                type: evType,
                graphId: graph.id,
                nodeId,
                nodeKind,
                executionPath,
                attempt: (raw['attempt'] as number | undefined) ?? 0,
                startedAt: startTs,
                ...(evType !== 'node-start'
                  ? {
                      finishedAt: now,
                      durationMs: Math.max(0, Date.parse(now) - Date.parse(startTs)),
                    }
                  : {}),
                ...(evType === 'node-complete' ? { output: outputs.get(executionPath) } : {}),
                ...(evType === 'node-failed' ? { error: jsErrors.get(executionPath) } : {}),
                ...(raw['reason'] !== undefined
                  ? { reason: raw['reason'] as GraphEvent['reason'] }
                  : {}),
              };
              eventTail = eventTail.then(() => options.onEvent!(ev)).catch(() => undefined);
            }
            break;
          }
          case 'finished': {
            runSettled = true;
            runOutcome.status = action['status'] as GraphRunStatus;
            const errDetail = action['error'] as FailureDetailWire | undefined;
            if (errDetail) {
              runOutcome.error = buildJsError(errDetail);
            }
            resolveDone();
            break;
          }
        }
      }

      // Atomic batch submission BEFORE releasing finishing slots!
      if (slotRequests.length > 0) {
        this.#pool._submitBatch(
          slotRequests,
          (idx, lease) => {
            const reqId = slotReqIds[idx]!;
            reqToWaiter.delete(reqId);
            if (runSettled) {
              this.#pool._releaseSlot(lease.leaseId);
              return;
            }
            activeLeases.add(lease.leaseId);
            stepEngine({
              type: 'slotGranted',
              requestId: reqId,
              leaseId: lease.leaseId,
            });
          },
          (idx, waiterId) => {
            const reqId = slotReqIds[idx]!;
            if (!runSettled && !engine.isFinished) {
              reqToWaiter.set(reqId, waiterId);
            }
          },
        );
      }

      for (const leaseId of releases) {
        activeLeases.delete(leaseId);
        this.#pool._releaseSlot(leaseId);
      }
    };

    const reportControlFailure = (executionPath: string, nodeId: string, err: unknown): void => {
      const gErr = toGraphError(err, { graphId: graph.id, nodeId, executionPath });
      pendingTaskErrors.set(executionPath, err);
      jsErrors.set(executionPath, gErr);
      stepEngine({
        type: 'taskFailed',
        executionPath,
        message: gErr.message,
        code: gErr.code,
        isTransient: false,
        shouldRetry: false,
        timestamp: new Date().toISOString(),
      });
    };

    const runTaskAsync = async (
      node: TaskNode<TContext>,
      executionPath: string,
      nodeId: string,
      scopePath: readonly string[],
      attempt: number,
      timeoutMs: number | undefined,
      nodeSignal: AbortSignal,
    ): Promise<void> => {
      let timer: ReturnType<typeof setTimeout> | undefined;
      let timedOut = false;
      const localAc = new AbortController();
      const onParentAbort = () => localAc.abort(nodeSignal.reason);
      if (nodeSignal.aborted) localAc.abort(nodeSignal.reason);
      else nodeSignal.addEventListener('abort', onParentAbort, { once: true });

      try {
        const ctx = makeContext(executionPath, nodeId, scopePath, attempt, localAc.signal);
        const taskPromise = Promise.resolve().then(() => node.run(ctx));
        let value: unknown;

        if (timeoutMs !== undefined && timeoutMs > 0) {
          taskPromise.catch(() => undefined);
          const timeoutPromise = new Promise<never>((_res, rej) => {
            timer = setTimeout(() => {
              if (localAc.signal.aborted) return;
              timedOut = true;
              const tErr = new GraphTimeoutError(`Task '${nodeId}' timed out after ${timeoutMs}ms`, {
                graphId: graph.id,
                nodeId,
                executionPath,
              });
              localAc.abort(tErr);
              rej(tErr);
            }, timeoutMs);
          });
          value = await Promise.race([taskPromise, timeoutPromise]);
        } else {
          value = await taskPromise;
        }

        // Preserve exact native JS value (even Map/Set/class instances!) while always
        // recording finite JSON outputs into `result.checkpoint` even without an adapter.
        outputs.set(executionPath, value);
        const jsonOut = tryCloneFiniteJson(value);
        stepEngine({
          type: 'taskCompleted',
          executionPath,
          ...(jsonOut !== undefined ? { output: jsonOut } : {}),
          timestamp: new Date().toISOString(),
        });
      } catch (err) {
        const actualErr =
          timedOut && !(err instanceof GraphTimeoutError)
            ? new GraphTimeoutError(`Task '${nodeId}' timed out after ${timeoutMs}ms`, {
                graphId: graph.id,
                nodeId,
                executionPath,
                cause: err,
              })
            : err;
        pendingTaskErrors.set(executionPath, actualErr);
        const gErr = toGraphError(actualErr, {
          graphId: graph.id,
          nodeId,
          executionPath,
          fallbackCode: timedOut ? 'GRAPH_TIMEOUT' : 'GRAPH_NODE_FAILED',
        });
        jsErrors.set(executionPath, gErr);

        const retry = node.retry;
        const isTransient = Boolean(retry?.isTransient?.(actualErr));
        const shouldRetry = retry?.shouldRetry ? retry.shouldRetry(actualErr, attempt) : true;
        const rawHint = retry?.retryAfterMs?.(actualErr);
        const retryAfterMs =
          rawHint !== undefined && Number.isFinite(rawHint) && rawHint >= 0
            ? Math.floor(rawHint)
            : undefined;

        stepEngine({
          type: 'taskFailed',
          executionPath,
          message: gErr.message,
          code: gErr.code,
          isTransient,
          shouldRetry,
          ...(retryAfterMs !== undefined ? { retryAfterMs } : {}),
          timestamp: new Date().toISOString(),
        });
      } finally {
        if (timer) clearTimeout(timer);
        nodeSignal.removeEventListener('abort', onParentAbort);
      }
    };

    // Wire external AbortSignal and graph-level timeoutMs
    let removeExternalAbort: (() => void) | undefined;
    if (options.signal) {
      if (options.signal.aborted) {
        stepEngine({
          type: 'cancel',
          reason: abortToGraphError(options.signal).message,
          timedOut: false,
          timestamp: new Date().toISOString(),
        });
      } else {
        const onAbort = () => {
          stepEngine({
            type: 'cancel',
            reason: abortToGraphError(options.signal!).message,
            timedOut: false,
            timestamp: new Date().toISOString(),
          });
        };
        options.signal.addEventListener('abort', onAbort, { once: true });
        removeExternalAbort = () => options.signal!.removeEventListener('abort', onAbort);
      }
    }

    let graphTimeoutHandle: ReturnType<typeof setTimeout> | undefined;
    if (options.timeoutMs !== undefined && options.timeoutMs > 0) {
      graphTimeoutHandle = setTimeout(() => {
        stepEngine({
          type: 'cancel',
          reason: `Graph '${graph.id}' timed out after ${options.timeoutMs}ms`,
          timedOut: true,
          timestamp: new Date().toISOString(),
        });
      }, options.timeoutMs);
    }

    // Start the state machine!
    stepEngine({ type: 'start', timestamp: startedAt });
    await donePromise;

    if (graphTimeoutHandle) clearTimeout(graphTimeoutHandle);
    removeExternalAbort?.();
    releaseAllResources();

    await checkpointWriteTail;
    await eventTail;

    if (checkpointWriteError !== undefined) {
      throw checkpointWriteError;
    }

    if (runOutcome.error && onFailure === 'fail-fast' && runOutcome.status === 'failed') {
      throw runOutcome.error;
    }

    const finalSnapshot = engine.snapshot() as unknown as GraphCheckpoint;
    const statuses = engine.statuses() as Record<string, NodeStatus>;
    const outputsRecord: Record<string, unknown> = {};
    for (const [k, v] of outputs) outputsRecord[k] = v;
    const rootOutputs: Record<string, unknown> = {};
    for (const rootNode of graph.nodes) {
      const p = `${graph.id}/${rootNode.id}`;
      if (statuses[p] === 'completed') {
        rootOutputs[rootNode.id] = outputs.get(p);
      }
    }

    return {
      graphId: graph.id,
      status: runOutcome.status,
      outputs: outputsRecord,
      rootOutputs,
      statuses,
      context,
      startedAt,
      finishedAt: new Date().toISOString(),
      checkpoint: finalSnapshot,
      ...(runOutcome.error ? { error: runOutcome.error } : {}),
    };
  }
}
