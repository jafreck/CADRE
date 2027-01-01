import type { AgentRunner } from '../agent/runner.js';
import { isTransientErrorKind, type AgentRequest, type AgentResponse } from '../agent/types.js';
import type {
  BranchNode,
  ExpandNode,
  FailurePolicy,
  GraphDefinition,
  GraphNode,
  GraphNodeBase,
  LoopNode,
  MaybePromise,
  NodeDependency,
  RetryPolicy,
  RunWhen,
  TaskContext,
  TaskNode,
} from './types.js';

export function defineGraph<TContext = Record<string, unknown>>(
  id: string,
  nodes: readonly GraphNode<TContext>[],
  description?: string,
): GraphDefinition<TContext> {
  return { id, nodes, ...(description !== undefined ? { description } : {}) };
}

export function task<TContext = Record<string, unknown>, TOutput = unknown>(
  config: Omit<TaskNode<TContext, TOutput>, 'kind' | '__outputType'>,
): TaskNode<TContext, TOutput> {
  return { kind: 'task', ...config };
}

export function branch<TContext = Record<string, unknown>>(
  config: Omit<BranchNode<TContext>, 'kind' | '__outputType'>,
): BranchNode<TContext> {
  return { kind: 'branch', ...config };
}

export function loop<TContext = Record<string, unknown>>(
  config: Omit<LoopNode<TContext>, 'kind' | '__outputType'>,
): LoopNode<TContext> {
  return { kind: 'loop', ...config };
}

/** Unified `expand` builder with persisted `discover` manifest + `build(manifest, ctx)`. */
export function expand<TContext = Record<string, unknown>, TManifest = unknown>(
  config: GraphNodeBase<TContext> & {
    readonly onFailure?: FailurePolicy;
    readonly discover: (ctx: TaskContext<TContext>) => MaybePromise<TManifest>;
    readonly build: (
      manifest: TManifest,
      ctx: TaskContext<TContext>,
    ) => MaybePromise<readonly GraphNode<TContext>[]>;
  },
): ExpandNode<TContext, TManifest>;
/** Unified `expand` builder without `discover`: `build(ctx)`. */
export function expand<TContext = Record<string, unknown>>(
  config: GraphNodeBase<TContext> & {
    readonly onFailure?: FailurePolicy;
    readonly discover?: undefined;
    readonly build: (
      ctx: TaskContext<TContext>,
    ) => MaybePromise<readonly GraphNode<TContext>[]>;
  },
): ExpandNode<TContext, undefined>;
export function expand<TContext = Record<string, unknown>, TManifest = unknown>(
  config: Omit<ExpandNode<TContext, TManifest>, 'kind' | '__outputType'>,
): ExpandNode<TContext, TManifest> {
  return { kind: 'expand', ...config };
}

/** Pure combinator: wire sequential `dependsOn` edges across an array of nodes. */
export function chain<TContext = Record<string, unknown>>(
  nodes: readonly GraphNode<TContext>[],
): GraphNode<TContext>[] {
  return nodes.map((node, index) => {
    if (index === 0) return node;
    const prevId = nodes[index - 1]!.id;
    const existing = node.dependsOn ?? [];
    const hasPrev = existing.some((dep) => (typeof dep === 'string' ? dep : dep.id) === prevId);
    return {
      ...node,
      dependsOn: hasPrev ? existing : [...existing, prevId],
    };
  });
}

/** Pure combinator: build a unified `expand` node mapping items into child nodes. */
export function forEach<TContext = Record<string, unknown>, TItem = unknown>(config: {
  readonly id: string;
  readonly dependsOn?: readonly NodeDependency[];
  readonly weight?: number;
  readonly runWhen?: RunWhen<TContext>;
  readonly onFailure?: FailurePolicy;
  readonly catch?: GraphNodeBase<TContext>['catch'];
  readonly items:
    | readonly TItem[]
    | ((ctx: TaskContext<TContext>) => MaybePromise<readonly TItem[]>);
  readonly build: (item: TItem, index: number, ctx: TaskContext<TContext>) => GraphNode<TContext>;
}): ExpandNode<TContext, undefined> {
  return expand<TContext>({
    id: config.id,
    dependsOn: config.dependsOn,
    weight: config.weight,
    runWhen: config.runWhen,
    onFailure: config.onFailure,
    catch: config.catch,
    build: async (ctx) => {
      const items = typeof config.items === 'function' ? await config.items(ctx) : config.items;
      return items.map((item, idx) => config.build(item, idx, ctx));
    },
  });
}

