export function defineFlow(id, nodes, description) {
    return { id, nodes, description };
}
export function step(config) {
    return { kind: 'step', ...config };
}
export function gate(config) {
    return { kind: 'gate', ...config };
}
export function conditional(config) {
    return { kind: 'conditional', ...config };
}
export function loop(config) {
    return { kind: 'loop', ...config };
}
export function parallel(config) {
    return { kind: 'parallel', ...config };
}
/**
 * Create a sequence of nodes that auto-wire `dependsOn` to the previous sibling.
 *
 * The first node in the sequence inherits `dependsOn` from the sequence config.
 * Subsequent nodes automatically depend on the previous sibling's id.
 * The outer sequence node itself is transparent to FlowRunner — it expands
 * into the inner nodes with correct wiring.
 */
export function sequence(config, nodes) {
    return { kind: 'sequence', ...config, nodes };
}
/**
 * Create a map node that runs a function over each item in a collection.
 *
 * The input must resolve to an array. The `do` function is invoked for each
 * item (up to `concurrency` in parallel). The node output is the collected
 * array of results.
 */
export function map(config) {
    return { kind: 'map', ...config };
}
/**
 * Create a catch node for error handling.
 *
 * Wraps a list of nodes in a try/catch/finally construct. If any node in `try`
 * throws, the `catch` handler is called with the error. Optional `finally`
 * nodes execute regardless of outcome.
 */
export function catchError(config) {
    return { kind: 'catch', ...config };
}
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
export function subflow(config) {
    return { kind: 'subflow', ...config };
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
export function gatedStep(config) {
    const loopId = `${config.id}-execute-with-gate`;
    const runId = `${config.id}-run`;
    const gateId = `${config.id}-gate`;
    return sequence({ id: config.id, name: config.name, description: config.description, dependsOn: config.dependsOn, priority: config.priority }, [
        {
            kind: 'loop',
            id: loopId,
            name: config.name ? `Execute ${config.name} with gate retries` : 'Execute with gate retries',
            maxIterations: config.maxRetries + 1,
            while: config.shouldExecute,
            onSkip: config.onSkip,
            do: [
                { kind: 'step', id: runId, name: config.name ? `Run ${config.name}` : 'Run', run: config.run },
                { kind: 'gate', id: gateId, name: config.name ? `Validate ${config.name} gate` : 'Validate gate', evaluate: config.evaluate },
            ],
        },
    ]);
}
//# sourceMappingURL=dsl.js.map