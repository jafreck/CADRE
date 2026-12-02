import { issueStateDir, type RuntimeConfig } from '../../config/loader.js';
import type { IssueDetail, PlatformProvider } from '../../platform/provider.js';
import type { WorktreeManager } from '../../git/worktree.js';
import { CheckpointManager, type FleetCheckpointManager } from '../checkpoint.js';
import type { Logger } from '@cadre-dev/framework/core';
import { exists } from '../../util/fs.js';
import type { PullRequestCompletionQueue } from '../merge/pr-completion-queue.js';
import { MergeRetryHelper } from '../merge/merge-retry.js';

/**
 * Reconciles stale fleet checkpoint statuses against actual platform PR state
 * on resume.
 *
 * Phase 1 — Promote merged PRs: for each reconcilable issue with a branch,
 *   query the platform; if a merged PR is found, promote to 'completed'.
 *
 * Phase 2 — Retry merge for dep-merge-conflict: for dep-merge-conflict issues
 *   whose PRs are still open, attempt to merge again and promote on success.
 *
 * Phase 3 — Clear dep-blocked: for dep-blocked issues whose dependencies are
 *   now all completed, clear the checkpoint entry so the issue is re-scheduled.
 *
 * Phase 4 — Reconcile code-complete issues with errors: re-enqueue open PRs to
 *   the completion queue, or clear status and reset phase 5 when no PR exists.
 */
export class CheckpointReconciler {
  constructor(
    private readonly config: RuntimeConfig,
    private readonly issues: IssueDetail[],
    private readonly fleetCheckpoint: FleetCheckpointManager,
    private readonly worktreeManager: WorktreeManager,
    private readonly platform: PlatformProvider,
    private readonly prCompletionQueue: PullRequestCompletionQueue,
    private readonly logger: Logger,
    private readonly dagDepMap?: Record<number, number[]>,
  ) {}

