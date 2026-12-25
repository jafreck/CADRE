import type { PriorityWorkerPool } from './priority-worker-pool.js';

export type MaybePromise<T> = T | Promise<T>;

/** Shared pool view; explicitly select the same key type configured on the runner. */
export type FlowWorkerPool<TPriority = number> = Pick<PriorityWorkerPool<TPriority>, 'acquire' | 'run'> & {
  batchAdmission?(submit: () => void): void;
};

/** Negative means `a` is higher priority; ties retain declaration order. */
export type FlowReadyNodeComparator<TContext = Record<string, unknown>> = (
  a: FlowNode<TContext>,
  b: FlowNode<TContext>,
  context: TContext,
) => number;

export interface FlowExecutionContext<TContext = Record<string, unknown>> {
  readonly flowId: string;
  readonly executionId: string;
  readonly executionPath: readonly string[];
  readonly attempt: number;
  readonly startedAt: string;
  readonly signal: AbortSignal;
  readonly context: TContext;
  readonly outputs: Readonly<Record<string, unknown>>;
  readonly executionOutputs: Readonly<Record<string, unknown>>;
  getStepOutput<T = unknown>(stepId: string): T | undefined;
  getExecutionOutput<T = unknown>(executionId: string): T | undefined;
  getCheckpointMetadata<T = unknown>(key: string): T | undefined;
  setCheckpointMetadata(key: string, value: unknown): void;
  /** Await the checkpoint adapter's save without completing the node; unavailable in catch try scopes. */
  flushCheckpoint(): Promise<void>;
  /** Get the shared pool with its configured key type; unavailable in pool-admitted flows. */
  getWorkerPool<TPriority = number>(): FlowWorkerPool<TPriority> | undefined;
}

export interface FlowNodeBase<TContext = Record<string, unknown>> {
  id: string;
  /** Human-readable label for visualization and logging. */
  name?: string;
  /** Longer description of what this node does. */
  description?: string;
  dependsOn?: string[];
  /** Lower finite numbers run first among ready nodes; omitted priorities retain declaration order. */
  priority?: number;
  checkpoint?: boolean;
  metadata?: Record<string, unknown>;
  /** Per-node timeout in milliseconds. When exceeded, the node is aborted and treated as failed. */
  timeoutMs?: number;
  /** Per-node retry configuration. When set, the node is retried on failure. */
  retry?: {
    /** Maximum number of retry attempts (not counting the initial run). */
    maxAttempts: number;
    /** Backoff strategy between retries. Defaults to 'fixed'. */
    backoff?: 'fixed' | 'linear' | 'exponential';
    /** Base delay in milliseconds between retries. Defaults to 1000. */
    delayMs?: number;
  };
}

export interface FlowStepNode<TContext = Record<string, unknown>, TOutput = unknown>
  extends FlowNodeBase<TContext> {
  kind: 'step';
  run: (ctx: FlowExecutionContext<TContext>) => MaybePromise<TOutput>;
}

export interface FlowGateNode<TContext = Record<string, unknown>> extends FlowNodeBase<TContext> {
  kind: 'gate';
  evaluate: (ctx: FlowExecutionContext<TContext>) => MaybePromise<boolean>;
}

export interface FlowConditionalNode<TContext = Record<string, unknown>> extends FlowNodeBase<TContext> {
  kind: 'conditional';
  when: (ctx: FlowExecutionContext<TContext>) => MaybePromise<boolean>;
  then: FlowNode<TContext>[];
  else?: FlowNode<TContext>[];
}

export interface FlowLoopNode<TContext = Record<string, unknown>> extends FlowNodeBase<TContext> {
  kind: 'loop';
  do: FlowNode<TContext>[];
  maxIterations: number;
  while?: (ctx: FlowExecutionContext<TContext>) => MaybePromise<boolean>;
  until?: (ctx: FlowExecutionContext<TContext>) => MaybePromise<boolean>;
  /** Called when the loop runs 0 iterations (e.g. `while` returns false immediately). */
  onSkip?: (ctx: FlowExecutionContext<TContext>) => MaybePromise<unknown>;
  /** Fail the node when maxIterations is reached before while/until converges. */
  requireConvergence?: boolean;
}

