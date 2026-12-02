/**
 * Flow-first per-issue pipeline builder.
 *
 * Builds the declarative FlowDefinition for a single issue directly from
 * PHASE_MANIFEST, combining resume skip checks, gate validation & retries,
 * phase-1 ambiguity checks, and per-phase finalize/commit hooks without
 * extra coordinator or closure-factory layers.
 */

import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import type { PhaseResult } from '../../agents/types.js';
import type { RuntimeConfig } from '../../config/loader.js';
import type { IssueDetail } from '../../platform/provider.js';
import type { WorktreeInfo } from '../../git/worktree.js';
import type { CheckpointManager } from '../checkpoint.js';
import type { IssueProgressWriter } from '../progress.js';
import type { NotificationManager } from '../../notifications/index.js';
import type { CommitManager } from '../../git/commit.js';
import type { Logger } from '@cadre-dev/framework/core';
import { extractCadreJson } from '@cadre-dev/framework/runtime';
import { defineFlow, step, gate, sequence, gatedStep } from '@cadre-dev/framework/flow';
import type { FlowDefinition, FlowNode } from '@cadre-dev/framework/flow';
import type { PhaseExecutor, PhaseContext } from './phase-executor.js';
import { AnalysisAmbiguityGate, type GateContext } from './phase-gate.js';
import { PHASE_MANIFEST, type PhaseManifestEntry } from './phase-registry.js';

export interface IssueFlowContext {
  gatesPassed: Record<number, boolean>;
  gateAttempts: Record<number, number>;
}

export class PipelineHaltError extends Error {
  constructor(
    message: string,
    readonly phaseId?: number,
    readonly phaseName?: string,
  ) {
    super(message);
    this.name = 'PipelineHaltError';
  }
}

export interface IssueFlowDeps {
  config: RuntimeConfig;
  issue: IssueDetail;
  worktree: WorktreeInfo;
  progressDir: string;
  checkpoint: CheckpointManager;
  progressWriter: IssueProgressWriter;
  notificationManager: NotificationManager;
  commitManager: CommitManager;
  logger: Logger;
  phaseCtx: PhaseContext;
  executors: ReadonlyMap<number, PhaseExecutor>;
  phases: PhaseResult[];
  executePhase: (executor: PhaseExecutor) => Promise<PhaseResult>;
  resyncAgentFiles?: () => Promise<void>;
  manifest?: readonly PhaseManifestEntry<PhaseContext>[];
}

/**
 * Build the per-issue FlowDefinition:
 *
 *   phase-1  Analysis & Scouting       gatedStep → ambiguity-check → finalize
 *   phase-2  Planning                  gatedStep → finalize
 *   phase-3  Implementation            gatedStep → finalize
 *   phase-4  Integration Verification  gatedStep → finalize (strip + resync)
 *   phase-5  PR Composition            step      → finalize
 *
 * Dry-run mode stops after phase 2.
 */
export function buildIssueFlow(deps: IssueFlowDeps): FlowDefinition<IssueFlowContext> {
  const manifest = deps.manifest ?? PHASE_MANIFEST;
  const maxGateRetries = deps.config.options.maxGateRetries ?? 1;
  const activeEntries = manifest.filter(
    (entry) => !(deps.config.options.dryRun && entry.id > 2),
  );

  const phaseNodes: FlowNode<IssueFlowContext>[] = [];

  for (const entry of activeEntries) {
    const executor = deps.executors.get(entry.id);
    if (!executor) continue;

    const children: FlowNode<IssueFlowContext>[] = [
      entry.gate
        ? buildGatedPhaseNode(entry, executor, deps, maxGateRetries)
        : buildUngatedPhaseNode(entry, executor, deps),
    ];

    if (entry.id === 1) {
      children.push(buildAmbiguityCheckNode(deps));
    }

    children.push(
      step<IssueFlowContext>({
        id: 'finalize',
        name: 'Commit & cleanup',
        run: () => finalizePhase(entry, deps),
      }),
    );

    const prevId = phaseNodes.at(-1)?.id;
    phaseNodes.push(
      sequence<IssueFlowContext>(
        {
          id: `phase-${entry.id}`,
          name: entry.name,
          ...(prevId ? { dependsOn: [prevId] } : {}),
        },
        children,
      ),
    );
  }

  return defineFlow<IssueFlowContext>(
    `cadre-issue-${deps.issue.number}`,
    phaseNodes,
    'Cadre issue execution pipeline',
  );
}

// ── Phase node builders ──────────────────────────────────────────────────────

