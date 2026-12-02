import { join } from 'node:path';
import { issueStateDir, type RuntimeConfig } from '../../config/loader.js';
import type { IssueDetail, PullRequestInfo, PullRequestMergeMethod } from '../../platform/provider.js';
import type { PlatformProvider } from '../../platform/provider.js';
import { WorktreeManager, RemoteBranchMissingError, type WorktreeInfo } from '../../git/worktree.js';
import { AgentLauncher } from '../agent-launcher.js';
import { CheckpointManager, FleetCheckpointManager } from '../checkpoint.js';
import { FleetProgressWriter } from '../progress.js';
import { WorkItemDag } from './work-item-dag.js';
import { IssueOrchestrator, type IssueResult } from '../pipeline/issue-orchestrator.js';
import { TokenTracker, type TokenSummary } from '@cadre-dev/framework/runtime';
import { CostEstimator, Logger } from '@cadre-dev/framework/core';
import { FleetEventBus } from './fleet-event-bus.js';
import { NotificationManager } from '../../notifications/index.js';
import { ReviewResponseOrchestrator } from '../review-response-orchestrator.js';
import { DependencyMergeConflictError } from '../../errors.js';
import { ContextBuilder } from '../../agents/context-builder.js';
import type { DependencyMergeConflictContext } from '../../git/dependency-branch-merger.js';
import { FleetReporter } from './fleet-reporter.js';
import { FleetScheduler } from './fleet-scheduler.js';
import { CheckpointReconciler } from './checkpoint-reconciler.js';
import { MergeConflictResolver } from './merge-conflict-resolver.js';
import { PullRequestCompletionQueue, type CompletionFailure } from '../merge/pr-completion-queue.js';
import { LoreIndexBuilder, resolveLoreConfig, type LoreConfig } from '../lore/lore-index-builder.js';
import { LoreMcpConfigWriter } from '../lore/lore-mcp-config.js';

export interface FleetResult {
  /** Whether all issues were resolved successfully. */
  success: boolean;
  /** Per-issue outcomes. */
  issues: IssueResult[];
  /** Issues that completed and had PRs opened. */
  prsCreated: PullRequestInfo[];
  /** Issues that failed or were blocked. */
  failedIssues: Array<{ issueNumber: number; error: string }>;
  /** Issues where code is complete but no PR was created. */
  codeDoneNoPR: Array<{ issueNumber: number; branch: string }>;
  /** Total duration across all pipelines. */
  totalDuration: number;
  /** Aggregate token usage. */
  tokenUsage: TokenSummary;
  /** Summary of resume open-PR completion subsystem execution. */
  prCompletion?: {
    queued: number;
    failed: number;
    failures: CompletionFailure[];
  };
}

/**
 * Manages all issue pipelines running in parallel.
 */
export class FleetOrchestrator {
  private readonly cadreDir: string;
  private readonly fleetCheckpoint: FleetCheckpointManager;
  private readonly fleetProgress: FleetProgressWriter;
  private readonly tokenTracker: TokenTracker;
  private readonly costEstimator: CostEstimator;
  private readonly contextBuilder: ContextBuilder;
  private readonly mergeConflictResolver: MergeConflictResolver;
  private readonly loreConfig: LoreConfig;
  private readonly loreIndexBuilder: LoreIndexBuilder | undefined;
  private readonly loreMcpConfigWriter: LoreMcpConfigWriter | undefined;
  private fleetBudgetExceeded = false;
  private eventBus!: FleetEventBus;
  private reporter!: FleetReporter;
  private readonly prCompletionQueue: PullRequestCompletionQueue;
  private readonly autoCompleteEnabled: boolean;

