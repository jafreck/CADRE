function assertFiniteNonNegative(name, value) {
    if (!Number.isFinite(value) || value < 0) {
        throw new RangeError(`${name} must be a finite non-negative number (received ${value})`);
    }
}
/**
 * Tracks token usage across all issues, agents, and phases.
 */
export class TokenTracker {
    records = [];
    /** Baseline accumulators loaded via loadFromAggregates(). */
    baseline = {
        total: 0,
        cachedInput: 0,
        byPhase: {},
        byAgent: {},
        byWorkItem: {},
        byTask: {},
    };
    /**
     * Record usage for an agent + phase, optionally scoped to a work item and/or task.
     */
    record(workItemId, agent, phase, tokens, input, output, cachedInput, taskId) {
        assertFiniteNonNegative('tokens', tokens);
        if (input !== undefined)
            assertFiniteNonNegative('input', input);
        if (output !== undefined)
            assertFiniteNonNegative('output', output);
        if (cachedInput !== undefined)
            assertFiniteNonNegative('cachedInput', cachedInput);
        this.records.push({
            workItemId,
            agent,
            phase,
            tokens,
            timestamp: new Date().toISOString(),
            input,
            output,
            cachedInput,
            ...(taskId !== undefined ? { taskId } : {}),
        });
    }
    /**
     * Get total usage across all issues.
     */
    getTotal() {
        return this.baseline.total + this.records.reduce((sum, r) => sum + r.tokens, 0);
    }
    /**
     * Get total cached input tokens across all recorded invocations and loaded aggregates.
     */
    getCachedInput() {
        return this.baseline.cachedInput + this.records.reduce((sum, r) => sum + (r.cachedInput ?? 0), 0);
    }
    /**
     * Get usage for a specific work item.
     */
    getWorkItemTotal(workItemId) {
        const baselineTotal = this.baseline.byWorkItem[workItemId] ?? 0;
        return baselineTotal + this.records
            .filter((r) => r.workItemId === workItemId)
            .reduce((sum, r) => sum + r.tokens, 0);
    }
    /**
     * Get usage broken down by agent.
     */
    getByAgent() {
        const byAgent = { ...this.baseline.byAgent };
        for (const r of this.records) {
            byAgent[r.agent] = (byAgent[r.agent] ?? 0) + r.tokens;
        }
        return byAgent;
    }
    /**
     * Get usage broken down by work item.
     */
    getByWorkItem() {
        const byWorkItem = { ...this.baseline.byWorkItem };
        for (const r of this.records) {
            if (r.workItemId != null) {
                byWorkItem[r.workItemId] = (byWorkItem[r.workItemId] ?? 0) + r.tokens;
            }
        }
        return byWorkItem;
    }
    /**
     * Get usage broken down by task ID.
     */
    getByTask() {
        const byTask = { ...this.baseline.byTask };
        for (const r of this.records) {
            if (r.taskId != null) {
                byTask[r.taskId] = (byTask[r.taskId] ?? 0) + r.tokens;
            }
        }
        return byTask;
    }
    /**
     * Get usage broken down by phase.
     */
    getByPhase() {
        const byPhase = { ...this.baseline.byPhase };
        for (const r of this.records) {
            byPhase[r.phase] = (byPhase[r.phase] ?? 0) + r.tokens;
        }
        return byPhase;
    }
    /**
     * Check whether total usage is within a budget threshold (`'ok' | 'warning' | 'exceeded'`).
     */
    checkThreshold(budget) {
        return this.checkFleetBudget(budget);
    }
    /**
     * Check whether total fleet usage is at or below budget (returns true when budget is unset or 0).
     */
    isWithinBudget(budget) {
        return this.checkFleetBudget(budget) !== 'exceeded';
    }
    /**
     * Check fleet-wide budget threshold.
     */
    checkFleetBudget(budget) {
        if (budget === undefined)
            return 'ok';
        assertFiniteNonNegative('budget', budget);
        if (budget === 0)
            return 'ok';
        const total = this.getTotal();
        if (total > budget)
            return 'exceeded';
        if (total >= budget * 0.8)
            return 'warning';
        return 'ok';
    }
    /**
     * Check per-work-item budget threshold.
     */
    checkWorkItemBudget(workItemId, budget) {
        if (budget === undefined)
            return 'ok';
        assertFiniteNonNegative('budget', budget);
        if (budget === 0)
            return 'ok';
        const total = this.getWorkItemTotal(workItemId);
        if (total > budget)
            return 'exceeded';
        if (total >= budget * 0.8)
            return 'warning';
        return 'ok';
    }
    /**
     * Get a summary of token usage.
     */
    getSummary() {
        return {
            total: this.getTotal(),
            cachedInput: this.getCachedInput(),
            byWorkItem: this.getByWorkItem(),
            byTask: this.getByTask(),
            byAgent: this.getByAgent(),
            byPhase: this.getByPhase(),
            recordCount: this.records.length,
        };
    }
    /**
     * Export aggregated counters for compact checkpoint persistence.
     */
    toCheckpointData() {
        const byTask = this.getByTask();
        return {
            total: this.getTotal(),
            cachedInput: this.getCachedInput(),
            byPhase: this.getByPhase(),
            byAgent: this.getByAgent(),
            byWorkItem: this.getByWorkItem(),
            ...(Object.keys(byTask).length > 0 ? { byTask } : {}),
        };
    }
    /**
     * Export all records (for checkpoint persistence).
     */
    exportRecords() {
        return [...this.records];
    }
    /**
     * Import records (for checkpoint resume).
     */
    importRecords(records) {
        this.records = [...records];
    }
    /**
     * Restore state from pre-aggregated totals (e.g. from a checkpoint that
     * only persisted summaries, not individual records).
     *
     * Adds to the internal baseline so that getTotal(), getCachedInput(),
     * getByPhase(), getByAgent(), and getByWorkItem() reflect the provided
     * aggregates. Can be called multiple times; values accumulate.
     */
    loadFromAggregates(data) {
        assertFiniteNonNegative('total', data.total);
        this.baseline.total += data.total;
        if (data.cachedInput !== undefined) {
            assertFiniteNonNegative('cachedInput', data.cachedInput);
            this.baseline.cachedInput += data.cachedInput;
        }
        if (data.byPhase) {
            for (const [phase, tokens] of Object.entries(data.byPhase)) {
                const key = Number(phase);
                this.baseline.byPhase[key] = (this.baseline.byPhase[key] ?? 0) + tokens;
            }
        }
        if (data.byAgent) {
            for (const [agent, tokens] of Object.entries(data.byAgent)) {
                this.baseline.byAgent[agent] = (this.baseline.byAgent[agent] ?? 0) + tokens;
            }
        }
        if (data.byWorkItem) {
            for (const [workItemId, tokens] of Object.entries(data.byWorkItem)) {
                this.baseline.byWorkItem[workItemId] = (this.baseline.byWorkItem[workItemId] ?? 0) + tokens;
            }
        }
        if (data.byTask) {
            for (const [taskId, tokens] of Object.entries(data.byTask)) {
                this.baseline.byTask[taskId] = (this.baseline.byTask[taskId] ?? 0) + tokens;
            }
        }
    }
}
//# sourceMappingURL=token-tracker.js.map