/**
 * Error thrown by [`agentTask`] when an agent invocation fails (`!response.ok`)
 * and `throwOnFailure` is enabled (default).
 */
export class AgentTaskError extends Error {
  readonly response: AgentResponse;
  readonly code?: string;

  constructor(response: AgentResponse) {
    super(response.error?.message ?? `Agent '${response.adapter}' failed (${response.status})`);
    this.name = 'AgentTaskError';
    this.response = response;
    if (response.error?.code) {
      this.code = response.error.code;
    }
  }
}

export interface AgentTaskConfig<TContext = Record<string, unknown>, TOutput = AgentResponse> {
  readonly id: string;
  readonly name?: string;
  readonly description?: string;
  readonly dependsOn?: readonly NodeDependency[];
  readonly weight?: number;
  readonly runWhen?: RunWhen<TContext>;
  readonly catch?: GraphNodeBase<TContext>['catch'];
  readonly lane?: string;
  readonly slots?: number;
  readonly timeoutMs?: number;
  readonly retry?: RetryPolicy;
  readonly metadata?: Readonly<Record<string, unknown>>;
  readonly runner: AgentRunner;
  readonly request: AgentRequest | ((ctx: TaskContext<TContext>) => MaybePromise<AgentRequest>);
  /** Transform the `AgentResponse` into a domain output (defaults to returning the `AgentResponse`). */
  readonly mapResult?: (response: AgentResponse, ctx: TaskContext<TContext>) => MaybePromise<TOutput>;
  /** When `true` (default), throws `AgentTaskError` if `!response.ok` so retries & failure propagation work automatically. */
  readonly throwOnFailure?: boolean;
}

/**
 * Pure combinator returning a standard `TaskNode` backed by `AgentRunner.run()`.
 * Automatically forwards `ctx.signal` and wires transient agent error
 * classification (`rate-limit` / `transport` + `retryAfterMs`) into `retry`.
 */
export function agentTask<TContext = Record<string, unknown>, TOutput = AgentResponse>(
  config: AgentTaskConfig<TContext, TOutput>,
): TaskNode<TContext, TOutput> {
  const throwOnFailure = config.throwOnFailure ?? true;
  const retry: RetryPolicy | undefined = config.retry
    ? {
        ...config.retry,
        isTransient:
          config.retry.isTransient
          ?? ((err) =>
            err instanceof AgentTaskError && isTransientErrorKind(err.response.error?.kind)),
        retryAfterMs:
          config.retry.retryAfterMs
          ?? ((err) => (err instanceof AgentTaskError ? err.response.error?.retryAfterMs : undefined)),
      }
    : undefined;

  return task<TContext, TOutput>({
    id: config.id,
    name: config.name,
    description: config.description,
    dependsOn: config.dependsOn,
    weight: config.weight,
    runWhen: config.runWhen,
    catch: config.catch,
    lane: config.lane,
    slots: config.slots,
    timeoutMs: config.timeoutMs,
    retry,
    metadata: config.metadata,
    run: async (ctx) => {
      const req = typeof config.request === 'function' ? await config.request(ctx) : config.request;
      const mergedSignal = req.signal ? AbortSignal.any([ctx.signal, req.signal]) : ctx.signal;
      const response = await config.runner.run({ ...req, signal: mergedSignal });
      if (throwOnFailure && !response.ok) {
        throw new AgentTaskError(response);
      }
      return (config.mapResult ? await config.mapResult(response, ctx) : response) as TOutput;
    },
  });
}
