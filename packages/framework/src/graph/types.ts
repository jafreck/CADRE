/**
 * Composable graph primitives and weighted ready-DAG scheduler contracts.
 *
 * @module graph/types
 */

export type MaybePromise<T> = T | Promise<T>;

export type RunCondition = 'all-succeeded' | 'any-failed' | 'always';

export type FailurePolicy = 'fail-fast' | 'continue';

export type NodeStatus = 'pending' | 'running' | 'completed' | 'failed' | 'skipped';

export interface NodeRef<TOutput = unknown> {
  readonly id: string;
  /** @internal Phantom property carrying the node's output type for typed `ctx.output(node)` lookups. */
  readonly __outputType?: TOutput;
}

export type NodeDependency = string | NodeRef<any>;

export type GraphRunStatus = 'completed' | 'failed' | 'running' | 'cancelled' | 'timed-out';

export interface RetryEvent {
  readonly attempt: number;
  readonly infra: boolean;
  readonly delayMs: number;
  readonly error: unknown;
}

export interface RetryPolicy {
  /** Maximum logical attempts (including the initial attempt). Defaults to `1`. */
  readonly maxAttempts?: number;
  /** Independent retry budget for transient/infra failures (does not consume `maxAttempts`). */
  readonly maxInfraRetries?: number;
  /** Classifier distinguishing transient/infra errors from logical errors. */
  readonly isTransient?: (error: unknown) => boolean;
  /** Backoff strategy between retries (default: `'exponential'`). */
  readonly backoff?: 'fixed' | 'linear' | 'exponential';
  /** Base delay in ms (default: `500`). */
  readonly baseDelayMs?: number;
  /** Maximum backoff delay in ms (default: `30_000`). */
  readonly maxDelayMs?: number;
  /** Optional extractor returning server-hinted retry delay (ms) for an error. */
  readonly retryAfterMs?: (error: unknown) => number | undefined;
  /** Optional predicate to stop logical retries early. */
  readonly shouldRetry?: (error: unknown, attempt: number) => boolean;
  /** Hook invoked before sleeping for a retry. */
  readonly onRetry?: (event: RetryEvent) => MaybePromise<void>;
  /** Injectable sleep for deterministic, zero-delay unit testing. */
  readonly sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
}

export interface DagNode {
  readonly id: string;
  readonly dependsOn?: readonly string[];
  /** Work cost used for exact critical-path scheduling (defaults to `1`). */
  readonly weight?: number;
}

export interface DagNodeMetrics {
  readonly weight: number;
  readonly criticalPathTail: number;
  readonly remainingSerialSteps: number;
  readonly downstreamIds: readonly string[];
  readonly downstreamCount: number;
}

export interface DagPlanOptions {
  readonly nodes: readonly DagNode[];
  readonly label?: string;
  readonly completed?: ReadonlySet<string>;
}

export interface DagPlan {
  readonly topologicalOrder: readonly string[];
  readonly readyOrder: readonly string[];
  readonly nodes: ReadonlyMap<string, DagNodeMetrics>;
  readonly maxDependencyDepth: number;
  readonly maxConcurrentNodes: number;
  readonly effectiveParallelWidth: number;
  readonly serializationRatio: number;
}

export interface TaskContext<TContext = Record<string, unknown>> {
  readonly graphId: string;
  readonly nodeId: string;
  readonly executionPath: string;
  readonly pathSegments: readonly string[];
  readonly attempt: number;
  readonly startedAt: string;
  readonly signal: AbortSignal;
  readonly context: TContext;
  /** Lexical scope lookup: resolves a node reference or `id` in current scope, then parent scopes. */
  output<TOutput>(ref: NodeRef<TOutput>): TOutput | undefined;
  output<T = unknown>(id: string): T | undefined;
  /** Exact execution-path lookup. */
  outputAt<T = unknown>(executionPath: string): T | undefined;
  /** Lexical scope status lookup. */
  status(target: string | NodeRef<any>): NodeStatus | undefined;
  /** Exact execution-path status lookup. */
  statusAt(executionPath: string): NodeStatus | undefined;
  /** Lexical scope error lookup (useful in `runWhen: 'any-failed' | 'always'` nodes). */
  error(target: string | NodeRef<any>): Error | undefined;
  /** Read consumer-owned checkpoint metadata. */
  getMetadata<T = unknown>(key: string): T | undefined;
  /** Mutate consumer-owned checkpoint metadata. */
  setMetadata(key: string, value: unknown): void;
  /** Persist the current checkpoint snapshot immediately. */
  flushCheckpoint(): Promise<void>;
}

