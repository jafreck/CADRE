import { join } from 'node:path';
import { writeFile } from 'node:fs/promises';
import { simpleGit } from 'simple-git';
import { issueStateDir, type RuntimeConfig } from '../../config/loader.js';
import { getCadreArtifactPatterns } from '../../config/backend-options.js';
import type { IssueDetail } from '../../platform/provider.js';
import type { WorktreeManager } from '../../git/worktree.js';
import type { AgentLauncher } from '../agent-launcher.js';
import type { ContextBuilder } from '../../agents/context-builder.js';
import type { Logger } from '@cadre-dev/framework/core';
import { ensureDir, exists } from '../../util/fs.js';
import type { DependencyMergeConflictContext } from '../../git/dependency-branch-merger.js';
import type { MergeConflictResolverFn } from '../merge/pr-completion-queue.js';

/**
 * Handles merge conflict resolution for both the PR completion queue and
 * DAG dependency branch composition.
 */
export class MergeConflictResolver {
  constructor(
    private readonly config: RuntimeConfig,
    private readonly worktreeManager: WorktreeManager,
    private readonly contextBuilder: ContextBuilder,
    private readonly launcher: AgentLauncher,
    private readonly logger: Logger,
  ) {}

  /**
   * Build a conflict resolver callback for the PR completion queue.
   *
   * When a pre-existing PR cannot merge due to dirty state, this callback
   * fetches base, attempts a merge, detects conflicted files, auto-resolves
   * cadre-artifact-only conflicts or launches the conflict-resolver agent,
   * commits, and pushes.
   */
  buildCompletionQueueConflictResolver(): MergeConflictResolverFn {
    const cadreArtifactPatterns = getCadreArtifactPatterns();
    const isCadreArtifact = (f: string) => cadreArtifactPatterns.some((p) => f.includes(p));

    return async (item, errorDetails) => {
      let worktreePath = this.worktreeManager.getWorktreePath(item.issueNumber);
      const progressDir = issueStateDir(this.config.stateDir, item.issueNumber);
      await ensureDir(progressDir);

      if (!(await exists(worktreePath))) {
        this.logger.info(
          `Provisioning worktree for conflict resolution on PR #${item.prNumber} (issue #${item.issueNumber})`,
          { workItemId: String(item.issueNumber) },
        );
        const wtInfo = await this.worktreeManager.provisionFromBranch(item.issueNumber, item.branch);
        worktreePath = wtInfo.path;
      }

      const git = simpleGit(worktreePath);
      await git.fetch('origin', this.config.baseBranch);

      try {
        await git.merge([`origin/${this.config.baseBranch}`, '--no-edit']);
      } catch {
        const conflictedFiles = await this.getConflictedFiles(git);
        if (conflictedFiles.length === 0) {
          this.logger.warn(
            `PR #${item.prNumber} reported dirty merge state, but no conflicted files were detected`,
            { workItemId: String(item.issueNumber) },
          );
          return false;
        }

        const realConflicts = conflictedFiles.filter((f) => !isCadreArtifact(f));
        if (realConflicts.length === 0) {
          this.logger.info(
            `All ${conflictedFiles.length} conflicted file(s) for PR #${item.prNumber} are cadre artifacts — auto-resolving`,
            { workItemId: String(item.issueNumber) },
          );
          for (const f of conflictedFiles) {
            await git.raw(['checkout', '--theirs', f]).catch(() => {});
          }
          await git.add(['-A']);
          for (const p of cadreArtifactPatterns) {
            await git.raw(['restore', '--staged', '--', p]).catch(() => {});
          }
          await git.raw(['commit', '--no-edit']);
        } else {
          const conflictDetailsPath = join(progressDir, 'merge-conflict-details.txt');
          await writeFile(conflictDetailsPath, errorDetails, 'utf-8');

          const contextPath = await this.contextBuilder.build('conflict-resolver', {
            issueNumber: item.issueNumber,
            worktreePath,
            conflictedFiles,
            progressDir,
          });

          const resolverResult = await this.launcher.launchAgent(
            {
              agent: 'conflict-resolver',
              workItemId: String(item.issueNumber),
              phase: 5,
              contextPath,
              outputPath: join(progressDir, 'merge-conflict-resolution-report.md'),
            },
            worktreePath,
          );

          if (!resolverResult.success) {
            this.logger.warn(
              `conflict-resolver failed for PR #${item.prNumber}`,
              { workItemId: String(item.issueNumber) },
            );
            return false;
          }

          // Stage resolved files before checking remaining unmerged paths.
          await git.add(conflictedFiles);

          const remaining = await this.getConflictedFiles(git);
          if (remaining.length > 0) {
            this.logger.warn(
              `conflict-resolver left ${remaining.length} unresolved file(s) for PR #${item.prNumber}`,
              { workItemId: String(item.issueNumber) },
            );
            return false;
          }

          await git.add(['-A']);
          for (const p of cadreArtifactPatterns) {
            await git.raw(['restore', '--staged', '--', p]).catch(() => {});
          }
          await git.raw(['commit', '--no-edit']);
        }
      }

      await git.push('origin', item.branch, ['--force-with-lease']);
      this.logger.info(
        `Resolved merge conflicts for PR #${item.prNumber} and pushed`,
        { workItemId: String(item.issueNumber) },
      );
      return true;
    };
  }

  /**
   * Resolve a merge conflict encountered while composing DAG dependency branches.
   */
  async resolveDagDependencyMergeConflict(
    issue: IssueDetail,
    context: DependencyMergeConflictContext,
  ): Promise<boolean> {
    const progressDir = issueStateDir(this.config.stateDir, issue.number);
    await ensureDir(progressDir);

    this.logger.info(
      `DAG dependency merge conflict detected for issue #${issue.number}; launching dep-conflict-resolver`,
      {
        workItemId: String(issue.number),
        data: { conflictedFiles: context.conflictedFiles, conflictingBranch: context.conflictingBranch },
      },
    );

    const conflictContextPath = await this.contextBuilder.build('dep-conflict-resolver', {
      issueNumber: issue.number,
      worktreePath: context.depsWorktreePath,
      conflictedFiles: context.conflictedFiles,
      conflictingBranch: context.conflictingBranch,
      depsBranch: context.depsBranch,
      progressDir,
    });

    const resolverResult = await this.launcher.launchAgent(
      {
        agent: 'dep-conflict-resolver',
        workItemId: String(issue.number),
        phase: 0,
        contextPath: conflictContextPath,
        outputPath: join(progressDir, 'dep-conflict-resolution-report.md'),
      },
      context.depsWorktreePath,
    );

    if (!resolverResult.success || !resolverResult.outputExists) {
      this.logger.warn(
        `dep-conflict-resolver failed for issue #${issue.number}; proceeding with dep-merge-conflict fallback`,
        {
          workItemId: String(issue.number),
          data: {
            timedOut: resolverResult.timedOut,
            exitCode: resolverResult.exitCode,
            outputExists: resolverResult.outputExists,
          },
        },
      );
      return false;
    }

    this.logger.info(`dep-conflict-resolver completed for issue #${issue.number}`, {
      workItemId: String(issue.number),
      data: { outputPath: resolverResult.outputPath },
    });
    return true;
  }

  private async getConflictedFiles(git: ReturnType<typeof simpleGit>): Promise<string[]> {
    try {
      const output = await git.raw(['diff', '--name-only', '--diff-filter=U']);
      return output
        .trim()
        .split('\n')
        .map((file) => file.trim())
        .filter((file) => file.length > 0);
    } catch {
      return [];
    }
  }
}
