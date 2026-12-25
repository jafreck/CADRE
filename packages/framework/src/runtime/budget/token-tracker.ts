function assertFiniteNonNegative(name: string, value: number): void {
  if (!Number.isFinite(value) || value < 0) {
    throw new RangeError(`${name} must be a finite non-negative number (received ${value})`);
  }
}

export type BudgetStatus = 'ok' | 'warning' | 'exceeded';

export interface TokenUsageEntry {
  readonly workItemId?: string;
  readonly taskId?: string;
  readonly agent: string;
  readonly phase: number;
  readonly tokens: number;
  readonly input?: number;
  readonly output?: number;
  readonly cachedInput?: number;
}

export interface CheckBudgetOptions {
  /** Scope check to a specific work item instead of the overall total. */
  readonly workItemId?: string;
  /** Fraction of `limit` at which `'warning'` is returned (0-1). Defaults to `0.8`. */
  readonly warnRatio?: number;
}

export interface TokenTrackerOptions {
  /**
   * Whether to retain individual {@link TokenRecord} entries in memory for `exportRecords()`.
   * Set to `false` in long-running fleets to bound memory to O(unique keys) while keeping
   * all aggregate counters and `recordCount` accurate. Defaults to `true`.
   */
  readonly retainRecords?: boolean;
}

/**
 * Tracks token usage across work items, tasks, agents, and phases with O(1)
 * incremental aggregate queries and unified budget threshold checks.
 */
export class TokenTracker {
  private readonly retainRecords: boolean;
  private records: TokenRecord[] = [];
  private recordCount = 0;
  private total = 0;
  private cachedInputTotal = 0;
  private byPhase: Record<number, number> = {};
  private byAgent: Record<string, number> = {};
  private byWorkItem: Record<string, number> = {};
  private byTask: Record<string, number> = {};

  constructor(options?: TokenTrackerOptions) {
    this.retainRecords = options?.retainRecords ?? true;
  }

  /**
   * Record token usage for an invocation.
   */
  record(entry: TokenUsageEntry): void {
    const { workItemId, taskId, agent, phase, tokens, input, output, cachedInput } = entry;
    assertFiniteNonNegative('tokens', tokens);
    if (input !== undefined) assertFiniteNonNegative('input', input);
    if (output !== undefined) assertFiniteNonNegative('output', output);
    if (cachedInput !== undefined) assertFiniteNonNegative('cachedInput', cachedInput);

    const rec: TokenRecord = {
      workItemId,
      agent,
      phase,
      tokens,
      timestamp: new Date().toISOString(),
      input,
      output,
      cachedInput,
      ...(taskId !== undefined ? { taskId } : {}),
    };
    this.recordCount += 1;
    if (this.retainRecords) {
      this.records.push(rec);
    }
    this.accumulateRecord(rec);
  }

  private accumulateRecord(rec: TokenRecord): void {
    this.total += rec.tokens;
    if (rec.cachedInput !== undefined) {
      this.cachedInputTotal += rec.cachedInput;
    }
    this.byPhase[rec.phase] = (this.byPhase[rec.phase] ?? 0) + rec.tokens;
    this.byAgent[rec.agent] = (this.byAgent[rec.agent] ?? 0) + rec.tokens;
    if (rec.workItemId != null) {
      this.byWorkItem[rec.workItemId] = (this.byWorkItem[rec.workItemId] ?? 0) + rec.tokens;
    }
    if (rec.taskId != null) {
      this.byTask[rec.taskId] = (this.byTask[rec.taskId] ?? 0) + rec.tokens;
    }
  }

  /** Get total usage across all work items. */
  getTotal(): number {
    return this.total;
  }

  /** Get total cached input tokens across all recorded invocations and loaded aggregates. */
  getCachedInput(): number {
    return this.cachedInputTotal;
  }

  /** Get usage for a specific work item. */
  getWorkItemTotal(workItemId: string): number {
    return this.byWorkItem[workItemId] ?? 0;
  }

  /** Get usage broken down by agent. */
  getByAgent(): Record<string, number> {
    return { ...this.byAgent };
  }

  /** Get usage broken down by work item. */
  getByWorkItem(): Record<string, number> {
    return { ...this.byWorkItem };
  }

  /** Get usage broken down by task ID. */
  getByTask(): Record<string, number> {
    return { ...this.byTask };
  }

  /** Get usage broken down by phase. */
  getByPhase(): Record<number, number> {
    return { ...this.byPhase };
  }

