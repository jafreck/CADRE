import type { FlowCatchNode, FlowConditionalNode, FlowDefinition, FlowExecutionContext, FlowGateNode, FlowLoopNode, FlowMapNode, FlowNode, FlowParallelNode, FlowSequenceNode, FlowStepNode, FlowSubflowNode, MaybePromise } from './types.js';
export declare function defineFlow<TContext = Record<string, unknown>>(id: string, nodes: FlowNode<TContext>[], description?: string): FlowDefinition<TContext>;
export declare function step<TContext = Record<string, unknown>, TOutput = unknown>(config: Omit<FlowStepNode<TContext, TOutput>, 'kind'>): FlowStepNode<TContext, TOutput>;
export declare function gate<TContext = Record<string, unknown>>(config: Omit<FlowGateNode<TContext>, 'kind'>): FlowGateNode<TContext>;
export declare function conditional<TContext = Record<string, unknown>>(config: Omit<FlowConditionalNode<TContext>, 'kind'>): FlowConditionalNode<TContext>;
export declare function loop<TContext = Record<string, unknown>>(config: Omit<FlowLoopNode<TContext>, 'kind'>): FlowLoopNode<TContext>;
export declare function parallel<TContext = Record<string, unknown>>(config: Omit<FlowParallelNode<TContext>, 'kind'>): FlowParallelNode<TContext>;
/**
 * Create a sequence of nodes that auto-wire `dependsOn` to the previous sibling.
 *
 * The first node in the sequence inherits `dependsOn` from the sequence config.
 * Subsequent nodes automatically depend on the previous sibling's id.
 * The outer sequence node itself is transparent to FlowRunner — it expands
 * into the inner nodes with correct wiring.
 */
export declare function sequence<TContext = Record<string, unknown>>(config: {
    id: string;
    name?: string;
    description?: string;
    dependsOn?: string[];
    priority?: number;
}, nodes: FlowNode<TContext>[]): FlowSequenceNode<TContext>;
/**
 * Create a map node that runs a function over each item in a collection.
 *
 * The input must resolve to an array. The `do` function is invoked for each
 * item (up to `concurrency` in parallel). The node output is the collected
 * array of results.
 */
export declare function map<TContext = Record<string, unknown>, TItem = unknown, TItemOutput = unknown>(config: Omit<FlowMapNode<TContext, TItem, TItemOutput>, 'kind'>): FlowMapNode<TContext, TItem, TItemOutput>;
/**
 * Create a catch node for error handling.
 *
 * Wraps a list of nodes in a try/catch/finally construct. If any node in `try`
 * throws, the `catch` handler is called with the error. Optional `finally`
 * nodes execute regardless of outcome.
 */
export declare function catchError<TContext = Record<string, unknown>>(config: Omit<FlowCatchNode<TContext>, 'kind'>): FlowCatchNode<TContext>;
/**
 * Create a subflow node that delegates to a child FlowDefinition.
 *
 * The child flow runs as a nested execution under the parent. Outputs from
 * the child flow are returned as the node's output. The `contextMap` function
 * bridges the parent context to the child context.
 *
 * @example
 * ```ts
 * subflow({
 *   id: 'nested-analysis',
 *   flow: analysisFlow,
 *   contextMap: (ctx) => ({ payload: ctx.context.payload }),
 *   dependsOn: ['previous-step'],
 * })
 * ```
 */
export declare function subflow<TContext = Record<string, unknown>, TChildContext = Record<string, unknown>>(config: Omit<FlowSubflowNode<TContext, TChildContext>, 'kind'>): FlowSubflowNode<TContext, TChildContext>;
/**
 * Configuration for a gated step — execute with gate validation and retry.
 */
export interface GatedStepConfig<TContext = Record<string, unknown>> {
    id: string;
    name?: string;
    description?: string;
    dependsOn?: string[];
    priority?: number;
    /** Maximum number of gate-retry attempts (not counting the initial run). */
    maxRetries: number;
    /** Called before each iteration; return false to skip (e.g. checkpoint resume). */
    shouldExecute: (ctx: FlowExecutionContext<TContext>) => MaybePromise<boolean>;
    /** Called when the loop runs 0 iterations (shouldExecute returned false). */
    onSkip?: (ctx: FlowExecutionContext<TContext>) => MaybePromise<unknown>;
    /** The work to execute.  Called each attempt (initial + retries). */
    run: (ctx: FlowExecutionContext<TContext>) => MaybePromise<unknown>;
    /** Gate validation.  Return true to pass, false to retry or abort. */
    evaluate: (ctx: FlowExecutionContext<TContext>) => MaybePromise<boolean>;
}
/**
 * Convenience combinator: execute a step with gate validation and retry.
 *
 * Expands to `sequence([ loop(step + gate) ])`.  The loop's `while` guard
 * is `shouldExecute`; inner nodes are `run` (step) and `evaluate` (gate).
 * No new node kind is introduced — this is syntactic sugar over existing
 * primitives.
 *
 * @example
 * ```ts
 * gatedStep({
 *   id: 'analysis',
 *   name: 'Analysis & Scouting',
 *   maxRetries: 2,
 *   shouldExecute: (ctx) => !ctx.context.completed['analysis'],
 *   run: (ctx) => runAnalysis(ctx),
 *   evaluate: (ctx) => validateAnalysisGate(ctx),
 * })
 * ```
 */
export declare function gatedStep<TContext = Record<string, unknown>>(config: GatedStepConfig<TContext>): FlowSequenceNode<TContext>;
//# sourceMappingURL=dsl.d.ts.map