import type { GraphError } from './errors.js';

export type MaybePromise<T> = T | Promise<T>;

export type RunCondition = 'all-succeeded' | 'any-failed' | 'always';

export type RunWhen<TContext = Record<string, unknown>> =
  | RunCondition
  | ((ctx: TaskContext<TContext>) => MaybePromise<boolean>);

export type FailurePolicy = 'fail-fast' | 'continue';

export type NodeStatus = 'pending' | 'running' | 'completed' | 'failed' | 'skipped';

export type GraphRunStatus = 'completed' | 'failed' | 'running' | 'cancelled' | 'timed-out';

export type NodeKind = 'task' | 'branch' | 'loop' | 'expand';

export interface NodeRef<TOutput = unknown> {
  readonly id: string;
  /** @internal Phantom property carrying the node's output type for typed `ctx.output(ref)` lookups. */
  readonly __outputType?: TOutput;
}

export type NodeDependency = string | NodeRef<any>;

export interface RetryEvent {
  readonly attempt: number;
  readonly infra: boolean;
  readonly delayMs: number;
  readonly error: unknown;
}

export interface RetryPolicy {
  /** Maximum logical attempts (including initial attempt). Must be an integer >= 1 (default `1`). */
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
  /** Injectable sleep for deterministic testing in standalone `executeWithRetry`. */
  readonly sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
}

export interface DagNode {
  readonly id: string;
  readonly dependsOn?: readonly string[];
  /** Finite non-negative scheduling weight (default `1`). */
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
  readonly completed?: ReadonlySet<string> | readonly string[];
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
  /** Lexical scope lookup resolving a typed `NodeRef<TOutput>` or node ID upward through parent scopes. */
  output<TOutput>(ref: NodeRef<TOutput>): TOutput | undefined;
  output<T = unknown>(id: string): T | undefined;
  /** Exact execution-path lookup. */
  outputAt<T = unknown>(executionPath: string): T | undefined;
  /** Lexical scope status lookup. */
  status(target: string | NodeRef<any>): NodeStatus | undefined;
  /** Exact execution-path status lookup. */
  statusAt(executionPath: string): NodeStatus | undefined;
  /** Lexical scope error lookup (useful in `runWhen: 'any-failed' | 'always'` handlers). */
  error(target: string | NodeRef<any>): GraphError | undefined;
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
  /** Finite non-negative scheduling weight (default `1`). Drives exact critical-path priority. */
  readonly weight?: number;
  /** Dependency trigger condition (`'all-succeeded' | 'any-failed' | 'always'`) or custom async predicate. */
  readonly runWhen?: RunWhen<TContext>;
  /** Owner-side scheduled recovery subgraph spliced under `<path>/catch/...` on terminal node failure. */
  readonly catch?: (
    ctx: TaskContext<TContext>,
    error: GraphError,
  ) => MaybePromise<readonly GraphNode<TContext>[]>;
  readonly metadata?: Readonly<Record<string, unknown>>;
}

/** v1.0 leaf task primitive (`slots >= 1`; no `onError`, no `slots: 0` bypass). */
export interface TaskNode<TContext = Record<string, unknown>, TOutput = unknown>
  extends GraphNodeBase<TContext>, NodeRef<TOutput> {
  readonly kind: 'task';
  /** Scheduler concurrency lane (default: `'default'`). */
  readonly lane?: string;
  /** Number of lane slots occupied while executing (integer >= 1; default `1`). */
  readonly slots?: number;
  readonly timeoutMs?: number;
  readonly retry?: RetryPolicy;
  readonly run: (ctx: TaskContext<TContext>) => MaybePromise<TOutput>;
}

export interface BranchResult {
  readonly branch: string | undefined;
  readonly outputs: Readonly<Record<string, unknown>>;
}

