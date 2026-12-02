import { issueStateDir, type RuntimeConfig } from '../../config/loader.js';
import type { PhaseResult } from '../../agents/types.js';
import type { IssueDetail, PullRequestInfo, PlatformProvider } from '../../platform/provider.js';
import type { WorktreeInfo } from '../../git/worktree.js';
import { CheckpointManager } from '../checkpoint.js';
import { IssueProgressWriter } from '../progress.js';
import { PHASE_MANIFEST } from './phase-registry.js';
import { type PhaseExecutor, type PhaseContext } from './phase-executor.js';
import { NotificationManager } from '../../notifications/index.js';
import { AgentLauncher } from '../agent-launcher.js';
import { ContextBuilder } from '../../agents/context-builder.js';
import { ResultParser } from '../../agents/result-parser.js';
import { CommitManager } from '../../git/commit.js';
import { TokenTracker, RetryExecutor } from '@cadre-dev/framework/runtime';
import { Logger } from '@cadre-dev/framework/core';
import { IssueNotifier } from '../issue/issue-notifier.js';
import { IssueBudgetGuard, BudgetExceededError } from '../issue/issue-budget-guard.js';
import { FlowRunner } from '@cadre-dev/framework/flow';
import type { FlowLifecycleHooks } from '@cadre-dev/framework/flow';
import { buildIssueFlow, PipelineHaltError, type IssueFlowContext } from './issue-flow.js';

export { BudgetExceededError } from '../issue/issue-budget-guard.js';

export interface IssueResult {
  issueNumber: number;
  issueTitle: string;
  success: boolean;
  codeComplete: boolean;
  phases: PhaseResult[];
  pr?: PullRequestInfo;
  totalDuration: number;
  tokenUsage: number | null;
  error?: string;
  budgetExceeded?: boolean;
}

/**
 * Runs the 5-phase pipeline for a single issue within its worktree.
 *
 * Delegates flow graph construction to {@link buildIssueFlow} and executes it
 * via `FlowRunner`, with lifecycle hooks handling cross-cutting progress and
 * notification updates.
 */
export class IssueOrchestrator {
  private readonly progressDir: string;
  private readonly commitManager: CommitManager;
  private readonly contextBuilder: ContextBuilder;
  private readonly resultParser: ResultParser;
  private readonly retryExecutor: RetryExecutor;
  private readonly progressWriter: IssueProgressWriter;
  private readonly tokenTracker: TokenTracker;
  private readonly notificationManager: NotificationManager;
  private readonly executors: ReadonlyMap<number, PhaseExecutor>;
  private ctx!: PhaseContext;
  private readonly phases: PhaseResult[] = [];
  private createdPR: PullRequestInfo | undefined;

  constructor(
    private readonly config: RuntimeConfig,
    private readonly issue: IssueDetail,
    private readonly worktree: WorktreeInfo,
    private readonly checkpoint: CheckpointManager,
    private readonly launcher: AgentLauncher,
    private readonly platform: PlatformProvider,
    private readonly logger: Logger,
    notificationManager?: NotificationManager,
    private readonly resyncAgentFiles?: () => Promise<void>,
  ) {
    this.progressDir = issueStateDir(config.stateDir, issue.number);
    this.commitManager = new CommitManager(
      worktree.path,
      config.commits,
      logger,
      worktree.syncedAgentFiles,
    );
    this.contextBuilder = new ContextBuilder(config, logger);
    this.resultParser = new ResultParser();
    this.retryExecutor = new RetryExecutor(logger);
    this.progressWriter = new IssueProgressWriter(
      this.progressDir,
      String(issue.number),
      issue.title,
      logger,
    );
    this.tokenTracker = new TokenTracker();

    this.notificationManager = new NotificationManager();
    const notifier = new IssueNotifier(config, platform, logger);
    this.notificationManager.addProvider(notifier);
    if (notificationManager) {
      this.notificationManager.addProvider({
        notify: (event) => notificationManager.dispatch(event),
      });
    }

    this.executors = new Map(
      PHASE_MANIFEST.map((entry) => [entry.id, entry.executorFactory()]),
    );
  }

