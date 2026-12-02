import { describe, it, expect, vi, beforeEach } from 'vitest';
import { FlowRunner } from '@cadre-dev/framework/flow';
import {
  buildIssueFlow,
  PipelineHaltError,
  type IssueFlowContext,
  type IssueFlowDeps,
} from '../src/core/pipeline/issue-flow.js';
import type { PhaseManifestEntry } from '../src/core/pipeline/phase-registry.js';
import type { PhaseContext, PhaseExecutor } from '../src/core/pipeline/phase-executor.js';
import type { PhaseResult, GateResult } from '../src/agents/types.js';
import { makeRuntimeConfig } from './helpers/make-runtime-config.js';
import { makeMockIssue } from './helpers/make-mock-issue.js';
import { makeMockWorktree } from './helpers/make-mock-worktree.js';
import { makeMockLogger } from './helpers/make-mock-logger.js';

const { mockAmbiguityValidate } = vi.hoisted(() => ({
  mockAmbiguityValidate: vi.fn(),
}));

vi.mock('../src/core/pipeline/phase-gate.js', () => ({
  AnalysisAmbiguityGate: vi.fn().mockImplementation(function () {
    return { validate: mockAmbiguityValidate };
  }),
  AnalysisToPlanningGate: vi.fn(),
  PlanningToImplementationGate: vi.fn(),
  ImplementationToIntegrationGate: vi.fn(),
  IntegrationToPRGate: vi.fn(),
}));

function makeStatefulCheckpoint(initialCompleted: number[] = []) {
  const completed = new Set<number>(initialCompleted);
  return {
    isPhaseCompleted: vi.fn((pid: number) => completed.has(pid)),
    completePhase: vi.fn(async (pid: number) => {
      completed.add(pid);
    }),
    recordGateResult: vi.fn().mockResolvedValue(undefined),
    resetPhases: vi.fn(async (ids: number[]) => {
      for (const id of ids) completed.delete(id);
    }),
  } as any;
}

function makeDeps(overrides: Partial<IssueFlowDeps> = {}): IssueFlowDeps {
  const phases: PhaseResult[] = [];
  const config = makeRuntimeConfig({
    commits: { conventional: true, sign: false, commitPerPhase: false, squashBeforePR: false },
    options: {
      maxParallelIssues: 1,
      maxParallelAgents: 1,
      maxRetriesPerTask: 1,
      dryRun: false,
      resume: false,
      invocationDelayMs: 0,
      buildVerification: false,
      testVerification: false,
      ambiguityThreshold: 5,
      haltOnAmbiguity: false,
      maxGateRetries: 1,
    } as any,
  });

  const manifest: PhaseManifestEntry<PhaseContext>[] = [1, 2, 3, 4, 5].map((id) => ({
    id,
    name: `Phase ${id}`,
    executorFactory: () => ({ id, name: `Phase ${id}`, execute: vi.fn().mockResolvedValue(`/out/${id}.md`) }),
    gate: id < 5
      ? { validate: vi.fn().mockResolvedValue({ status: 'pass', errors: [], warnings: [] } satisfies GateResult) }
      : null,
    critical: true,
    commitType: 'chore',
    commitMessage: `phase ${id} for #{issueNumber}`,
    includeInReviewResponse: id >= 3,
  }));

  const executors = new Map<number, PhaseExecutor>(
    manifest.map((e) => [e.id, e.executorFactory()]),
  );

  return {
    config,
    issue: makeMockIssue(),
    worktree: makeMockWorktree(),
    progressDir: '/tmp/state/issues/42',
    checkpoint: makeStatefulCheckpoint(),
    progressWriter: { appendEvent: vi.fn().mockResolvedValue(undefined), write: vi.fn() } as any,
    notificationManager: { dispatch: vi.fn().mockResolvedValue(undefined) } as any,
    commitManager: {
      isClean: vi.fn().mockResolvedValue(true),
      commit: vi.fn().mockResolvedValue(undefined),
      stripCadreFiles: vi.fn().mockResolvedValue(undefined),
    } as any,
    logger: makeMockLogger(),
    phaseCtx: {} as PhaseContext,
    executors,
    phases,
    executePhase: vi.fn(async (executor: PhaseExecutor) => ({
      phase: executor.id,
      phaseName: executor.name,
      success: true,
      duration: 50,
      tokenUsage: 10,
      outputPath: `/out/${executor.id}.md`,
    })),
    manifest,
    ...overrides,
  };
}