  constructor(
    private readonly config: RuntimeConfig,
    private readonly issues: IssueDetail[],
    private readonly worktreeManager: WorktreeManager,
    private readonly launcher: AgentLauncher,
    private readonly platform: PlatformProvider,
    private readonly logger: Logger,
    private readonly notifications: NotificationManager = new NotificationManager(),
    private readonly dag?: WorkItemDag<IssueDetail>,
    private readonly dagDepMap?: Record<number, number[]>,
  ) {
    this.cadreDir = config.stateDir;
    this.fleetCheckpoint = new FleetCheckpointManager(this.cadreDir, config.projectName, logger);
    this.fleetProgress = new FleetProgressWriter(this.cadreDir, logger);
    this.tokenTracker = new TokenTracker();
    this.costEstimator = new CostEstimator(config.agent.copilot);
    this.contextBuilder = new ContextBuilder(config, logger);
    this.mergeConflictResolver = new MergeConflictResolver(
      config,
      worktreeManager,
      this.contextBuilder,
      launcher,
      logger,
    );

    // Lore knowledge-base integration
    this.loreConfig = resolveLoreConfig(config);
    if (this.loreConfig.enabled) {
      this.loreIndexBuilder = new LoreIndexBuilder(this.loreConfig, logger);
      this.loreMcpConfigWriter = new LoreMcpConfigWriter(this.loreConfig, config.agent.backend, logger);
    }

    const autoComplete = this.resolveAutoCompleteConfig();
    this.autoCompleteEnabled = autoComplete.enabled;
    this.prCompletionQueue = new PullRequestCompletionQueue(
      this.platform,
      this.logger,
      this.config.baseBranch,
      autoComplete.mergeMethod,
      autoComplete.enabled,
      (dependencyIssueNumber) => {
        const status = this.fleetCheckpoint.getWorkItemStatus(String(dependencyIssueNumber))?.status;
        if (status === 'completed') return true;
        return this.prCompletionQueue.isIssueCompleted(dependencyIssueNumber);
      },
      autoComplete.enabled ? this.mergeConflictResolver.buildCompletionQueueConflictResolver() : undefined,
    );
  }

