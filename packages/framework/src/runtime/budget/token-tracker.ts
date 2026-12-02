function assertFiniteNonNegative(name: string, value: number): void {
  if (!Number.isFinite(value) || value < 0) {
    throw new RangeError(`${name} must be a finite non-negative number (received ${value})`);
  }
}

/**
 * Tracks token usage across all issues, agents, and phases.
 */
export class TokenTracker {
  private records: TokenRecord[] = [];

  /** Baseline accumulators loaded via loadFromAggregates(). */
  private baseline = {
    total: 0,
    cachedInput: 0,
    byPhase: {} as Record<number, number>,
    byAgent: {} as Record<string, number>,
    byWorkItem: {} as Record<string, number>,
    byTask: {} as Record<string, number>,
  };

  /**
   * Record usage for an agent + phase, optionally scoped to a work item and/or task.
   */
  record(
    workItemId: string | undefined,
    agent: string,
    phase: number,
    tokens: number,
    input?: number,
    output?: number,
    cachedInput?: number,
    taskId?: string,
  ): void {
    assertFiniteNonNegative('tokens', tokens);
    if (input !== undefined) assertFiniteNonNegative('input', input);
    if (output !== undefined) assertFiniteNonNegative('output', output);
    if (cachedInput !== undefined) assertFiniteNonNegative('cachedInput', cachedInput);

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
  getTotal(): number {
    return this.baseline.total + this.records.reduce((sum, r) => sum + r.tokens, 0);
  }

  /**
   * Get total cached input tokens across all recorded invocations and loaded aggregates.
   */
  getCachedInput(): number {
    return this.baseline.cachedInput + this.records.reduce((sum, r) => sum + (r.cachedInput ?? 0), 0);
  }

  /**
   * Get usage for a specific work item.
   */
  getWorkItemTotal(workItemId: string): number {
    const baselineTotal = this.baseline.byWorkItem[workItemId] ?? 0;
    return baselineTotal + this.records
      .filter((r) => r.workItemId === workItemId)
      .reduce((sum, r) => sum + r.tokens, 0);
  }

  /**
   * Get usage broken down by agent.
   */
  getByAgent(): Record<string, number> {
    const byAgent: Record<string, number> = { ...this.baseline.byAgent };
    for (const r of this.records) {
      byAgent[r.agent] = (byAgent[r.agent] ?? 0) + r.tokens;
    }
    return byAgent;
  }

  /**
   * Get usage broken down by work item.
   */
  getByWorkItem(): Record<string, number> {
    const byWorkItem: Record<string, number> = { ...this.baseline.byWorkItem };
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
  getByTask(): Record<string, number> {
    const byTask: Record<string, number> = { ...this.baseline.byTask };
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
  getByPhase(): Record<number, number> {
    const byPhase: Record<number, number> = { ...this.baseline.byPhase };
    for (const r of this.records) {
      byPhase[r.phase] = (byPhase[r.phase] ?? 0) + r.tokens;
    }
    return byPhase;
  }

  /**
   * Check whether total usage is within a budget threshold (`'ok' | 'warning' | 'exceeded'`).
   */
  checkThreshold(budget?: number): 'ok' | 'warning' | 'exceeded' {
    return this.checkFleetBudget(budget);
  }

  /**
   * Check whether total fleet usage is strictly within budget (returns true when budget is unset or 0).
   */
  isWithinBudget(budget?: number): boolean {
    if (budget === undefined) return true;
    assertFiniteNonNegative('budget', budget);
    if (budget === 0) return true;
    return this.getTotal() <= budget;
  }

  /**
   * Check fleet-wide budget threshold.
   */
  checkFleetBudget(budget?: number): 'ok' | 'warning' | 'exceeded' {
    if (budget === undefined) return 'ok';
    assertFiniteNonNegative('budget', budget);
    if (budget === 0) return 'ok';
    const total = this.getTotal();
    if (total >= budget) return 'exceeded';
    if (total >= budget * 0.8) return 'warning';
    return 'ok';
  }

  /**
   * Check per-work-item budget threshold.
   */
  checkWorkItemBudget(workItemId: string, budget?: number): 'ok' | 'warning' | 'exceeded' {
    if (budget === undefined) return 'ok';
    assertFiniteNonNegative('budget', budget);
    if (budget === 0) return 'ok';
    const total = this.getWorkItemTotal(workItemId);
    if (total >= budget) return 'exceeded';
    if (total >= budget * 0.8) return 'warning';
    return 'ok';
  }

  /**
   * Get a summary of token usage.
   */
  getSummary(): TokenSummary {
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
  toCheckpointData(): TokenAggregateData {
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
  exportRecords(): TokenRecord[] {
    return [...this.records];
  }

  /**
   * Import records (for checkpoint resume).
   */
  importRecords(records: TokenRecord[]): void {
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
  loadFromAggregates(data: TokenAggregateData): void {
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