export type FlowLoopTermination = 'while' | 'until' | 'max-iterations' | 'cancelled';

export interface FlowLoopResult {
  iterations: number;
  outputs: unknown[];
  termination: FlowLoopTermination;
  converged: boolean;
  exhausted: boolean;
  skipped?: boolean;
  skipOutput?: unknown;
}

export interface FlowParallelNode<TContext = Record<string, unknown>> extends FlowNodeBase<TContext> {
  kind: 'parallel';
  branches: Record<string, FlowNode<TContext>[]>;
  concurrency?: number;
}

export interface FlowSequenceNode<TContext = Record<string, unknown>> extends FlowNodeBase<TContext> {
  kind: 'sequence';
  nodes: FlowNode<TContext>[];
}

export interface FlowMapNode<TContext = Record<string, unknown>, TItem = unknown, TItemOutput = unknown>
  extends FlowNodeBase<TContext> {
  kind: 'map';
  /** Static array or resolver function that returns the collection to iterate over. */
  items: TItem[] | ((ctx: FlowExecutionContext<TContext>) => MaybePromise<TItem[]>);
  /** Maximum concurrent items. Defaults to unbounded. */
  concurrency?: number;
  /** Execute this step for each item in the collection. */
  do: (ctx: FlowExecutionContext<TContext>, item: TItem, index: number) => MaybePromise<TItemOutput>;
}

export interface FlowFanOutJob<TPayload = unknown> {
  /** Stable, unique path segment within this group. */
  readonly key: string;
  /** JSON data passed to the registered callback. */
  readonly payload: TPayload;
  /** Keys of jobs in this same group. The group itself declares any outer dependencies. */
  readonly dependsOn?: readonly string[];
  /** Lower finite numbers run first, as with ordinary nodes. */
  readonly priority?: number;
}

export interface FlowFanOutNode<TContext = Record<string, unknown>, TPayload = unknown, TOutput = unknown>
  extends FlowNodeBase<TContext> {
  kind: 'fan-out';
  /** Resolve the complete manifest before any child can be admitted. Requires concurrentNodes. */
  expand(ctx: FlowExecutionContext<TContext>): MaybePromise<readonly FlowFanOutJob<TPayload>[]>;
  /** Execute one job. Results are joined in an object keyed by job key. */
  run(ctx: FlowExecutionContext<TContext>, job: FlowFanOutJob<TPayload>): MaybePromise<TOutput>;
  /** There is no whole-group timeout/retry; use the flow signal in callbacks. */
  timeoutMs?: never;
  retry?: never;
}

export interface FlowCatchNode<TContext = Record<string, unknown>> extends FlowNodeBase<TContext> {
  kind: 'catch';
  /** The nodes to execute inside the try block. */
  try: FlowNode<TContext>[];
  /** Called when any node in `try` throws. Return value becomes the catch node's output. */
  catch: (ctx: FlowExecutionContext<TContext>, error: Error) => MaybePromise<unknown>;
  /** Optional nodes to execute after try/catch regardless of outcome. */
  finally?: FlowNode<TContext>[];
}

export interface FlowSubflowNode<TContext = Record<string, unknown>, TChildContext = unknown>
  extends FlowNodeBase<TContext> {
  kind: 'subflow';
  /** The child flow definition, or a thunk that produces one. */
  flow: FlowDefinition<TChildContext> | ((ctx: FlowExecutionContext<TContext>) => MaybePromise<FlowDefinition<TChildContext>>);
  /** Map parent context to the child flow's context. */
  contextMap(ctx: FlowExecutionContext<TContext>): MaybePromise<TChildContext>;
  /** Optional runner options for the child flow. */
  runnerOptions?: FlowRunnerOptions<TChildContext>
    | ((ctx: FlowExecutionContext<TContext>) => MaybePromise<FlowRunnerOptions<TChildContext>>);
}