  /**
   * Run the full 5-phase pipeline (or phases 1–2 in dry-run mode).
   */
  async run(): Promise<IssueResult> {
    const startTime = Date.now();
    const resumePoint = this.checkpoint.getResumePoint();

    const budgetGuard = new IssueBudgetGuard(
      this.tokenTracker,
      this.notificationManager,
      this.checkpoint,
      this.issue.number,
      this.config.options.tokenBudget,
    );

    this.ctx = {
      issue: this.issue,
      worktree: this.worktree,
      config: this.config,
      platform: this.platform,
      services: {
        launcher: this.launcher,
        retryExecutor: this.retryExecutor,
        tokenTracker: this.tokenTracker,
        contextBuilder: this.contextBuilder,
        resultParser: this.resultParser,
        logger: this.logger,
      },
      io: {
        progressDir: this.progressDir,
        progressWriter: this.progressWriter,
        checkpoint: this.checkpoint,
        commitManager: this.commitManager,
      },
      callbacks: {
        recordTokens: (agent, tokens) => budgetGuard.recordTokens(agent, tokens),
        checkBudget: () => budgetGuard.checkBudget(),
        updateProgress: () => this.updateProgress(),
        setPR: (pr) => { this.createdPR = pr; },
        resyncAgentFiles: this.resyncAgentFiles,
        resetPhases: (phaseIds) => this.checkpoint.resetPhases(phaseIds),
      },
    };

    this.logger.info(`Starting pipeline for issue #${this.issue.number}: ${this.issue.title}`, {
      workItemId: String(this.issue.number),
      data: { resumeFrom: resumePoint },
    });

    await this.progressWriter.appendEvent(`Pipeline started (resume from phase ${resumePoint.phase})`);
    await this.dispatchNotification({
      type: 'issue-started',
      workItemId: String(this.issue.number),
      issueTitle: this.issue.title,
      worktreePath: this.worktree.path,
    });

    const lifecycleHooks: FlowLifecycleHooks<IssueFlowContext> = {
      onNodeComplete: async (nodeId) => {
        if (!nodeId.startsWith('phase-')) return;
        const last = this.phases[this.phases.length - 1] as PhaseResult & { skipped?: boolean };
        if (!last || last.skipped || last.duration === 0) return;
        await this.updateProgress();
        await this.dispatchNotification({
          type: 'phase-completed',
          workItemId: String(this.issue.number),
          phase: last.phase,
          phaseName: last.phaseName,
          duration: last.duration,
        });
      },
    };

    const flow = buildIssueFlow({
      config: this.config,
      issue: this.issue,
      worktree: this.worktree,
      progressDir: this.progressDir,
      checkpoint: this.checkpoint,
      progressWriter: this.progressWriter,
      notificationManager: this.notificationManager,
      commitManager: this.commitManager,
      logger: this.logger,
      phaseCtx: this.ctx,
      executors: this.executors,
      phases: this.phases,
      executePhase: (executor) => this.executePhase(executor),
      resyncAgentFiles: this.resyncAgentFiles,
    });

    try {
      await new FlowRunner<IssueFlowContext>().run(
        flow,
        { gatesPassed: {}, gateAttempts: {} },
        { hooks: lifecycleHooks },
      );
    } catch (err) {
      if (this.isBudgetExceededError(err)) {
        const cpState = this.checkpoint.getState();
        cpState.budgetExceeded = true;
        await this.checkpoint.flush();
        await this.progressWriter.appendEvent('Pipeline aborted: token budget exceeded');
        await this.dispatchNotification({
          type: 'issue-failed',
          workItemId: String(this.issue.number),
          issueTitle: this.issue.title,
          error: 'Per-issue token budget exceeded',
          phase: cpState.currentPhase,
        });
        return this.buildResult(false, 'Per-issue token budget exceeded', startTime, true);
      }

      const haltError = this.getPipelineHaltError(err);
      const message = haltError?.message ?? (err instanceof Error ? err.message : String(err));
      await this.dispatchNotification({
        type: 'issue-failed',
        workItemId: String(this.issue.number),
        issueTitle: this.issue.title,
        error: message,
        phase: haltError?.phaseId ?? this.checkpoint.getState().currentPhase,
        phaseName: haltError?.phaseName,
      });
      return this.buildResult(false, message, startTime);
    }

    await this.progressWriter.appendEvent('Pipeline completed successfully');
    const successResult = this.buildResult(true, undefined, startTime);
    await this.dispatchNotification({
      type: 'issue-completed',
      workItemId: String(this.issue.number),
      issueTitle: this.issue.title,
      success: successResult.success,
      duration: successResult.totalDuration,
      tokenUsage: successResult.tokenUsage ?? 0,
    });
    return successResult;
  }