export interface GraphNodeBase<TContext = Record<string, unknown>> {
  readonly id: string;
  readonly name?: string;
  readonly description?: string;
  readonly dependsOn?: readonly NodeDependency[];
  /** Scheduling weight (finite non-negative; default `1`). Drives critical-path priority. */
  readonly weight?: number;
  /**
   * Read-only dependency trigger condition (default: `'all-succeeded'`).
   * `'any-failed'` and `'always'` handlers run for fan-in observation/cleanup
   * under both `'continue'` and `'fail-fast'`, and never swallow upstream
   * failures. Use `catch` or `LoopNode.recover` for scheduled recovery.
   */
  readonly runWhen?: RunCondition;
  /**
   * Owner-side scheduled recovery subgraph. When this node fails, the scheduler
   * splices the returned nodes under `<path>/catch/...` into the global priority
   * queue. If the catch subgraph completes, this node recovers with its outputs;
   * if it fails, the error propagates to the parent scope.
   */
  readonly catch?: (
    ctx: TaskContext<TContext>,
    error: GraphError,
  ) => MaybePromise<readonly GraphNode<TContext>[]>;
  readonly metadata?: Readonly<Record<string, unknown>>;
}

export interface TaskNode<TContext = Record<string, unknown>, TOutput = unknown>
  extends GraphNodeBase<TContext>, NodeRef<TOutput> {
  readonly kind: 'task';
  /** Scheduler concurrency lane (default: `'default'`). */
  readonly lane?: string;
  /**
   * Number of lane slots occupied while running (default `1`).
   * Pass `0` only for instant in-process glue: zero-slot tasks bypass lane
   * capacity and critical-path `weight` ordering (all ready `slots: 0` siblings
   * launch concurrently even at `concurrency: 1`). For nested `scheduler.run()`
   * hierarchies, configure dedicated named `lanes` per level (or compose with
   * `expand`/`loop`/`branch` in a single graph) instead of `slots: 0`.
   */
  readonly slots?: number;
  readonly timeoutMs?: number;
  readonly retry?: RetryPolicy;
  readonly run: (ctx: TaskContext<TContext>) => MaybePromise<TOutput>;
  /** Optional inline value fallback when `run` fails after exhausting retries. */
  readonly onError?: (ctx: TaskContext<TContext>, error: Error) => MaybePromise<TOutput>;
}

export interface BranchNode<TContext = Record<string, unknown>>
  extends GraphNodeBase<TContext>, NodeRef<BranchResult> {
  readonly kind: 'branch';
  /** Sibling failure policy inside the chosen branch case (defaults to enclosing scope's `onFailure`). */
  readonly onFailure?: FailurePolicy;
  /**
   * Return a case key in `cases`, a boolean (`true` -> `'then'`, `false` -> `'else'`),
   * or `undefined` to skip. Returning a string key not present in `cases` throws a `GraphError`.
   */
  readonly select: (ctx: TaskContext<TContext>) => MaybePromise<string | boolean | undefined>;
  readonly cases: Readonly<Record<string, readonly GraphNode<TContext>[]>>;
}

export interface BranchResult {
  readonly branch: string | undefined;
  readonly outputs: Readonly<Record<string, unknown>>;
}

export type LoopTermination = 'while' | 'until' | 'max-iterations' | 'cancelled';

export interface LoopResult {
  readonly iterations: number;
  readonly outputs: readonly Record<string, unknown>[];
  readonly termination: LoopTermination;
  readonly converged: boolean;
  readonly exhausted: boolean;
  readonly skipped: boolean;
}