  /**
   * Execute all issue pipelines with bounded parallelism.
   */
  async run(): Promise<FleetResult> {

    const startTime = Date.now();

    // Load fleet checkpoint
    await this.fleetCheckpoint.load();

    // On resume, reconcile stale checkpoint entries against actual PR state.
    if (this.config.options.resume) {
      const reconciler = new CheckpointReconciler(
        this.config,
        this.issues,
        this.fleetCheckpoint,
        this.worktreeManager,
        this.platform,
        this.prCompletionQueue,
        this.logger,
        this.dagDepMap,
      );
      await reconciler.reconcile();
    }

    const eventBus = new FleetEventBus(this.notifications, this.fleetProgress);
    const reporter = new FleetReporter(
      this.config, this.issues, this.fleetCheckpoint, this.fleetProgress, this.tokenTracker, this.logger,
    );
    const scheduler = new FleetScheduler(
      this.config, this.issues, this.fleetCheckpoint, this.platform, this.logger, this.dagDepMap,
    );
    this.eventBus = eventBus;
    this.reporter = reporter;

    this.logger.info(`Fleet starting: ${this.issues.length} issues, max ${this.config.options.maxParallelIssues} parallel`);
    await eventBus.appendFleetStarted(this.issues.length);
    await eventBus.dispatchFleetStarted(this.issues.length, this.config.options.maxParallelIssues);

    // Filter out already completed issues on resume
    const issuesToProcess = this.config.options.resume
      ? this.issues.filter((issue) => !this.fleetCheckpoint.isWorkItemCompleted(String(issue.number)))
      : this.issues;

    if (issuesToProcess.length < this.issues.length) {
      const skipped = this.issues.length - issuesToProcess.length;
      this.logger.info(`Resume: skipping ${skipped} already-completed issues`);
    }

    // Pre-fetch remote refs once before any per-issue pipeline starts
    await this.worktreeManager.prefetch();

    // Build (or refresh) the shared agent-file cache so worktree provision
    // creates symlinks instead of copying files into every worktree.
    await this.worktreeManager.buildAgentCache();

    const results = await scheduler.schedule(
      issuesToProcess,
      (issue, dag) => this.processIssue(issue, dag),
      (issue) => this.markIssueDepBlocked(issue),
      this.dag,
    );

    await this.prCompletionQueue.drain();
    const completionFailures = this.prCompletionQueue.getFailures();
    const queuedCompletions = this.prCompletionQueue.getQueuedCount();
    if (this.prCompletionQueue.getQueuedCount() > 0) {
      this.logger.info(
        `PR completion subsystem finished: ${this.prCompletionQueue.getQueuedCount()} queued, ${completionFailures.length} failed`,
      );
    }

    // Promote issues whose PRs were successfully merged by the completion queue
    // from 'code-complete' to 'completed'.  Issues whose merges failed stay as
    // 'code-complete' so the next resume run can retry them.
    const mergedIssueNumbers = this.prCompletionQueue.getCompletedIssueNumbers();
    for (const issueNumber of mergedIssueNumbers) {
      const current = this.fleetCheckpoint.getWorkItemStatus(String(issueNumber));
      if (current && current.status === 'code-complete') {
        await this.fleetCheckpoint.setWorkItemStatus(
          String(issueNumber),
          'completed',
          current.worktreePath,
          current.branchName,
          current.lastPhase,
          current.issueTitle,
        );
        this.logger.info(
          `Promoted issue #${issueNumber} from code-complete to completed after PR merge`,
          { workItemId: String(issueNumber) },
        );
      }
    }

    // Aggregate results
    const fleetResult = reporter.aggregateResults(results, startTime);
    fleetResult.prCompletion = {
      queued: queuedCompletions,
      failed: completionFailures.length,
      failures: completionFailures,
    };

    // Write run report
    await reporter.writeReport(fleetResult, startTime);

    // Write final progress
    await reporter.writeFleetProgress(fleetResult);
    await eventBus.appendFleetCompleted(fleetResult.prsCreated.length, fleetResult.failedIssues.length);
    await eventBus.dispatchFleetCompleted(
      fleetResult.success,
      fleetResult.prsCreated.length,
      fleetResult.failedIssues.length,
      fleetResult.totalDuration,
      fleetResult.tokenUsage.total,
    );

    return fleetResult;
  }

  private resolveAutoCompleteConfig(): { enabled: boolean; mergeMethod: PullRequestMergeMethod } {
    const autoComplete = this.config.pullRequest.autoComplete;
    if (autoComplete == null) {
      return { enabled: false, mergeMethod: 'squash' };
    }

    if (typeof autoComplete === 'boolean') {
      return { enabled: autoComplete, mergeMethod: 'squash' };
    }

    return {
      enabled: autoComplete.enabled ?? false,
      mergeMethod: autoComplete.merge_method ?? 'squash',
    };
  }

  /**
   * Execute review-response pipelines (phases 3–5) for issues with open PRs
   * that have unresolved review threads.
   */
  async runReviewResponse(issueNumbers?: number[]): Promise<FleetResult> {
    const startTime = Date.now();
    const orchestrator = new ReviewResponseOrchestrator(
      this.config,
      this.worktreeManager,
      this.launcher,
      this.platform,
      this.logger,
      this.notifications,
    );

    const rrResult = await orchestrator.run(issueNumbers);

    const issueResults: IssueResult[] = rrResult.issues
      .filter((o) => !o.skipped && o.result != null)
      .map((o) => o.result!);

    const prsCreated = issueResults.filter((r) => r.pr != null).map((r) => r.pr!);

    const failedIssues = rrResult.issues
      .filter((o) => !o.skipped && (o.result == null || !o.result.success))
      .map((o) => ({
        issueNumber: o.issueNumber,
        error: o.result?.error ?? 'Review response pipeline failed',
      }));

    return {
      success: failedIssues.length === 0,
      issues: issueResults,
      prsCreated,
      failedIssues,
      codeDoneNoPR: [],
      totalDuration: Date.now() - startTime,
      tokenUsage: this.tokenTracker.getSummary(),
      prCompletion: {
        queued: 0,
        failed: 0,
        failures: [],
      },
    };
  }