  // ── Error Helpers ──

  private isBudgetExceededError(error: unknown): boolean {
    if (error instanceof BudgetExceededError) return true;
    if (!error || typeof error !== 'object') return false;
    return (error as { cause?: unknown }).cause instanceof BudgetExceededError;
  }

  private getPipelineHaltError(error: unknown): PipelineHaltError | undefined {
    if (error instanceof PipelineHaltError) return error;
    if (!error || typeof error !== 'object') return undefined;
    const cause = (error as { cause?: unknown }).cause;
    return cause instanceof PipelineHaltError ? cause : undefined;
  }

  // ── Phase Execution ──

  /**
   * Execute a single phase.  Thin adapter that delegates to the phase
   * executor and captures timing / error information.
   */
  private async executePhase(executor: PhaseExecutor): Promise<PhaseResult> {
    const phaseStart = Date.now();
    await this.checkpoint.startPhase(executor.id);
    await this.progressWriter.appendEvent(`Phase ${executor.id} started: ${executor.name}`);

    this.logger.info(`Phase ${executor.id}: ${executor.name}`, {
      workItemId: String(this.issue.number),
      phase: executor.id,
    });

    try {
      const outputPath = await executor.execute(this.ctx);
      const duration = Date.now() - phaseStart;
      await this.progressWriter.appendEvent(`Phase ${executor.id} completed in ${duration}ms`);

      return {
        phase: executor.id,
        phaseName: executor.name,
        success: true,
        duration,
        tokenUsage: this.tokenTracker.getTotal(),
        outputPath,
      };
    } catch (err) {
      if (err instanceof BudgetExceededError) throw err;
      const duration = Date.now() - phaseStart;
      const error = String(err);
      await this.progressWriter.appendEvent(`Phase ${executor.id} failed: ${error}`);

      return {
        phase: executor.id,
        phaseName: executor.name,
        success: false,
        duration,
        tokenUsage: this.tokenTracker.getTotal(),
        error,
      };
    }
  }

  // ── Helpers ──

  /** Fire-and-forget notification dispatch. */
  private async dispatchNotification(event: Record<string, unknown>): Promise<void> {
    await this.notificationManager.dispatch(event as unknown as Parameters<NotificationManager['dispatch']>[0]);
  }

  private async updateProgress(): Promise<void> {
    const cpState = this.checkpoint.getState();
    const taskStatuses: Array<{ id: string; name: string; status: string }> = cpState.completedTasks.map((id) => ({
      id,
      name: id,
      status: 'completed',
    }));
    for (const id of cpState.blockedTasks) {
      taskStatuses.push({ id, name: id, status: 'blocked' });
    }
    await this.progressWriter.write(
      this.phases,
      cpState.currentPhase,
      taskStatuses,
      this.tokenTracker.getTotal(),
    );
  }

  private buildResult(success: boolean, error?: string, startTime?: number, budgetExceeded?: boolean): IssueResult {
    return {
      issueNumber: this.issue.number,
      issueTitle: this.issue.title,
      success,
      codeComplete: this.phases.some((p) => p.phase === 4 && p.success),
      phases: this.phases,
      pr: this.createdPR,
      totalDuration: startTime ? Date.now() - startTime : 0,
      tokenUsage: this.tokenTracker.getTotal(),
      error,
      budgetExceeded,
    };
  }
}