export interface LoopNode<TContext = Record<string, unknown>>
  extends GraphNodeBase<TContext>, NodeRef<LoopResult> {
  readonly kind: 'loop';
  readonly maxIterations: number;
  /** Sibling failure policy inside each loop iteration (defaults to enclosing scope's `onFailure`). */
  readonly onFailure?: FailurePolicy;
  /** Checked before each iteration (`iteration` is 0-based). Return `false` to stop. */
  readonly while?: (ctx: TaskContext<TContext>, iteration: number) => MaybePromise<boolean>;
  /**
   * Checked after each completed iteration (`iteration` is 1-based count completed).
   * Return `true` to stop. When `recover` is configured and `until` is omitted, the
   * loop automatically converges once an iteration's `body` succeeds cleanly.
   */
  readonly until?: (ctx: TaskContext<TContext>, iteration: number) => MaybePromise<boolean>;
  /** Static child nodes or factory invoked per iteration (0-based `iteration`). */
  readonly body:
    | readonly GraphNode<TContext>[]
    | ((iteration: number, ctx: TaskContext<TContext>) => MaybePromise<readonly GraphNode<TContext>[]>);
  /**
   * Owner-side iteration failure recovery subgraph. When an iteration's `body`
   * fails, the loop splices these nodes under `.../iter-k/recover/...` into the
   * global scheduler. If recovery succeeds, the loop advances to the next
   * iteration; if recovery fails or `maxIterations` is exhausted, the loop fails.
   */
  readonly recover?: (
    ctx: TaskContext<TContext>,
    error: GraphError,
    iteration: number,
  ) => MaybePromise<readonly GraphNode<TContext>[]>;
  /** Fail the loop node when `maxIterations` is reached without `while`/`until` convergence. */
  readonly requireConvergence?: boolean;
}

export interface ExpandPlanNode<TContext = Record<string, unknown>>
  extends GraphNodeBase<TContext>, NodeRef<Record<string, unknown>> {
  readonly kind: 'expand';
  /** Sibling failure policy for expanded children (defaults to enclosing scope's `onFailure`). */
  readonly onFailure?: FailurePolicy;
  readonly plan: (ctx: TaskContext<TContext>) => MaybePromise<readonly GraphNode<TContext>[]>;
  readonly discover?: undefined;
  readonly build?: undefined;
}

export interface ExpandManifestNode<TContext = Record<string, unknown>, TManifest = unknown>
  extends GraphNodeBase<TContext>, NodeRef<Record<string, unknown>> {
  readonly kind: 'expand';
  /** Sibling failure policy for expanded children (defaults to enclosing scope's `onFailure`). */
  readonly onFailure?: FailurePolicy;
  readonly plan?: undefined;
  /** Discover JSON-serializable manifest data once (persisted in checkpoint before admitting children). */
  readonly discover: (ctx: TaskContext<TContext>) => MaybePromise<TManifest>;
  /** Deterministically build child nodes from the committed manifest. */
  readonly build: (manifest: TManifest, ctx: TaskContext<TContext>) => MaybePromise<readonly GraphNode<TContext>[]>;
}

export type ExpandNode<TContext = Record<string, unknown>, TManifest = any> =
  | ExpandPlanNode<TContext>
  | ExpandManifestNode<TContext, TManifest>;

export type GraphNode<TContext = Record<string, unknown>> =
  | TaskNode<TContext, any>
  | BranchNode<TContext>
  | LoopNode<TContext>
  | ExpandNode<TContext, any>;

export interface GraphDefinition<TContext = Record<string, unknown>> {
  readonly id: string;
  readonly description?: string;
  readonly nodes: readonly GraphNode<TContext>[];
}

export interface ReadyTaskInfo {
  readonly graphId: string;
  readonly nodeId: string;
  readonly executionPath: string;
  readonly lane: string;
  readonly slots: number;
  readonly weight: number;
  readonly metrics: DagNodeMetrics;
  readonly declarationOrder: number;
  readonly metadata?: Readonly<Record<string, unknown>>;
}

export type ReadyTaskComparator = (a: ReadyTaskInfo, b: ReadyTaskInfo) => number;

export interface SchedulerOptions {
  /** Default concurrency cap when `lanes` is omitted (defaults to `Infinity`). */
  readonly concurrency?: number;
  /**
   * Named concurrency lanes (e.g., `{ agent: 4, verify: 2 }`).
   * When nesting separate `scheduler.run()` calls on a shared `Scheduler`, assign
   * each hierarchy level its own lane (e.g., `{ unit: c, task: c, work: c }`) to
   * avoid deadlock while preserving exact critical-path `weight` ordering.
   */
  readonly lanes?: Readonly<Record<string, number>>;
  /** Optional custom comparator for ready tasks (negative means `a` runs before `b`). */
  readonly compareReady?: ReadyTaskComparator;
}

