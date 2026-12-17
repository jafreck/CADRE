export interface DagNode {
    readonly id: string;
    readonly dependsOn?: readonly string[];
    /** Work cost, including the node itself; equivalent to weighting each incoming edge. Defaults to 1. Decimal values are compared exactly. */
    readonly weight?: number;
}
export interface DagNodeMetrics {
    readonly weight: number;
    readonly criticalPathTail: number;
    /** Maximum downstream dependency depth in nodes, including this node. */
    readonly remainingSerialSteps: number;
    readonly downstreamIds: readonly string[];
    readonly downstreamCount: number;
}
export interface DagPlanOptions {
    readonly nodes: readonly DagNode[];
    readonly label?: string;
    /** Completed nodes satisfy dependents but are omitted from readyOrder. */
    readonly completed?: ReadonlySet<string>;
}
export interface DagPlan {
    readonly topologicalOrder: readonly string[];
    readonly readyOrder: readonly string[];
    readonly nodes: ReadonlyMap<string, DagNodeMetrics>;
    /** Maximum structural dependency depth in nodes, independent of weights. */
    readonly maxDependencyDepth: number;
    readonly maxConcurrentNodes: number;
    readonly effectiveParallelWidth: number;
    readonly serializationRatio: number;
}
/**
 * Analyze a dependency DAG without executing it. Node weights drive ready
 * priority; structural depth and width are derived from edges.
 */
export declare function planDag(options: DagPlanOptions): DagPlan;
//# sourceMappingURL=weighted-dag.d.ts.map