/**
 * Existential subflow node member allowing child flows with arbitrary invariant
 * context types (`FlowDefinition<ChildCtx>`) to be placed in a parent `FlowNode<TContext>[]`.
 */
export interface FlowSubflowNodeBase<TContext = Record<string, unknown>> extends FlowNodeBase<TContext> {
  kind: 'subflow';
  // Child context type is erased at the parent node-list boundary; individual
  // `subflow<TParent, TChild>()` calls remain strictly typed via `FlowSubflowNode`.
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  flow: FlowDefinition<any> | ((ctx: FlowExecutionContext<TContext>) => MaybePromise<FlowDefinition<any>>);
  contextMap(ctx: FlowExecutionContext<TContext>): MaybePromise<unknown>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  runnerOptions?: FlowRunnerOptions<any>
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    | ((ctx: FlowExecutionContext<TContext>) => MaybePromise<FlowRunnerOptions<any>>);
}

export type FlowNode<TContext = Record<string, unknown>, TChildContext = unknown> =
  | FlowStepNode<TContext>
  | FlowGateNode<TContext>
  | FlowConditionalNode<TContext>
  | FlowLoopNode<TContext>
  | FlowParallelNode<TContext>
  | FlowSequenceNode<TContext>
  | FlowMapNode<TContext>
  | FlowFanOutNode<TContext, unknown>
  | FlowCatchNode<TContext>
  | FlowSubflowNode<TContext, TChildContext>
  | FlowSubflowNodeBase<TContext>;

export interface FlowDefinition<TContext = Record<string, unknown>> {
  id: string;
  description?: string;
  nodes: FlowNode<TContext>[];
}

export type FlowRunStatus = 'completed' | 'failed' | 'running' | 'cancelled' | 'timed-out';

export interface FlowCheckpointSnapshot<TContext = Record<string, unknown>> {
  flowId: string;
  status: FlowRunStatus;
  startedAt: string;
  updatedAt: string;
  completedExecutionIds: string[];
  outputs: Record<string, unknown>;
  executionOutputs: Record<string, unknown>;
  /** Runner-owned committed child manifests keyed by fan-out execution ID. */
  fanOuts?: Readonly<Record<string, readonly FlowFanOutJob[]>>;
  /** Optional consumer-owned metadata preserved across FlowRunner load/save cycles. */
  metadata?: Record<string, unknown>;
  context?: TContext;
  error?: string;
}

export interface FlowCheckpointAdapter<TContext = Record<string, unknown>> {
  load(flowId: string): MaybePromise<FlowCheckpointSnapshot<TContext> | null>;
  save(snapshot: FlowCheckpointSnapshot<TContext>): MaybePromise<void>;
}

/** Lifecycle hooks called by FlowRunner during execution. */
export type FlowLifecycleEventType =
  | 'node-start'
  | 'node-complete'
  | 'node-failed'
  | 'node-skipped'
  | 'node-cancelled'
  | 'node-upstream-failed';

export interface FlowLifecycleEvent<TContext = Record<string, unknown>> {
  type: FlowLifecycleEventType;
  flowId: string;
  nodeId: string;
  node: FlowNode<TContext>;
  executionId: string;
  executionPath: readonly string[];
  attempt: number;
  startedAt: string;
  finishedAt?: string;
  durationMs?: number;
  output?: unknown;
  error?: FlowExecutionError;
  reason?: 'checkpoint' | 'upstream-failure' | 'cancelled' | 'timed-out';
  failedDependencies?: string[];
  willRetry?: boolean;
}

