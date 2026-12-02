import type { FrameworkBoundaryEvent } from '../events.js';

export interface EventDispatcher {
  dispatch(event: FrameworkBoundaryEvent): Promise<void>;
}

export interface ProgressEventAppender {
  appendEvent(message: string): Promise<void>;
}

/**
 * Dispatches fleet-level lifecycle and budget events.
 */
export class FleetEventBus {
  constructor(
    private readonly notifications: EventDispatcher,
    private readonly fleetProgress: ProgressEventAppender,
  ) {}

  private async dispatchEvent(event: FrameworkBoundaryEvent): Promise<void> {
    await this.notifications.dispatch(event);
  }

  async dispatchFleetStarted(issueCount: number, maxParallel: number): Promise<void> {
    await this.dispatchEvent({
      type: 'fleet-started',
      issueCount,
      maxParallel,
    });
  }

  async dispatchFleetCompleted(
    success: boolean,
    prsCreated: number,
    failedIssues: number,
    totalDuration: number,
    totalTokens: number,
  ): Promise<void> {
    await this.dispatchEvent({
      type: 'fleet-completed',
      success,
      prsCreated,
      failedIssues,
      totalDuration,
      totalTokens,
    });
  }

  async dispatchBudgetExceeded(currentUsage: number, budget: number): Promise<void> {
    await this.dispatchEvent({
      type: 'budget-exceeded',
      scope: 'fleet',
      currentUsage,
      budget,
    });
  }

  async dispatchBudgetWarning(currentUsage: number, budget: number, percentUsed: number): Promise<void> {
    await this.dispatchEvent({
      type: 'budget-warning',
      scope: 'fleet',
      currentUsage,
      budget,
      percentUsed,
    });
  }

  async appendFleetStarted(issueCount: number): Promise<void> {
    await this.fleetProgress.appendEvent(
      `Fleet started: ${issueCount} issues`,
    );
  }

  async appendFleetCompleted(prsCreated: number, failedIssues: number): Promise<void> {
    await this.fleetProgress.appendEvent(
      `Fleet completed: ${prsCreated} PRs, ${failedIssues} failures`,
    );
  }
}
