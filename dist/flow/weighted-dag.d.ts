export interface DagNode {
    readonly id: string;
    readonly dependsOn?: readonly string[];
    /** Work cost, including the node itself; equivalent to weighting each incoming edge. Defaults to 1. Decimal values are compared exactly. */
    readonly weight?: number;
}
export interface DagNodeMetrics {
    readonly id: string;
    readonly weight: number;
    readonly level: number;
    readonly criticalPathTail: number;
    /** Maximum downstream dependency depth in nodes, including this node. */
    readonly remainingSerialSteps: number;
    readonly downstreamIds: readonly string[];
    readonly downstreamCount: number;
    readonly onAllCriticalPaths: boolean;
}
export interface DagPlanOptions {
    readonly nodes: readonly DagNode[];
    readonly label?: string;
    /** Completed nodes satisfy dependents but are omitted from readyOrder. */
    readonly completed?: ReadonlySet<string>;
    /** Optional override for ready ordering; ties retain lexical ID order. */
    readonly compare?: (a: DagNodeMetrics, b: DagNodeMetrics) => number;
}
export interface DagPlan {
    readonly topologicalOrder: readonly string[];
    readonly readyOrder: readonly string[];
    readonly nodes: ReadonlyMap<string, DagNodeMetrics>;
    readonly totalWeight: number;
    readonly criticalPathWeight: number;
    /** Maximum node count among paths tied for criticalPathWeight (including endpoints). */
    readonly criticalPathLength: number;
    /** Maximum structural dependency depth in nodes, independent of weights. */
    readonly maxDependencyDepth: number;
    readonly maxConcurrentNodes: number;
    readonly effectiveParallelWidth: number;
    readonly serializationRatio: number;
    readonly nodesOnAllCriticalPaths: readonly string[];
    /** Opt-in diagnostic sampling; defaults to 16 paths, with lexical ordering. */
    getCriticalPaths(limit?: number): readonly (readonly string[])[];
}
/** Default ready priority: weighted critical tail, structural depth, reach, own weight, then ID. */
export declare function compareDagPriority(a: DagNodeMetrics, b: DagNodeMetrics): number;
/**
 * Analyze a dependency DAG without executing it. Node weights drive critical
 * paths; structural depth is derived from edges. Exact intersection is
 * available without enumerating paths; diagnostics are opt-in.
 */
export declare function planDag(options: DagPlanOptions): DagPlan;
//# sourceMappingURL=weighted-dag.d.ts.map