export interface BranchNode<TContext = Record<string, unknown>>
  extends GraphNodeBase<TContext>, NodeRef<BranchResult> {
  readonly kind: 'branch';
  readonly onFailure?: FailurePolicy;
  readonly select: (ctx: TaskContext<TContext>) => MaybePromise<string | boolean | undefined>;
  readonly cases: Readonly<Record<string, readonly GraphNode<TContext>[]>>;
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

/** v1.0 bounded loop primitive (`catch` subsumes legacy `LoopNode.recover`). */
export interface LoopNode<TContext = Record<string, unknown>>
  extends GraphNodeBase<TContext>, NodeRef<LoopResult> {
  readonly kind: 'loop';
  readonly maxIterations: number;
  readonly onFailure?: FailurePolicy;
  readonly while?: (ctx: TaskContext<TContext>, iteration: number) => MaybePromise<boolean>;
  readonly until?: (ctx: TaskContext<TContext>, iteration: number) => MaybePromise<boolean>;
  readonly body:
    | readonly GraphNode<TContext>[]
    | ((iteration: number, ctx: TaskContext<TContext>) => MaybePromise<readonly GraphNode<TContext>[]>);
  readonly requireConvergence?: boolean;
}

/** Unified v1.0 `expand` primitive: optional persisted `discover` manifest + `build`. */
export interface ExpandNode<TContext = Record<string, unknown>, TManifest = any>
  extends GraphNodeBase<TContext>, NodeRef<Record<string, unknown>> {
  readonly kind: 'expand';
  readonly onFailure?: FailurePolicy;
  /** Optional manifest discovery step persisted to `checkpoint.manifests` before calling `build`. */
  readonly discover?: (ctx: TaskContext<TContext>) => MaybePromise<TManifest>;
  /** Build expanded child nodes (receives `(manifest, ctx)` when `discover` is provided, or `(ctx)` otherwise). */
  readonly build:
    | ((manifest: TManifest, ctx: TaskContext<TContext>) => MaybePromise<readonly GraphNode<TContext>[]>)
    | ((ctx: TaskContext<TContext>) => MaybePromise<readonly GraphNode<TContext>[]>);
}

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

export interface SchedulerOptions {
  /** Default lane concurrency cap (defaults to `Infinity`). */
  readonly concurrency?: number;
  /** Named concurrency lanes (`>= 1` or `Infinity`). */
  readonly lanes?: Readonly<Record<string, number>>;
}

export interface SlotLease {
  readonly lane: string;
  readonly slots: number;
  release(): void;
}

export interface LaneStats {
  readonly capacity: number;
  readonly activeSlots: number;
  readonly queued: number;
}

export type CheckpointDecision =
  | { readonly kind: 'branch'; readonly case: string | null }
  | {
      readonly kind: 'loop';
      readonly completedIterations: number;
      readonly needsUntilCheck?: boolean;
      readonly iterationOutputs?: readonly unknown[];
    };

/** Versioned v1 checkpoint cleanly separating engine-owned state from opaque user payloads. */
export interface GraphCheckpoint {
  readonly schemaVersion: 1;
  readonly graphId: string;
  readonly status: GraphRunStatus;
  readonly startedAt: string;
  readonly updatedAt: string;
  readonly nodeStates: Readonly<Record<string, NodeStatus>>;
  readonly decisions: Readonly<Record<string, CheckpointDecision>>;
  readonly manifests: Readonly<Record<string, unknown>>;
  readonly outputs: Readonly<Record<string, unknown>>;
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
  readonly nodeKind: NodeKind;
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
  readonly onFailure?: FailurePolicy;
  readonly onEvent?: (event: GraphEvent) => MaybePromise<void>;
  readonly timeoutMs?: number;
  readonly signal?: AbortSignal;
}

export interface GraphRunResult<TContext = Record<string, unknown>> {
  readonly graphId: string;
  readonly status: GraphRunStatus;
  /** Map of every completed execution path to its native JS output. */
  readonly outputs: Readonly<Record<string, unknown>>;
  /** Map of top-level node IDs to their native JS outputs. */
  readonly rootOutputs: Readonly<Record<string, unknown>>;
  /** Final status of every execution path in the graph. */
  readonly statuses: Readonly<Record<string, NodeStatus>>;
  readonly context: TContext;
  readonly startedAt: string;
  readonly finishedAt: string;
  readonly checkpoint: GraphCheckpoint;
  readonly error?: GraphError;
}