  /**
   * Process a single issue through its full pipeline.
   */
  private async processIssue(issue: IssueDetail, dag?: WorkItemDag<IssueDetail>): Promise<IssueResult> {
    // Abort early if fleet budget was already exceeded by a completed issue
    if (this.fleetBudgetExceeded) {
      this.logger.warn(`Skipping issue #${issue.number}: fleet budget exceeded`, {
        workItemId: String(issue.number),
      });
      await this.fleetCheckpoint.setWorkItemStatus(
        String(issue.number),
        'budget-exceeded',
        '',
        '',
        0,
        issue.title,
        'Fleet budget exceeded',
      );
      return {
        issueNumber: issue.number,
        issueTitle: issue.title,
        success: false,
        codeComplete: false,
        budgetExceeded: true,
        phases: [],
        totalDuration: 0,
        tokenUsage: 0,
        error: 'Fleet budget exceeded',
      };
    }

    this.logger.info(`Processing issue #${issue.number}: ${issue.title}`, {
      workItemId: String(issue.number),
    });

    try {
      // 1. Check for an existing open PR before provisioning
      const branchName = this.worktreeManager.resolveBranchName(issue.number, issue.title);
      try {
        const existingPR = await this.platform.findOpenPR(issue.number, branchName);
        if (existingPR !== null) {
          this.logger.info(
            `Skipping issue #${issue.number}: existing open PR found at ${existingPR.url}`,
            { workItemId: String(issue.number) },
          );
          this.prCompletionQueue.enqueue({
            issueNumber: issue.number,
            issueTitle: issue.title,
            prNumber: existingPR.number,
            prUrl: existingPR.url,
            branch: branchName,
            dependencyIssueNumbers: dag ? dag.getDirectDeps(issue.number) : [],
          });
          // Mark code-complete (not completed) — the completion queue will
          // promote to 'completed' only after the PR is actually merged.
          // If auto-complete is disabled the queue is a no-op and the PR
          // stays open, so code-complete is still the correct status.
          await this.fleetCheckpoint.setWorkItemStatus(
            String(issue.number),
            'code-complete',
            '',
            branchName,
            0,
            issue.title,
          );
          return {
            issueNumber: issue.number,
            issueTitle: issue.title,
            success: true,
            codeComplete: false,
            pr: existingPR,
            phases: [],
            totalDuration: 0,
            tokenUsage: 0,
          };
        }

        // 1b. Check for an already-merged PR (e.g. merged since the last run)
        const allPRs = await this.platform.listPullRequests({ head: branchName, state: 'all' });
        const mergedPR = allPRs.find((pr) => pr.state === 'merged');
        if (mergedPR) {
          this.logger.info(
            `Skipping issue #${issue.number}: PR #${mergedPR.number} is already merged`,
            { workItemId: String(issue.number) },
          );
          await this.fleetCheckpoint.setWorkItemStatus(
            String(issue.number),
            'completed',
            '',
            branchName,
            0,
            issue.title,
          );
          return {
            issueNumber: issue.number,
            issueTitle: issue.title,
            success: true,
            codeComplete: false,
            pr: mergedPR,
            phases: [],
            totalDuration: 0,
            tokenUsage: 0,
          };
        }
      } catch (prErr) {
        this.logger.warn(
          `Could not check for existing PR for issue #${issue.number}: ${prErr}`,
          { workItemId: String(issue.number) },
        );
      }

      // 2. Provision worktree
      let worktree: WorktreeInfo;
      if (dag) {
        const transitiveDeps = dag.getTransitiveDepsOrdered(issue.number);
        if (transitiveDeps.length > 0) {
          try {
            worktree = await this.worktreeManager.provisionWithDeps(
              issue.number,
              issue.title,
              transitiveDeps,
              this.config.options.resume,
              this.config.dag?.onDependencyMergeConflict === 'resolve'
                ? (ctx: DependencyMergeConflictContext) =>
                    this.mergeConflictResolver.resolveDagDependencyMergeConflict(issue, ctx)
                : undefined,
            );
          } catch (err) {
            if (err instanceof DependencyMergeConflictError) {
              const error = String(err);
              this.logger.warn(
                `Dependency merge conflict for issue #${issue.number}: ${error}`,
                { workItemId: String(issue.number) },
              );
              await this.fleetCheckpoint.setWorkItemStatus(
                String(issue.number),
                'dep-merge-conflict',
                '',
                branchName,
                0,
                issue.title,
                error,
              );
              return {
                issueNumber: issue.number,
                issueTitle: issue.title,
                success: false,
                codeComplete: false,
                phases: [],
                totalDuration: 0,
                tokenUsage: 0,
                error,
              };
            }
            throw err;
          }
        } else {
          worktree = await this.worktreeManager.provision(
            issue.number,
            issue.title,
            this.config.options.resume,
          );
        }
      } else {
        worktree = await this.worktreeManager.provision(
          issue.number,
          issue.title,
          this.config.options.resume,
        );
      }

      // 3. Update fleet checkpoint
      await this.fleetCheckpoint.setWorkItemStatus(
        String(issue.number),
        'in-progress',
        worktree.path,
        worktree.branch,
        0,
        issue.title,
      );

      // 4. Set up per-issue progress directory
      const progressDir = issueStateDir(this.cadreDir, issue.number);

      // 4. Create per-issue checkpoint manager
      const checkpoint = new CheckpointManager(progressDir, this.logger);
      await checkpoint.load(String(issue.number));
      await checkpoint.setWorktreeInfo(
        worktree.path,
        worktree.branch,
        worktree.baseCommit,
      );

      // 5. Create per-issue orchestrator
      //
      // Before creating the orchestrator, build the Lore knowledge-base
      // index for this worktree (once per issue) and write the MCP config
      // so every agent invocation can query the pre-built index.
      if (this.loreIndexBuilder) {
        const indexed = await this.loreIndexBuilder.buildIndex(worktree.path, issue.number);
        if (indexed && this.loreMcpConfigWriter) {
          await this.loreMcpConfigWriter.writeMcpConfig(worktree.path, issue.number);
        }
      }

      const issueOrchestrator = new IssueOrchestrator(
        this.config,
        issue,
        worktree,
        checkpoint,
        this.launcher,
        this.platform,
        this.logger.child(String(issue.number), join(this.cadreDir, 'logs')),
        this.notifications,
        () => this.worktreeManager.resyncAgentFiles(worktree.path, issue.number).then(() => {}).catch((err: unknown) => {
          this.logger.warn(`Failed to resync agent files for issue #${issue.number}: ${err}`);
        }),
      );

      // 6. Run the 5-phase pipeline
      const result = await issueOrchestrator.run();

      // 7. Update fleet checkpoint
      // When auto-complete is enabled and a PR was created, mark 'code-complete'
      // instead of 'completed' — the completion queue promotes to 'completed'
      // only after the PR is actually merged.
      const willEnqueueForCompletion = this.autoCompleteEnabled && result.pr?.number != null && result.success;
      const status = result.budgetExceeded
        ? 'budget-exceeded'
        : result.success
          ? (willEnqueueForCompletion ? 'code-complete' : 'completed')
          : result.codeComplete
            ? 'code-complete'
            : 'failed';
      await this.fleetCheckpoint.setWorkItemStatus(
        String(issue.number),
        status,
        worktree.path,
        worktree.branch,
        result.phases.length,
        issue.title,
        result.error,
      );

      // Fix 2: Enqueue newly-created PRs into the serial completion queue.
      // Previously each issue merged inline during Phase 5, causing parallel
      // merge races.  Now all merges go through the completion queue which
      // processes them serially in DAG order.
      if (result.pr?.number != null && result.success) {
        this.prCompletionQueue.enqueue({
          issueNumber: issue.number,
          issueTitle: issue.title,
          prNumber: result.pr.number,
          prUrl: result.pr.url,
          branch: worktree.branch,
          dependencyIssueNumbers: dag ? dag.getDirectDeps(issue.number) : [],
        });
      }

      // 8. Record token usage
      if (result.tokenUsage !== null) {
        this.tokenTracker.record(String(issue.number), 'total', 0, result.tokenUsage);
        await this.fleetCheckpoint.recordTokenUsage(String(issue.number), result.tokenUsage);
      }

      // 9. Check budget
      const budgetStatus = this.tokenTracker.checkFleetBudget(
        this.config.options.tokenBudget,
      );
      if (budgetStatus === 'exceeded') {
        this.fleetBudgetExceeded = true;
        this.logger.error('Fleet token budget exceeded — pausing', {
          data: {
            current: this.tokenTracker.getTotal(),
            budget: this.config.options.tokenBudget,
          },
        });
        await this.eventBus.dispatchBudgetExceeded(
          this.tokenTracker.getTotal(),
          this.config.options.tokenBudget ?? 0,
        );
      } else if (budgetStatus === 'warning') {
        const current = this.tokenTracker.getTotal();
        const budget = this.config.options.tokenBudget ?? 0;
        await this.eventBus.dispatchBudgetWarning(
          current,
          budget,
          budget > 0 ? Math.round((current / budget) * 100) : 0,
        );
      }

      // Update progress
      await this.reporter.writeFleetProgressIncremental();

      return result;
    } catch (err) {
      if (err instanceof RemoteBranchMissingError) {
        const error = `Skipping issue #${issue.number}: remote branch is missing — ${err.message}`;
        this.logger.warn(error, { workItemId: String(issue.number) });
        await this.fleetCheckpoint.setWorkItemStatus(
          String(issue.number),
          'failed',
          '',
          '',
          0,
          issue.title,
          error,
        );
        return {
          issueNumber: issue.number,
          issueTitle: issue.title,
          success: false,
          codeComplete: false,
          phases: [],
          totalDuration: 0,
          tokenUsage: 0,
          error,
        };
      }

      const error = String(err);
      this.logger.error(`Issue #${issue.number} failed: ${error}`, {
        workItemId: String(issue.number),
      });

      await this.fleetCheckpoint.setWorkItemStatus(
        String(issue.number),
        'failed',
        '',
        '',
        0,
        issue.title,
        error,
      );

      return {
        issueNumber: issue.number,
        issueTitle: issue.title,
        success: false,
        codeComplete: false,
        phases: [],
        totalDuration: 0,
        tokenUsage: 0,
        error,
      };
    }
  }

  /**
   * Mark a single issue as dep-blocked in the fleet checkpoint and return a failed IssueResult.
   */
  private async markIssueDepBlocked(issue: IssueDetail): Promise<IssueResult> {
    this.logger.info(`Marking issue #${issue.number} as dep-blocked`, { workItemId: String(issue.number) });
    await this.fleetCheckpoint.setWorkItemStatus(
      String(issue.number),
      'dep-blocked',
      '',
      '',
      0,
      issue.title,
      'Blocked by dependency failure',
    );
    return {
      issueNumber: issue.number,
      issueTitle: issue.title,
      success: false,
      codeComplete: false,
      phases: [],
      totalDuration: 0,
      tokenUsage: 0,
      error: 'dep-blocked',
    };
  }
}
