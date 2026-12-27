/**
 * Internal active-run state, per-scope AbortController tree, lexical
 * TaskContext builder, task timeout wrapper, and serialized checkpoint helpers.
 *
 * @module graph/run-context
 */

import type { LaneWaiter } from './lane-pool.js';
import {
  GraphError,
  GraphTimeoutError,
  type DagNodeMetrics,
  type FailurePolicy,
  type GraphCheckpoint,
  type GraphDefinition,
  type GraphNode,
  type GraphRunOptions,
  type GraphRunResult,
  type GraphRunStatus,
  type NodeDependency,
  type NodeRef,
  type NodeStatus,
  type TaskContext,
} from './types.js';

export interface ScopeState {
  readonly id: string;
  readonly onFailure: FailurePolicy;
  /** Aborted when the graph is externally cancelled or times out. */
  readonly cleanupController: AbortController;
  /** Aborted on external cancel/timeout, parent normal abort, or fail-fast within this scope. */
  readonly normalController: AbortController;
  failFastTriggered: boolean;
  detach(): void;
}

export function createRootScope(
  graphId: string,
  onFailure: FailurePolicy,
  rootController: AbortController,
): ScopeState {
  const normalController = new AbortController();
  const onAbort = (): void => {
    if (!normalController.signal.aborted) {
      normalController.abort(rootController.signal.reason);
    }
  };
  if (rootController.signal.aborted) {
    onAbort();
  } else {
    rootController.signal.addEventListener('abort', onAbort, { once: true });
  }
  return {
    id: graphId,
    onFailure,
    cleanupController: rootController,
    normalController,
    failFastTriggered: false,
    detach: () => {
      rootController.signal.removeEventListener('abort', onAbort);
    },
  };
}

export function createChildScope(
  id: string,
  onFailure: FailurePolicy,
  parent: ScopeState,
  isolateFromParentFailFast: boolean,
): ScopeState {
  const cleanupController = new AbortController();
  const normalController = new AbortController();

  const onParentCleanup = (): void => {
    const reason = parent.cleanupController.signal.reason;
    if (!cleanupController.signal.aborted) cleanupController.abort(reason);
    if (!normalController.signal.aborted) normalController.abort(reason);
  };
  const onParentNormal = (): void => {
    if (!normalController.signal.aborted) {
      normalController.abort(parent.normalController.signal.reason);
    }
  };

  if (parent.cleanupController.signal.aborted) {
    onParentCleanup();
  } else {
    parent.cleanupController.signal.addEventListener('abort', onParentCleanup, { once: true });
  }

  if (!isolateFromParentFailFast) {
    if (parent.normalController.signal.aborted) {
      onParentNormal();
    } else {
      parent.normalController.signal.addEventListener('abort', onParentNormal, { once: true });
    }
  }

  return {
    id,
    onFailure,
    cleanupController,
    normalController,
    failFastTriggered: false,
    detach: () => {
      parent.cleanupController.signal.removeEventListener('abort', onParentCleanup);
      if (!isolateFromParentFailFast) {
        parent.normalController.signal.removeEventListener('abort', onParentNormal);
      }
    },
  };
}

export interface LiveNode<TContext> {
  readonly executionPath: string;
  readonly pathSegments: readonly string[];
  readonly scopePath: readonly string[];
  readonly scope: ScopeState;
  readonly node: GraphNode<TContext>;
  readonly dependencies: readonly string[];
  readonly parentBarrier?: string;
  readonly inCleanupHandler: boolean;
  readonly declarationOrder: number;
  status: NodeStatus;
  upstreamFailed: boolean;
  inCatch: boolean;
  output?: unknown;
  error?: GraphError;
  metrics?: DagNodeMetrics;
  exactTail?: bigint;
  exactWeight?: bigint;
  activeChildren?: string[];
  activeScope?: ScopeState;
  branchCase?: string;
  loopState?: {
    iteration: number;
    outputs: Record<string, unknown>[];
    converged: boolean;
    phase: 'body' | 'recover';
    pendingBodyOutputs?: Record<string, unknown>;
  };
  waiter?: LaneWaiter;
}

export interface ActiveRun<TContext> {
  readonly graph: GraphDefinition<TContext>;
  readonly context: TContext;
  readonly options: GraphRunOptions;
  readonly onFailure: FailurePolicy;
  readonly startedAt: string;
  /** Aborted only on external `options.signal` or graph-level `options.timeoutMs`. */
  readonly controller: AbortController;
  readonly rootScope: ScopeState;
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

export function resolveDepId(dep: NodeDependency): string {
  return typeof dep === 'string' ? dep : dep.id;
}

export function wrapGraphError(
  graphId: string,
  nodeId: string,
  executionPath: string,
  error: unknown,
): GraphError {
  if (error instanceof GraphError) return error;
  const message = error instanceof Error ? error.message : String(error);
  return new GraphError(message, graphId, nodeId, executionPath, error);
}

export async function persistCheckpoint<TContext>(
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

export function buildTaskContext<TContext>(
  run: ActiveRun<TContext>,
  entry: LiveNode<TContext>,
  attempt: number,
  signal: AbortSignal,
  startedAt: string,
  scopeOverride?: readonly string[],
): TaskContext<TContext> {
  const searchScope = scopeOverride ?? entry.scopePath;

  const findLexicalPath = (
    target: string | NodeRef<any>,
    predicate: (path: string) => boolean,
  ): string | undefined => {
    const id = resolveDepId(target);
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

  const output = <T = unknown>(target: string | NodeRef<T>): T | undefined => {
    const found = findLexicalPath(target, (p) => Object.hasOwn(run.checkpointOutputs, p));
    return found !== undefined ? (run.checkpointOutputs[found] as T) : undefined;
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
    output: output as TaskContext<TContext>['output'],
    outputAt: <T = unknown>(executionPath: string): T | undefined =>
      Object.hasOwn(run.checkpointOutputs, executionPath)
        ? (run.checkpointOutputs[executionPath] as T)
        : undefined,
    status: (target: string | NodeRef<any>): NodeStatus | undefined => {
      const found = findLexicalPath(
        target,
        (p) => run.nodes.has(p) || Object.hasOwn(run.checkpointOutputs, p),
      );
      if (found === undefined) return undefined;
      return run.nodes.get(found)?.status ?? 'completed';
    },
    statusAt: (executionPath: string): NodeStatus | undefined =>
      run.nodes.get(executionPath)?.status
      ?? (Object.hasOwn(run.checkpointOutputs, executionPath) ? 'completed' : undefined),
    error: (target: string | NodeRef<any>): Error | undefined => {
      const found = findLexicalPath(target, (p) => run.nodes.get(p)?.error !== undefined);
      return found !== undefined ? run.nodes.get(found)?.error : undefined;
    },
    getMetadata: <T = unknown>(key: string): T | undefined =>
      run.checkpointMetadata?.[key] as T | undefined,
    setMetadata: (key: string, value: unknown): void => {
      run.checkpointMetadata = { ...(run.checkpointMetadata ?? {}), [key]: value };
    },
    flushCheckpoint: () => persistCheckpoint(run, 'running'),
  };
}

export async function runWithOptionalTimeout<T>(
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

export function buildRunResult<TContext>(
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