function buildGatedPhaseNode(
  entry: PhaseManifestEntry<PhaseContext>,
  executor: PhaseExecutor,
  deps: IssueFlowDeps,
  maxGateRetries: number,
): FlowNode<IssueFlowContext> {
  const pid = executor.id;

  return gatedStep<IssueFlowContext>({
    id: 'execute',
    name: entry.name,
    maxRetries: maxGateRetries,

    shouldExecute: async (ctx) => {
      if (ctx.context.gatesPassed[pid]) return false;
      // Only skip via checkpoint before the initial attempt; gate retries must re-run.
      if ((ctx.context.gateAttempts[pid] ?? 0) === 0 && await shouldSkipPhase(executor, deps)) {
        ctx.context.gatesPassed[pid] = true;
        return false;
      }
      return true;
    },

    onSkip: async () => {
      recordSkippedPhase(executor, deps);
      return { skipped: true, phaseId: pid };
    },

    run: async (ctx) => {
      const isRetry = (ctx.context.gateAttempts[pid] ?? 0) > 0;
      const result = await deps.executePhase(executor);

      if (isRetry) {
        deps.phases[deps.phases.length - 1] = result;
      } else {
        deps.phases.push(result);
      }

      if (!result.success) {
        if (isRetry) {
          await deps.progressWriter.appendEvent(`Pipeline aborted: phase ${pid} retry failed`);
        }
        abortIfCritical(entry, executor, result, isRetry, deps);
        ctx.context.gatesPassed[pid] = true;
      } else {
        await deps.checkpoint.completePhase(pid, result.outputPath ?? '');
      }

      return result;
    },

    evaluate: async (ctx) => {
      if (ctx.context.gatesPassed[pid]) return true;

      const status = await runPhaseGate(entry, deps);
      if (status !== 'fail') {
        ctx.context.gatesPassed[pid] = true;
        return true;
      }

      const attempt = (ctx.context.gateAttempts[pid] ?? 0) + 1;
      ctx.context.gateAttempts[pid] = attempt;

      if (attempt > maxGateRetries) {
        deps.logger.error(
          `Gate still failing for phase ${pid} after ${maxGateRetries} retries; aborting`,
          { workItemId: String(deps.issue.number), phase: pid },
        );
        await deps.progressWriter.appendEvent(
          `Pipeline aborted: gate still failing for phase ${pid} after ${maxGateRetries} retries`,
        );
        throw new PipelineHaltError(
          `Gate validation failed for phase ${pid} after retry`,
          pid,
          executor.name,
        );
      }

      deps.logger.warn(
        `Gate failed for phase ${pid} (attempt ${attempt}/${maxGateRetries}); retrying`,
        { workItemId: String(deps.issue.number), phase: pid },
      );
      await deps.progressWriter.appendEvent(
        `Phase ${pid} gate failed; retrying phase (attempt ${attempt}/${maxGateRetries})`,
      );
      return true;
    },
  });
}

function buildUngatedPhaseNode(
  entry: PhaseManifestEntry<PhaseContext>,
  executor: PhaseExecutor,
  deps: IssueFlowDeps,
): FlowNode<IssueFlowContext> {
  return step<IssueFlowContext>({
    id: 'execute',
    name: entry.name,
    run: async () => {
      if (await shouldSkipPhase(executor, deps)) {
        return recordSkippedPhase(executor, deps);
      }

      const result = await deps.executePhase(executor);
      deps.phases.push(result);

      if (!result.success) {
        abortIfCritical(entry, executor, result, false, deps);
      } else {
        await deps.checkpoint.completePhase(executor.id, result.outputPath ?? '');
      }

      return result;
    },
  });
}

function buildAmbiguityCheckNode(deps: IssueFlowDeps): FlowNode<IssueFlowContext> {
  return gate<IssueFlowContext>({
    id: 'ambiguity-check',
    name: 'Check for ambiguities',
    evaluate: async () => {
      const lastPhase = deps.phases[deps.phases.length - 1] as (PhaseResult & { skipped?: boolean }) | undefined;
      if (lastPhase?.skipped) return true;

      const ambiguities = await readAmbiguities(deps.progressDir, deps.issue.number, deps.logger);
      for (const ambiguity of ambiguities) {
        deps.logger.warn(`Ambiguity in issue #${deps.issue.number}: ${ambiguity}`, {
          workItemId: String(deps.issue.number),
        });
      }
      if (ambiguities.length > 0) {
        await deps.notificationManager.dispatch({
          type: 'ambiguity-detected',
          workItemId: String(deps.issue.number),
          ambiguities,
        });
      }
      if (
        deps.config.options.haltOnAmbiguity
        && ambiguities.length > deps.config.options.ambiguityThreshold
      ) {
        const msg = `Analysis identified ${ambiguities.length} ambiguities (threshold: ${deps.config.options.ambiguityThreshold})`;
        await deps.progressWriter.appendEvent(`Pipeline halted: ${msg}`);
        throw new PipelineHaltError(msg, 1, 'Analysis & Scouting');
      }
      return true;
    },
  });
}

// ── Phase execution & gate helpers ───────────────────────────────────────────

async function shouldSkipPhase(executor: PhaseExecutor, deps: IssueFlowDeps): Promise<boolean> {
  if (!deps.checkpoint.isPhaseCompleted(executor.id)) return false;
  if (executor.validatePriorCompletion) {
    return executor.validatePriorCompletion(deps.phaseCtx);
  }
  return true;
}

