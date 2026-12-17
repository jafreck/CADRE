/**
 * Tracks token usage across all issues, agents, and phases.
 */
export declare class TokenTracker {
    private records;
    /** Baseline accumulators loaded via loadFromAggregates(). */
    private baseline;
    /**
     * Record usage for an agent + phase, optionally scoped to a work item and/or task.
     */
    record(workItemId: string | undefined, agent: string, phase: number, tokens: number, input?: number, output?: number, cachedInput?: number, taskId?: string): void;
    /**
     * Get total usage across all issues.
     */
    getTotal(): number;
    /**
     * Get total cached input tokens across all recorded invocations and loaded aggregates.
     */
    getCachedInput(): number;
    /**
     * Get usage for a specific work item.
     */
    getWorkItemTotal(workItemId: string): number;
    /**
     * Get usage broken down by agent.
     */
    getByAgent(): Record<string, number>;
    /**
     * Get usage broken down by work item.
     */
    getByWorkItem(): Record<string, number>;
    /**
     * Get usage broken down by task ID.
     */
    getByTask(): Record<string, number>;
    /**
     * Get usage broken down by phase.
     */
    getByPhase(): Record<number, number>;
    /**
     * Check whether total usage is within a budget threshold (`'ok' | 'warning' | 'exceeded'`).
     */
    checkThreshold(budget?: number): 'ok' | 'warning' | 'exceeded';
    /**
     * Check whether total fleet usage is at or below budget (returns true when budget is unset or 0).
     */
    isWithinBudget(budget?: number): boolean;
    /**
     * Check fleet-wide budget threshold.
     */
    checkFleetBudget(budget?: number): 'ok' | 'warning' | 'exceeded';
    /**
     * Check per-work-item budget threshold.
     */
    checkWorkItemBudget(workItemId: string, budget?: number): 'ok' | 'warning' | 'exceeded';
    /**
     * Get a summary of token usage.
     */
    getSummary(): TokenSummary;
    /**
     * Export aggregated counters for compact checkpoint persistence.
     */
    toCheckpointData(): TokenAggregateData;
    /**
     * Export all records (for checkpoint persistence).
     */
    exportRecords(): TokenRecord[];
    /**
     * Import records (for checkpoint resume).
     */
    importRecords(records: TokenRecord[]): void;
    /**
     * Restore state from pre-aggregated totals (e.g. from a checkpoint that
     * only persisted summaries, not individual records).
     *
     * Adds to the internal baseline so that getTotal(), getCachedInput(),
     * getByPhase(), getByAgent(), and getByWorkItem() reflect the provided
     * aggregates. Can be called multiple times; values accumulate.
     */
    loadFromAggregates(data: TokenAggregateData): void;
}
export interface TokenAggregateData {
    total: number;
    cachedInput?: number;
    byPhase?: Record<number, number>;
    byAgent?: Record<string, number>;
    byWorkItem?: Record<string, number>;
    byTask?: Record<string, number>;
}
export interface TokenRecord {
    workItemId?: string;
    taskId?: string;
    agent: string;
    phase: number;
    tokens: number;
    timestamp: string;
    input?: number;
    output?: number;
    cachedInput?: number;
}
export interface TokenSummary {
    total: number;
    cachedInput?: number;
    byWorkItem: Record<string, number>;
    byTask?: Record<string, number>;
    byAgent: Record<string, number>;
    byPhase: Record<number, number>;
    recordCount: number;
}
//# sourceMappingURL=token-tracker.d.ts.map