export interface GraphCheckpoint {
  readonly graphId: string;
  readonly status: GraphRunStatus;
  readonly startedAt: string;
  readonly updatedAt: string;
  readonly outputs: Readonly<Record<string, unknown>>;
  readonly decisions: Readonly<Record<string, unknown>>;
  readonly metadata?: Readonly<Record<string, unknown>>;
  readonly error?: string;
}

export interface GraphCheckpointAdapter {
  load(graphId: string): MaybePromise<GraphCheckpoint | null>;
  save(snapshot: GraphCheckpoint): MaybePromise<void>;
}

export type GraphEventType =
  | 'node-start'
  | 'node-complete'
  | 'node-failed'
  | 'node-skipped'
  | 'node-cancelled';

export interface GraphEvent {
  readonly type: GraphEventType;
  readonly graphId: string;
  readonly nodeId: string;
  readonly nodeKind: GraphNode['kind'];
  readonly executionPath: string;
  readonly attempt: number;
  readonly startedAt: string;
  readonly finishedAt?: string;
  readonly durationMs?: number;
  readonly output?: unknown;
  readonly error?: GraphError;
  readonly reason?: 'checkpoint' | 'run-condition' | 'cancelled' | 'timed-out';
}

export interface GraphRunOptions {
  readonly checkpoint?: GraphCheckpointAdapter;
  /** Failure policy: `'fail-fast'` (default) aborts siblings; `'continue'` lets independent branches finish. */
  readonly onFailure?: FailurePolicy;
  readonly onEvent?: (event: GraphEvent) => MaybePromise<void>;
  readonly timeoutMs?: number;
  readonly signal?: AbortSignal;
}

export interface GraphRunResult<TContext = Record<string, unknown>> {
  readonly graphId: string;
  readonly status: GraphRunStatus;
  /** Map of every completed execution path to its output. */
  readonly outputs: Readonly<Record<string, unknown>>;
  /** Map of top-level node IDs to their outputs. */
  readonly rootOutputs: Readonly<Record<string, unknown>>;
  /** Final status of every execution path in the graph. */
  readonly statuses: Readonly<Record<string, NodeStatus>>;
  readonly context: TContext;
  readonly startedAt: string;
  readonly finishedAt: string;
  readonly error?: GraphError;
}

export class GraphError extends Error {
  readonly graphId: string;
  readonly nodeId: string;
  readonly executionPath: string;
  /** All child failures that caused a composite barrier (`branch`, `expand`, `loop`) to fail. */
  readonly causes: readonly GraphError[];

  constructor(
    message: string,
    graphId: string,
    nodeId: string,
    executionPath: string,
    cause?: unknown,
    causes?: readonly GraphError[],
  ) {
    super(message, cause !== undefined ? { cause } : undefined);
    this.name = 'GraphError';
    this.graphId = graphId;
    this.nodeId = nodeId;
    this.executionPath = executionPath;
    this.causes = causes ? [...causes] : cause instanceof GraphError ? [cause] : [];
  }
}

export class GraphCycleError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'GraphCycleError';
  }
}

export class GraphTimeoutError extends GraphError {
  constructor(
    message: string,
    graphId: string,
    nodeId: string,
    executionPath: string,
    cause?: unknown,
  ) {
    super(message, graphId, nodeId, executionPath, cause);
    this.name = 'GraphTimeoutError';
  }
}

export class GraphLoopExhaustionError extends GraphError {
  readonly result: LoopResult;

  constructor(
    graphId: string,
    nodeId: string,
    executionPath: string,
    result: LoopResult,
    cause?: unknown,
    causes?: readonly GraphError[],
  ) {
    super(
      `Loop '${nodeId}' exhausted after ${result.iterations} iteration(s) without convergence`,
      graphId,
      nodeId,
      executionPath,
      cause,
      causes,
    );
    this.name = 'GraphLoopExhaustionError';
    this.result = result;
  }
}