  async reconcile(): Promise<void> {
    const reconcilableStatuses = new Set([
      'dep-merge-conflict',
      'dep-failed',
      'dep-build-broken',
      'failed',
    ]);

    const allStatuses = this.fleetCheckpoint.getAllWorkItemStatuses();

    const issueMap = new Map(this.issues.map((i) => [i.number, i]));
    const resolveBranch = (workItemId: string, stored: string): string => {
      if (stored) return stored;
      const issueNum = Number(workItemId);
      const issue = issueMap.get(issueNum);
      return this.worktreeManager.resolveBranchName(issueNum, issue?.title);
    };

    const toReconcile = allStatuses.filter(
      ([num, s]) => reconcilableStatuses.has(s.status) && resolveBranch(num, s.branchName),
    );

    const codeCompleteWithError = allStatuses.filter(
      ([num, s]) => s.status === 'code-complete' && s.error && resolveBranch(num, s.branchName),
    );

    // ── Phase 1: Promote issues whose PRs have been merged ──
    let promoted = 0;
    const allReconcilable = [...toReconcile, ...codeCompleteWithError];
    if (allReconcilable.length > 0) {
      this.logger.info(
        `Resume reconciliation: checking ${allReconcilable.length} issues against actual PR state`,
      );

      for (const [issueNumber, issueStatus] of allReconcilable) {
        const branch = resolveBranch(issueNumber, issueStatus.branchName);
        try {
          const prs = await this.platform.listPullRequests({
            head: branch,
            state: 'all',
          });
          const merged = prs.find((pr) => pr.state === 'merged');
          if (merged) {
            this.logger.info(
              `Reconciliation: issue #${issueNumber} has merged PR #${merged.number} — promoting '${issueStatus.status}' → 'completed'`,
              { workItemId: issueNumber },
            );
            await this.fleetCheckpoint.setWorkItemStatus(
              issueNumber,
              'completed',
              issueStatus.worktreePath,
              branch,
              issueStatus.lastPhase,
              issueStatus.issueTitle,
            );
            promoted++;
          }
        } catch (err) {
          this.logger.warn(
            `Reconciliation: could not check PR state for issue #${issueNumber}: ${err}`,
            { workItemId: issueNumber },
          );
        }
      }
    }

    // ── Phase 2: Retry merge for dep-merge-conflict issues with open PRs ──
    const conflictIssues = allStatuses.filter(
      ([num, s]) => s.status === 'dep-merge-conflict' && resolveBranch(num, s.branchName),
    );
    let mergeRetried = 0;
    for (const [issueNumber, issueStatus] of conflictIssues) {
      if (this.fleetCheckpoint.isWorkItemCompleted(issueNumber)) continue;
      const branch = resolveBranch(issueNumber, issueStatus.branchName);
      try {
        const prs = await this.platform.listPullRequests({
          head: branch,
          state: 'open',
        });
        const openPR = prs[0];
        if (!openPR) continue;

        this.logger.info(
          `Reconciliation: retrying merge for issue #${issueNumber} PR #${openPR.number}`,
          { workItemId: issueNumber },
        );
        const helper = new MergeRetryHelper(this.platform, this.logger, this.config.baseBranch);
        const merged = await helper.mergeWithRetry({
          prNumber: openPR.number,
          prUrl: openPR.url,
          branch,
          issueNumber: Number(issueNumber),
        });
        if (merged) {
          this.logger.info(
            `Reconciliation: merge succeeded for issue #${issueNumber} PR #${openPR.number} — promoting to 'completed'`,
            { workItemId: issueNumber },
          );
          await this.fleetCheckpoint.setWorkItemStatus(
            issueNumber,
            'completed',
            issueStatus.worktreePath,
            branch,
            issueStatus.lastPhase,
            issueStatus.issueTitle,
          );
          promoted++;
          mergeRetried++;
        } else {
          this.logger.info(
            `Reconciliation: merge still failing for issue #${issueNumber} PR #${openPR.number}; will re-process`,
            { workItemId: issueNumber },
          );
          if (!issueStatus.branchName && branch) {
            await this.fleetCheckpoint.setWorkItemStatus(
              issueNumber,
              issueStatus.status,
              issueStatus.worktreePath,
              branch,
              issueStatus.lastPhase,
              issueStatus.issueTitle,
            );
          }
        }
      } catch (err) {
        this.logger.warn(
          `Reconciliation: could not retry merge for issue #${issueNumber}: ${err}`,
          { workItemId: issueNumber },
        );
      }
    }

    // ── Phase 3: Clear dep-blocked when dependencies are resolved ──
    const depBlockedIssues = allStatuses.filter(
      ([_, s]) => s.status === 'dep-blocked',
    );
    let cleared = 0;
    if (depBlockedIssues.length > 0 && this.dagDepMap) {
      for (const [issueNumber] of depBlockedIssues) {
        const deps = this.dagDepMap[Number(issueNumber)] ?? [];
        const allDepsCompleted = deps.every((dep) => this.fleetCheckpoint.isWorkItemCompleted(String(dep)));
        if (allDepsCompleted) {
          this.logger.info(
            `Reconciliation: clearing dep-blocked for issue #${issueNumber} — all dependencies now completed`,
            { workItemId: issueNumber },
          );
          await this.fleetCheckpoint.clearWorkItemStatus(issueNumber);
          cleared++;
        }
      }
    }

    // ── Phase 4: Reconcile code-complete issues with errors ──
    let codeCompleteReconciled = 0;
    for (const [issueNumber, issueStatus] of codeCompleteWithError) {
      if (this.fleetCheckpoint.isWorkItemCompleted(issueNumber)) continue;
      const branch = resolveBranch(issueNumber, issueStatus.branchName);
      try {
        const prs = await this.platform.listPullRequests({ head: branch, state: 'all' });
        const merged = prs.find((pr) => pr.state === 'merged');
        if (merged) {
          continue;
        }

        const openPR = prs.find((pr) => pr.state === 'open');
        if (openPR) {
          this.logger.info(
            `Reconciliation: re-enqueuing code-complete issue #${issueNumber} (PR #${openPR.number}) to completion queue`,
            { workItemId: issueNumber },
          );
          this.prCompletionQueue.enqueue({
            issueNumber: Number(issueNumber),
            issueTitle: issueStatus.issueTitle,
            prNumber: openPR.number,
            prUrl: openPR.url,
            branch,
            dependencyIssueNumbers: this.dagDepMap?.[Number(issueNumber)] ?? [],
          });
          await this.fleetCheckpoint.setWorkItemStatus(
            issueNumber,
            'code-complete',
            issueStatus.worktreePath,
            branch,
            issueStatus.lastPhase,
            issueStatus.issueTitle,
          );
          codeCompleteReconciled++;
        } else {
          this.logger.info(
            `Reconciliation: no PR found for code-complete issue #${issueNumber}; clearing for re-entry`,
            { workItemId: issueNumber },
          );
          await this.fleetCheckpoint.clearWorkItemStatus(issueNumber);

          const progressDir = issueStateDir(this.config.stateDir, issueNumber);
          if (await exists(progressDir)) {
            try {
              const issueCheckpoint = new CheckpointManager(progressDir, this.logger);
              await issueCheckpoint.load(issueNumber);
              await issueCheckpoint.resetPhases([5]);
              this.logger.info(
                `Reconciliation: reset phase 5 for issue #${issueNumber}`,
                { workItemId: issueNumber },
              );
            } catch (cpErr) {
              this.logger.warn(
                `Reconciliation: could not reset per-issue checkpoint for issue #${issueNumber}: ${cpErr}`,
                { workItemId: issueNumber },
              );
            }
          }
          codeCompleteReconciled++;
        }
      } catch (err) {
        this.logger.warn(
          `Reconciliation: could not reconcile code-complete issue #${issueNumber}: ${err}`,
          { workItemId: issueNumber },
        );
      }
    }

    if (promoted > 0 || cleared > 0 || codeCompleteReconciled > 0) {
      this.logger.info(
        `Resume reconciliation complete: promoted ${promoted} issues to 'completed'${mergeRetried > 0 ? ` (${mergeRetried} via merge retry)` : ''}, cleared ${cleared} dep-blocked, reconciled ${codeCompleteReconciled} code-complete`,
      );
    }
  }
}