export interface FlowLifecycleHooks<TContext = Record<string, unknown>> {
  /** Rich event stream containing stable execution identity, node metadata, output, and timing. */
  onEvent?: (event: FlowLifecycleEvent<TContext>) => MaybePromise<void>;
  /**
   * Called when a node is skipped because one or more of its `dependsOn`
   * targets failed (or were themselves upstream-failed).  Requires
   * `continueOnError: true`.  The return value, if any, is stored as the
   * node's output.  The node is then marked as failed so that its own
   * dependents also receive this callback.
   */
  onUpstreamFailure?: (nodeId: string, node: FlowNode<TContext>, failedDeps: string[]) => MaybePromise<unknown>;
}

export interface FlowRunnerOptions<TContext = Record<string, unknown>> {
  concurrency?: number;
  continueOnError?: boolean;
  /**
   * When `true`, nodes whose `dependsOn` constraints are satisfied are
   * executed concurrently (up to `concurrency`).  When `false` (default),
   * nodes execute sequentially in declaration order — which is required
   * when data routing relies on implicit ordering rather than explicit
   * `dependsOn` edges.
   */
  concurrentNodes?: boolean;
  /** Order ready siblings in a flow without pool admission; ties preserve declaration order. */
  readyNodeComparator?: FlowReadyNodeComparator<TContext>;
  /** Optional shared pool available to node work and inherited by nested flows. */
  workerPool?: FlowWorkerPool<unknown>;
  /**
   * Opt into admission by the supplied PriorityWorkerPool instead of a separate flow limit.
   * Requires concurrentNodes and a flow of steps, gates and/or fan-outs. Return the pool's
   * configured priority key. Admitted callbacks must not acquire another slot from that pool.
   */
  admissionPriority?: (node: FlowNode<TContext>, context: TContext, executionId: string) => unknown;
  checkpoint?: FlowCheckpointAdapter<TContext>;
  /**
   * Whether to persist `context` into checkpoint snapshots and restore it on resume.
   * Defaults to `false` so non-serializable context objects (loggers, services, clients)
   * are not serialized unless explicitly opted in.
   */
  serializeContext?: boolean;
  hooks?: FlowLifecycleHooks<TContext>;
  /** Flow-level timeout in milliseconds. When exceeded the run is aborted with status 'timed-out'. */
  timeoutMs?: number;
  /** AbortSignal for external cancellation. When aborted, the run completes with status 'cancelled'. */
  signal?: AbortSignal;
  /** Prefix nested execution IDs and checkpoint identity. Primarily used by subflows. */
  executionPathPrefix?: readonly string[];
}

export interface FlowRunResult<TContext = Record<string, unknown>> {
  flowId: string;
  status: FlowRunStatus;
  outputs: Record<string, unknown>;
  executionOutputs: Record<string, unknown>;
  context: TContext;
  startedAt: string;
  finishedAt: string;
  completedExecutionIds: string[];
  error?: FlowExecutionError;
}

export class FlowExecutionError extends Error {
  readonly flowId: string;
  readonly nodeId: string;
  readonly executionId: string;

  constructor(message: string, flowId: string, nodeId: string, executionId: string, cause?: unknown) {
    super(message);
    this.name = 'FlowExecutionError';
    this.flowId = flowId;
    this.nodeId = nodeId;
    this.executionId = executionId;
    if (cause !== undefined) {
      (this as Error & { cause?: unknown }).cause = cause;
    }
  }
}

export class FlowCycleError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'FlowCycleError';
  }
}

export class FlowTimeoutError extends FlowExecutionError {
  constructor(message: string, flowId: string, nodeId: string, executionId: string, cause?: unknown) {
    super(message, flowId, nodeId, executionId, cause);
    this.name = 'FlowTimeoutError';
  }
}

export class FlowLoopExhaustionError extends FlowExecutionError {
  readonly result: FlowLoopResult;

  constructor(flowId: string, nodeId: string, executionId: string, result: FlowLoopResult) {
    super(
      `Loop '${nodeId}' exhausted after ${result.iterations} iteration(s) without convergence`,
      flowId,
      nodeId,
      executionId,
    );
    this.name = 'FlowLoopExhaustionError';
    this.result = result;
  }
}
