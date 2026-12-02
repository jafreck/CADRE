/**
 * Phase executor types for CADRE's per-issue pipeline.
 */

import type { RuntimeConfig } from '../../config/loader.js';
import type { IssueDetail, PlatformProvider, PullRequestInfo } from '../../platform/provider.js';
import type { WorktreeInfo } from '../../git/worktree.js';
import type { CheckpointManager } from '../checkpoint.js';
import type { IssueProgressWriter } from '../progress.js';
import type { AgentLauncher } from '../agent-launcher.js';
import type { ContextBuilder } from '../../agents/context-builder.js';
import type { ResultParser } from '../../agents/result-parser.js';
import type { CommitManager } from '../../git/commit.js';
import type { RetryExecutor, TokenTracker } from '@cadre-dev/framework/runtime';
import type { Logger } from '@cadre-dev/framework/core';
import type { TokenUsageDetail } from '../../agents/types.js';

/** Cross-cutting services used by every phase. */
export type PhaseServices = {
  launcher: AgentLauncher;
  retryExecutor: RetryExecutor;
  tokenTracker: TokenTracker;
  contextBuilder: ContextBuilder;
  resultParser: ResultParser;
  logger: Logger;
};

/** I/O and persistence dependencies. */
export type PhaseIO = {
  progressDir: string;
  progressWriter: IssueProgressWriter;
  checkpoint: CheckpointManager;
  commitManager: CommitManager;
};

/** Callbacks injected by the orchestrator. */
export type PhaseCallbacks = {
  recordTokens: (agent: string, tokens: TokenUsageDetail | number | null) => void;
  checkBudget: () => void;
  updateProgress: () => Promise<void>;
  setPR?: (pr: PullRequestInfo) => void;
  /** Re-create agent symlinks in the worktree after artifact cleanup removes them. */
  resyncAgentFiles?: () => Promise<void>;
  /**
   * Remove the given phase IDs from the per-issue checkpoint so they will be
   * re-executed on the next run.  Allows phase executors (e.g. PR composition)
   * to request checkpoint invalidation without depending on CheckpointManager
   * directly.
   */
  resetPhases?: (phaseIds: number[]) => Promise<void>;
};

/**
 * All dependencies and shared state needed by a phase during execution.
 */
export type PhaseContext = {
  issue: IssueDetail;
  worktree: WorktreeInfo;
  config: RuntimeConfig;
  platform: PlatformProvider;
  services: PhaseServices;
  io: PhaseIO;
  callbacks: PhaseCallbacks;
};

/**
 * Contract for a single phase in the CADRE pipeline.
 */
export interface PhaseExecutor<TContext = PhaseContext> {
  /** Pipeline phase number (1-based). */
  id: number;
  /** Human-readable phase name. */
  name: string;
  /** Execute the phase and return the path to the primary output file. */
  execute(ctx: TContext): Promise<string>;
  /**
   * Optional: validate that a previously-completed run of this phase is still
   * valid.  Return `true` if the prior result is still good and the phase can
   * be skipped; return `false` to force re-execution.
   *
   * When not implemented, completed phases are always skipped on resume.
   */
  validatePriorCompletion?(ctx: TContext): Promise<boolean>;
}
