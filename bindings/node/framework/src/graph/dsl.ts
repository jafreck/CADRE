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