  /**
   * Check whether usage (overall or scoped to `options.workItemId`) is `'ok'`,
   * `'warning'`, or `'exceeded'` relative to `limit`. An unset or zero limit is unlimited.
   */
  checkBudget(limit?: number, options?: CheckBudgetOptions): BudgetStatus {
    if (limit === undefined) return 'ok';
    assertFiniteNonNegative('budget', limit);
    if (limit === 0) return 'ok';
    const warnRatio = options?.warnRatio ?? 0.8;
    if (!Number.isFinite(warnRatio) || warnRatio < 0 || warnRatio > 1) {
      throw new RangeError(`warnRatio must be a finite number between 0 and 1 (received ${warnRatio})`);
    }
    const used = options?.workItemId !== undefined
      ? this.getWorkItemTotal(options.workItemId)
      : this.total;
    if (used > limit) return 'exceeded';
    if (used >= limit * warnRatio) return 'warning';
    return 'ok';
  }

  /**
   * Check whether usage is at or below `limit` (returns `true` when `limit` is unset or 0).
   */
  isWithinBudget(limit?: number, options?: CheckBudgetOptions): boolean {
    return this.checkBudget(limit, options) !== 'exceeded';
  }

  /** Get a summary of token usage. */
  getSummary(): TokenSummary {
    return {
      total: this.total,
      cachedInput: this.cachedInputTotal,
      byWorkItem: { ...this.byWorkItem },
      byTask: { ...this.byTask },
      byAgent: { ...this.byAgent },
      byPhase: { ...this.byPhase },
      recordCount: this.recordCount,
    };
  }

  /** Export aggregated counters for compact checkpoint persistence. */
  toCheckpointData(): TokenAggregateData {
    return {
      total: this.total,
      cachedInput: this.cachedInputTotal,
      recordCount: this.recordCount,
      byPhase: { ...this.byPhase },
      byAgent: { ...this.byAgent },
      byWorkItem: { ...this.byWorkItem },
      ...(Object.keys(this.byTask).length > 0 ? { byTask: { ...this.byTask } } : {}),
    };
  }

  /** Export all records (for checkpoint persistence). */
  exportRecords(): TokenRecord[] {
    return [...this.records];
  }

  /** Replace records and recompute running aggregates from them. */
  importRecords(records: TokenRecord[]): void {
    for (const rec of records) {
      assertFiniteNonNegative('tokens', rec.tokens);
      if (rec.input !== undefined) assertFiniteNonNegative('input', rec.input);
      if (rec.output !== undefined) assertFiniteNonNegative('output', rec.output);
      if (rec.cachedInput !== undefined) assertFiniteNonNegative('cachedInput', rec.cachedInput);
    }
    this.records = this.retainRecords ? [...records] : [];
    this.recordCount = records.length;
    this.total = 0;
    this.cachedInputTotal = 0;
    this.byPhase = {};
    this.byAgent = {};
    this.byWorkItem = {};
    this.byTask = {};
    for (const rec of records) {
      this.accumulateRecord(rec);
    }
  }

  /**
   * Restore state from pre-aggregated totals (e.g. from a checkpoint that
   * only persisted summaries, not individual records). Values accumulate.
   */
  loadFromAggregates(data: TokenAggregateData): void {
    assertFiniteNonNegative('total', data.total);
    if (data.cachedInput !== undefined) {
      assertFiniteNonNegative('cachedInput', data.cachedInput);
    }
    if (data.recordCount !== undefined) {
      assertFiniteNonNegative('recordCount', data.recordCount);
    }
    if (data.byPhase) {
      for (const tokens of Object.values(data.byPhase)) {
        assertFiniteNonNegative('byPhase', tokens);
      }
    }
    if (data.byAgent) {
      for (const tokens of Object.values(data.byAgent)) {
        assertFiniteNonNegative('byAgent', tokens);
      }
    }
    if (data.byWorkItem) {
      for (const tokens of Object.values(data.byWorkItem)) {
        assertFiniteNonNegative('byWorkItem', tokens);
      }
    }
    if (data.byTask) {
      for (const tokens of Object.values(data.byTask)) {
        assertFiniteNonNegative('byTask', tokens);
      }
    }

    this.total += data.total;
    if (data.cachedInput !== undefined) {
      this.cachedInputTotal += data.cachedInput;
    }
    if (data.recordCount !== undefined) {
      this.recordCount += data.recordCount;
    }
    if (data.byPhase) {
      for (const [phase, tokens] of Object.entries(data.byPhase)) {
        const key = Number(phase);
        this.byPhase[key] = (this.byPhase[key] ?? 0) + tokens;
      }
    }
    if (data.byAgent) {
      for (const [agent, tokens] of Object.entries(data.byAgent)) {
        this.byAgent[agent] = (this.byAgent[agent] ?? 0) + tokens;
      }
    }
    if (data.byWorkItem) {
      for (const [workItemId, tokens] of Object.entries(data.byWorkItem)) {
        this.byWorkItem[workItemId] = (this.byWorkItem[workItemId] ?? 0) + tokens;
      }
    }
    if (data.byTask) {
      for (const [taskId, tokens] of Object.entries(data.byTask)) {
        this.byTask[taskId] = (this.byTask[taskId] ?? 0) + tokens;
      }
    }
  }
}

export interface TokenAggregateData {
  total: number;
  cachedInput?: number;
  recordCount?: number;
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