function recordSkippedPhase(
  executor: PhaseExecutor,
  deps: IssueFlowDeps,
): PhaseResult & { skipped: boolean } {
  deps.logger.info(`Skipping completed phase ${executor.id}: ${executor.name}`, {
    workItemId: String(deps.issue.number),
    phase: executor.id,
  });
  const skipped: PhaseResult & { skipped: boolean } = {
    phase: executor.id,
    phaseName: executor.name,
    success: true,
    duration: 0,
    tokenUsage: 0,
    skipped: true,
  };
  deps.phases.push(skipped);
  return skipped;
}

function abortIfCritical(
  entry: PhaseManifestEntry<PhaseContext>,
  executor: PhaseExecutor,
  result: PhaseResult,
  isRetry: boolean,
  deps: IssueFlowDeps,
): void {
  if (entry.critical) {
    deps.logger.error(`Critical phase ${executor.id} failed, aborting pipeline`, {
      workItemId: String(deps.issue.number),
      phase: executor.id,
    });
    throw new PipelineHaltError(
      result.error ?? `Phase ${executor.id} ${isRetry ? 'retry ' : ''}failed`,
      executor.id,
      executor.name,
    );
  }
}

async function runPhaseGate(
  entry: PhaseManifestEntry<PhaseContext>,
  deps: IssueFlowDeps,
): Promise<'pass' | 'warn' | 'fail'> {
  if (!entry.gate) return 'pass';

  const context: GateContext = {
    artifactsDir: deps.progressDir,
    workspacePath: deps.worktree.path,
    baselineRef: deps.worktree.baseCommit,
  };

  let result = await entry.gate.validate(context);

  if (entry.id === 1) {
    const ambiguityGate = new AnalysisAmbiguityGate({
      ambiguityThreshold: deps.config.options.ambiguityThreshold,
      haltOnAmbiguity: deps.config.options.haltOnAmbiguity,
    });
    const ambiguityResult = await ambiguityGate.validate(context);
    const errors = [...result.errors, ...ambiguityResult.errors];
    const warnings = [...result.warnings, ...ambiguityResult.warnings];
    const status = errors.length > 0 ? 'fail' : warnings.length > 0 ? 'warn' : 'pass';
    result = { status, errors, warnings };
  }

  await deps.checkpoint.recordGateResult(entry.id, result);

  if (deps.phases.length > 0) {
    deps.phases[deps.phases.length - 1] = {
      ...deps.phases[deps.phases.length - 1],
      gateResult: result,
    };
  }

  if (result.status === 'warn') {
    for (const w of result.warnings) {
      deps.logger.warn(`Gate phase ${entry.id}: ${w}`, {
        workItemId: String(deps.issue.number),
        phase: entry.id,
      });
    }
    await deps.progressWriter.appendEvent(
      `Gate phase ${entry.id}: passed with ${result.warnings.length} warning(s)`,
    );
  } else if (result.status === 'fail') {
    for (const e of result.errors) {
      deps.logger.error(`Gate phase ${entry.id}: ${e}`, {
        workItemId: String(deps.issue.number),
        phase: entry.id,
      });
    }
    await deps.progressWriter.appendEvent(`Gate phase ${entry.id} failed: ${result.errors.join('; ')}`);
  } else {
    await deps.progressWriter.appendEvent(`Gate phase ${entry.id}: passed`);
  }

  return result.status;
}

async function readAmbiguities(
  progressDir: string,
  issueNumber: number,
  logger: Logger,
): Promise<string[]> {
  const analysisPath = join(progressDir, 'analysis.md');
  let content: string;
  try {
    content = await readFile(analysisPath, 'utf-8');
  } catch {
    return [];
  }

  const data = extractCadreJson(content) as Record<string, unknown> | null;
  if (data === null) {
    logger.warn(
      `analysis.md for issue #${issueNumber} has no cadre-json block; ambiguities will not be reported`,
      { workItemId: String(issueNumber) },
    );
    return [];
  }

  const ambiguities = data['ambiguities'];
  if (Array.isArray(ambiguities)) {
    return ambiguities.filter((a): a is string => typeof a === 'string');
  }
  return [];
}

async function finalizePhase(
  entry: PhaseManifestEntry<PhaseContext>,
  deps: IssueFlowDeps,
): Promise<{ finalized: boolean }> {
  const lastPhase = deps.phases[deps.phases.length - 1] as (PhaseResult & { skipped?: boolean }) | undefined;
  if (lastPhase?.skipped) {
    return { finalized: false };
  }

  if (entry.id === 4) {
    await deps.commitManager.stripCadreFiles(deps.worktree.baseCommit);
  }

  if (deps.config.commits.commitPerPhase) {
    try {
      const isClean = await deps.commitManager.isClean();
      if (!isClean) {
        const type = entry.commitType ?? 'chore';
        const message = (entry.commitMessage ?? `phase ${entry.id} complete`)
          .replace('{issueNumber}', String(deps.issue.number));
        await deps.commitManager.commit(message, deps.issue.number, type);
      }
    } catch (err) {
      deps.logger.warn(`Failed to commit after phase ${entry.id}: ${err}`, {
        workItemId: String(deps.issue.number),
      });
    }
  }

  if (entry.id === 4 && deps.resyncAgentFiles) {
    await deps.resyncAgentFiles();
  }

  return { finalized: true };
}
