import { type FlowDefinition, type FlowRunResult, type FlowRunnerOptions } from './types.js';
export declare class FlowRunner<TContext = Record<string, unknown>> {
    private readonly defaults;
    constructor(defaults?: FlowRunnerOptions<TContext>);
    run(flow: FlowDefinition<TContext>, context: TContext, options?: FlowRunnerOptions<TContext>): Promise<FlowRunResult<TContext>>;
    private loadCheckpoint;
    private persistCheckpoint;
    private buildExecutionContext;
    private orderReadyNodes;
    private executeNodeList;
    private executeNodeListSequential;
    private executeNodeListConcurrent;
    private executeNodeWithRetry;
    private executeNodeWithTimeout;
    private executeNode;
    private createLinkedController;
    private captureRetryState;
    private restoreRetryState;
    private combineSignals;
    private waitForDelay;
    private emitLifecycle;
    /**
     * Validate that all dependsOn references in a flow point to node IDs
     * that actually exist. Throws FlowCycleError if dangling references found.
     */
    private validateDependsOnRefs;
    private validateNodeIds;
    private wrapError;
}
//# sourceMappingURL=runner.d.ts.map