describe('buildIssueFlow', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockAmbiguityValidate.mockResolvedValue({ status: 'pass', errors: [], warnings: [] });
  });

  it('runs all 5 phases in order and records gate results for phases 1–4', async () => {
    const deps = makeDeps();
    const flow = buildIssueFlow(deps);

    await new FlowRunner<IssueFlowContext>().run(flow, { gatesPassed: {}, gateAttempts: {} });

    expect(deps.phases.map((p) => p.phase)).toEqual([1, 2, 3, 4, 5]);
    expect(deps.checkpoint.recordGateResult).toHaveBeenCalledTimes(4);
    expect(deps.progressWriter.appendEvent).toHaveBeenCalledWith('Gate phase 1: passed');
  });

  it('omits phases 3–5 when dryRun is true', async () => {
    const base = makeDeps();
    const deps = makeDeps({
      config: { ...base.config, options: { ...base.config.options, dryRun: true } },
    });

    const flow = buildIssueFlow(deps);
    await new FlowRunner<IssueFlowContext>().run(flow, { gatesPassed: {}, gateAttempts: {} });

    expect(deps.phases.map((p) => p.phase)).toEqual([1, 2]);
  });

  it('merges AnalysisAmbiguityGate warnings and errors into phase 1 gate result', async () => {
    const deps = makeDeps();
    (deps.manifest![0].gate!.validate as ReturnType<typeof vi.fn>).mockResolvedValue({
      status: 'warn',
      errors: [],
      warnings: ['gate-warning'],
    });
    mockAmbiguityValidate.mockResolvedValue({
      status: 'warn',
      errors: [],
      warnings: ['ambiguity-warning'],
    });

    const flow = buildIssueFlow(deps);
    await new FlowRunner<IssueFlowContext>().run(flow, { gatesPassed: {}, gateAttempts: {} });

    expect(deps.checkpoint.recordGateResult).toHaveBeenCalledWith(1, {
      status: 'warn',
      errors: [],
      warnings: ['gate-warning', 'ambiguity-warning'],
    });
    expect(deps.phases[0].gateResult?.warnings).toEqual(['gate-warning', 'ambiguity-warning']);
    expect(deps.progressWriter.appendEvent).toHaveBeenCalledWith(
      'Gate phase 1: passed with 2 warning(s)',
    );
  });

  it('retries a gated phase on gate failure even with a stateful checkpoint that records completePhase', async () => {
    const deps = makeDeps();
    (deps.manifest![0].gate!.validate as ReturnType<typeof vi.fn>)
      .mockResolvedValueOnce({ status: 'fail', errors: ['bad analysis'], warnings: [] })
      .mockResolvedValueOnce({ status: 'pass', errors: [], warnings: [] });

    const flow = buildIssueFlow(deps);
    await new FlowRunner<IssueFlowContext>().run(flow, { gatesPassed: {}, gateAttempts: {} });

    const phase1Calls = (deps.executePhase as ReturnType<typeof vi.fn>).mock.calls.filter(
      ([exec]) => exec.id === 1,
    );
    expect(phase1Calls).toHaveLength(2);
    expect(deps.progressWriter.appendEvent).toHaveBeenCalledWith(
      'Gate phase 1 failed: bad analysis',
    );
  });

  it('throws PipelineHaltError when gate still fails after maxGateRetries', async () => {
    const deps = makeDeps();
    (deps.manifest![0].gate!.validate as ReturnType<typeof vi.fn>).mockResolvedValue({
      status: 'fail',
      errors: ['persistent failure'],
      warnings: [],
    });

    const flow = buildIssueFlow(deps);
    await expect(
      new FlowRunner<IssueFlowContext>().run(flow, { gatesPassed: {}, gateAttempts: {} }),
    ).rejects.toMatchObject({
      cause: expect.any(PipelineHaltError),
    });
  });

  it('re-runs a completed phase when executor.validatePriorCompletion returns false', async () => {
    const checkpoint = makeStatefulCheckpoint([1, 2, 3, 4, 5]);
    const deps = makeDeps({ checkpoint });
    const exec5 = deps.executors.get(5)!;
    exec5.validatePriorCompletion = vi.fn().mockResolvedValue(false);

    const flow = buildIssueFlow(deps);
    await new FlowRunner<IssueFlowContext>().run(flow, { gatesPassed: {}, gateAttempts: {} });

    const executedIds = (deps.executePhase as ReturnType<typeof vi.fn>).mock.calls.map(([e]) => e.id);
    expect(executedIds).toEqual([5]);
  });

  it('invokes stripCadreFiles before phase 4 commit and resyncAgentFiles after phase 4 finalize', async () => {
    const callOrder: string[] = [];
    const base = makeDeps();
    const deps = makeDeps({
      config: { ...base.config, commits: { ...base.config.commits, commitPerPhase: true } },
      checkpoint: makeStatefulCheckpoint([1, 2, 3, 5]),
      commitManager: {
        isClean: vi.fn().mockResolvedValue(false),
        stripCadreFiles: vi.fn(async () => { callOrder.push('strip'); }),
        commit: vi.fn(async () => { callOrder.push('commit'); }),
      } as any,
      resyncAgentFiles: vi.fn(async () => { callOrder.push('resync'); }),
    });

    const flow = buildIssueFlow(deps);
    await new FlowRunner<IssueFlowContext>().run(flow, { gatesPassed: {}, gateAttempts: {} });

    expect(callOrder).toEqual(['strip', 'commit', 'resync']);
  });
});
