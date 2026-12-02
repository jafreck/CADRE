import { describe, it, expect, vi, beforeEach } from 'vitest';
import { IssueOrchestrator } from '../src/core/pipeline/issue-orchestrator.js';
import { makeRuntimeConfig } from './helpers/make-runtime-config.js';
import { makeMockCheckpoint } from './helpers/make-mock-checkpoint.js';
import { makeMockIssue } from './helpers/make-mock-issue.js';
import { makeMockWorktree } from './helpers/make-mock-worktree.js';
import { makeMockLogger } from './helpers/make-mock-logger.js';
import type { AgentLauncher } from '../src/core/agent-launcher.js';
import type { PlatformProvider } from '../src/platform/provider.js';

// ── Hoisted mocks ─────────────────────────────────────────────────────────────

const {
  mockNotifyAmbiguities,
  mockAnalysisGateValidate,
  mockAmbiguityGateValidate,
  mockReadFile,
  mockRetryExecutorExecute,
  mockProgressAppendEvent,
} = vi.hoisted(() => ({
  mockNotifyAmbiguities: vi.fn().mockResolvedValue(undefined),
  mockAnalysisGateValidate: vi.fn(),
  mockAmbiguityGateValidate: vi.fn(),
  mockReadFile: vi.fn(),
  mockRetryExecutorExecute: vi.fn(),
  mockProgressAppendEvent: vi.fn().mockResolvedValue(undefined),
}));

// ── Module mocks ──────────────────────────────────────────────────────────────

vi.mock('../src/core/issue/issue-notifier.js', () => ({
  IssueNotifier: vi.fn().mockImplementation(function () {
    const methods = {
      notifyStart: vi.fn().mockResolvedValue(undefined),
      notifyPhaseComplete: vi.fn().mockResolvedValue(undefined),
      notifyComplete: vi.fn().mockResolvedValue(undefined),
      notifyFailed: vi.fn().mockResolvedValue(undefined),
      notifyBudgetWarning: vi.fn().mockResolvedValue(undefined),
      notifyAmbiguities: mockNotifyAmbiguities,
      notify: vi.fn().mockImplementation(async (event: any) => {
        if (event.type === 'ambiguity-detected') return mockNotifyAmbiguities(Number(event.workItemId), event.ambiguities);
      }),
    };
    return methods;
  }),
}));

vi.mock('../src/core/pipeline/phase-gate.js', () => ({
  AnalysisToPlanningGate: vi.fn(function () { return { validate: mockAnalysisGateValidate }; }),
  PlanningToImplementationGate: vi.fn(function () { return { validate: vi.fn(async () => ({ status: 'pass', warnings: [], errors: [] })) }; }),
  ImplementationToIntegrationGate: vi.fn(function () { return { validate: vi.fn(async () => ({ status: 'pass', warnings: [], errors: [] })) }; }),
  IntegrationToPRGate: vi.fn(function () { return { validate: vi.fn(async () => ({ status: 'pass', warnings: [], errors: [] })) }; }),
  AnalysisAmbiguityGate: vi.fn(function () { return { validate: mockAmbiguityGateValidate }; }),
  listGatePlugins: vi.fn(() => []),
  registerGatePlugin: vi.fn(),
  unregisterGatePlugin: vi.fn(),
  clearGatePlugins: vi.fn(),
}));

vi.mock('../src/core/progress.js', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../src/core/progress.js')>();
  return {
    ...actual,
    IssueProgressWriter: vi.fn(function () {
      return {
        appendEvent: mockProgressAppendEvent,
        write: vi.fn().mockResolvedValue(undefined),
      };
    }),
  };
});

vi.mock('../src/core/task-queue.js', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../src/core/task-queue.js')>();
  return {
    ...actual,
    TaskQueue: vi.fn(function () {
      return {
        topologicalSort: vi.fn().mockReturnValue([]),
        isComplete: vi.fn().mockReturnValue(true),
        getReady: vi.fn().mockReturnValue([]),
        getCounts: vi.fn().mockReturnValue({ total: 0, completed: 0, blocked: 0 }),
        restoreState: vi.fn(),
      };
    }),
  };
});

vi.mock('../src/agents/context-builder.js', () => ({
  ContextBuilder: vi.fn(function () {
    return {
      build: vi.fn().mockResolvedValue('/tmp/ctx.json'),
    };
  }),
}));

vi.mock('../src/agents/result-parser.js', () => ({
  ResultParser: vi.fn(function () {
    return {
      parseAnalysis: vi.fn().mockResolvedValue({
        requirements: ['Some requirement'],
        changeType: 'bug-fix',
        scope: 'small',
        affectedAreas: ['src/foo.ts'],
        ambiguities: [],
        scoutPolicy: 'required',
      }),
      parseScoutReport: vi.fn().mockResolvedValue({ files: [], dependencies: [], tests: [] }),
      parseImplementationPlan: vi.fn().mockResolvedValue([]),
      parseReview: vi.fn().mockResolvedValue({ verdict: 'pass', issues: [], summary: '' }),
      parsePRContent: vi.fn().mockResolvedValue({ title: 'PR', body: '', labels: [] }),
    };
  }),
}));

vi.mock('../src/git/commit.js', () => ({
  CommitManager: vi.fn(function () {
    return {
      isClean: vi.fn().mockResolvedValue(true),
      getChangedFiles: vi.fn().mockResolvedValue([]),
      getDiff: vi.fn().mockResolvedValue(''),
      commit: vi.fn().mockResolvedValue(undefined),
      push: vi.fn().mockResolvedValue(undefined),
      squash: vi.fn().mockResolvedValue(undefined),
      stripCadreFiles: vi.fn().mockResolvedValue(undefined),
    };
  }),
}));

vi.mock('@cadre-dev/framework/runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@cadre-dev/framework/runtime')>();
  return {
    ...actual,
    TokenTracker: vi.fn(function () {
      return {
        record: vi.fn(),
        getTotal: vi.fn().mockReturnValue(0),
        checkWorkItemBudget: vi.fn().mockReturnValue('ok'),
      };
    }),
    RetryExecutor: vi.fn(function () { return { execute: mockRetryExecutorExecute }; }),
  };
});

vi.mock('../src/util/fs.js', () => ({
  ensureDir: vi.fn().mockResolvedValue(undefined),
  atomicWriteJSON: vi.fn().mockResolvedValue(undefined),
  exists: vi.fn().mockResolvedValue(false),
  listFilesRecursive: vi.fn().mockResolvedValue(['src/index.ts']),
  readJSON: vi.fn().mockResolvedValue(null),
}));

vi.mock('../src/util/process.js', () => ({
  execShell: vi.fn().mockResolvedValue({ exitCode: 0, stdout: '', stderr: '' }),
}));

vi.mock('node:fs/promises', () => ({
  readFile: mockReadFile,
  writeFile: vi.fn().mockResolvedValue(undefined),
  mkdir: vi.fn().mockResolvedValue(undefined),
  access: vi.fn().mockResolvedValue(undefined),
  rename: vi.fn().mockResolvedValue(undefined),
  readdir: vi.fn().mockResolvedValue([]),
  stat: vi.fn().mockResolvedValue({ isFile: () => true }),
  rm: vi.fn().mockResolvedValue(undefined),
}));

// ── Helpers ───────────────────────────────────────────────────────────────────

/** Build an analysis.md string with a cadre-json block containing the given ambiguities. */
function buildAnalysisMd(ambiguities: string[]): string {
  const cadreJson = JSON.stringify({
    requirements: ['Some requirement'],
    changeType: 'bug-fix',
    scope: 'small',
    affectedAreas: ['src/foo.ts'],
    ambiguities,
  });
  return `# Analysis\n\nSome prose.\n\n\`\`\`cadre-json\n${cadreJson}\n\`\`\`\n`;
}

function makeConfig(overrides: Record<string, unknown> = {}) {
  return makeRuntimeConfig({
    projectName: 'test',
    branchTemplate: 'cadre/issue-{issue}',
    issues: { ids: [42] },
    commits: {
      conventional: true,
      sign: false,
      commitPerPhase: false,
      squashBeforePR: false,
    },
    pullRequest: {
      autoCreate: false,
      draft: true,
      labels: [],
      reviewers: [],
      linkIssue: false,
    },
    options: {
      maxParallelIssues: 1,
      maxParallelAgents: 1,
      maxRetriesPerTask: 1,
      dryRun: false,
      resume: false,
      invocationDelayMs: 0,
      buildVerification: false,
      testVerification: false,
      ambiguityThreshold: 2,
      haltOnAmbiguity: false,
      perTaskBuildCheck: true,
      maxBuildFixRounds: 2,
      skipValidation: false,
      maxIntegrationFixRounds: 1,
      respondToReviews: false,
      ...overrides as Partial<Record<string, unknown>>,
    } as any,
    copilot: { cliCommand: 'copilot', agentDir: '.agents', timeout: 300000, model: 'claude-sonnet-4.6' },
  });
}

const makeIssue = () => makeMockIssue();
const makeWorktree = () => makeMockWorktree();

/** Checkpoint where phases 2–5 are already complete so only phase 1 runs. */
const makeCheckpointPhase1Only = () => makeMockCheckpoint([2, 3, 4, 5]);

function makeMockLauncher(): AgentLauncher {
  return {
    init: vi.fn().mockResolvedValue(undefined),
    launchAgent: vi.fn().mockResolvedValue({
      agent: 'issue-analyst',
      success: true,
      exitCode: 0,
      timedOut: false,
      duration: 100,
      stdout: '',
      stderr: '',
      tokenUsage: 0,
      outputPath: '',
      outputExists: true,
    }),
  } as unknown as AgentLauncher;
}

function makeMockPlatform(): PlatformProvider {
  return {
    name: 'GitHub',
    createPullRequest: vi.fn().mockResolvedValue({ number: 1, url: 'https://example.com/pr/1' }),
    issueLinkSuffix: vi.fn().mockReturnValue(''),
  } as unknown as PlatformProvider;
}

const makeLogger = () => makeMockLogger();

function makeOrchestrator(configOverrides: Record<string, unknown> = {}, logger = makeLogger()) {
  return new IssueOrchestrator(
    makeConfig(configOverrides),
    makeIssue(),
    makeWorktree(),
    makeCheckpointPhase1Only(),
    makeMockLauncher(),
    makeMockPlatform(),
    logger as any,
  );
}

// ── Tests ─────────────────────────────────────────────────────────────────────

describe('IssueOrchestrator – Ambiguity Logic (task-004)', () => {
  beforeEach(() => {
    vi.clearAllMocks();

    // Default: phase execution succeeds via RetryExecutor
    mockRetryExecutorExecute.mockImplementation(async ({ fn }: { fn: (attempt: number) => Promise<unknown> }) => {
      try {
        const result = await fn(1);
        return { success: true, result, attempts: 1, recoveryUsed: false };
      } catch (err) {
        return { success: false, error: String(err), attempts: 1, recoveryUsed: false };
      }
    });

    // Default: all gates pass
    mockAnalysisGateValidate.mockResolvedValue({ status: 'pass', warnings: [], errors: [] });
    mockAmbiguityGateValidate.mockResolvedValue({ status: 'pass', warnings: [], errors: [] });

    // Default: analysis.md has no ambiguities
    mockReadFile.mockResolvedValue('# Analysis\n\nNo ambiguities.\n');
  });

  // ── readAmbiguitiesFromAnalysis ───────────────────────────────────────────

  it('should NOT log warn or call notifyAmbiguities when analysis.md has no Ambiguities section', async () => {
    mockReadFile.mockResolvedValue('# Analysis\n\nNo ambiguities section here.\n');
    const logger = makeLogger();
    const orchestrator = makeOrchestrator({}, logger);

    const result = await orchestrator.run();

    expect(result.success).toBe(true);
    const warnCalls = (logger.warn as ReturnType<typeof vi.fn>).mock.calls.map(([msg]: [string]) => msg);
    expect(warnCalls.some((m) => m.toLowerCase().includes('ambiguity'))).toBe(false);
    expect(mockNotifyAmbiguities).not.toHaveBeenCalled();
  });

  it('should NOT call notifyAmbiguities when analysis.md Ambiguities section is empty', async () => {
    mockReadFile.mockResolvedValue('# Analysis\n\n## Ambiguities\n\n## Next Section\nOther.\n');
    const orchestrator = makeOrchestrator();

    await orchestrator.run();

    expect(mockNotifyAmbiguities).not.toHaveBeenCalled();
  });

  it('should log each ambiguity at warn level after phase 1 succeeds', async () => {
    mockReadFile.mockResolvedValue(buildAnalysisMd(['Unclear requirement A', 'Missing scope for B']));
    const logger = makeLogger();
    const orchestrator = makeOrchestrator({}, logger);

    await orchestrator.run();

    const warnMessages = (logger.warn as ReturnType<typeof vi.fn>).mock.calls.map(([msg]: [string]) => msg);
    expect(warnMessages.some((m) => m.includes('Unclear requirement A'))).toBe(true);
    expect(warnMessages.some((m) => m.includes('Missing scope for B'))).toBe(true);
  });

  it('should call notifyAmbiguities with all ambiguities when the list is non-empty', async () => {
    const ambiguities = ['Unclear requirement A', 'Missing scope for B'];
    mockReadFile.mockResolvedValue(buildAnalysisMd(ambiguities));
    const orchestrator = makeOrchestrator();

    await orchestrator.run();

    expect(mockNotifyAmbiguities).toHaveBeenCalledTimes(1);
    const [issueNumber, reported] = mockNotifyAmbiguities.mock.calls[0];
    expect(issueNumber).toBe(42);
    expect(reported).toEqual(ambiguities);
  });

  it('should NOT call notifyAmbiguities when analysis.md cannot be read', async () => {
    mockReadFile.mockRejectedValue(new Error('ENOENT'));
    const orchestrator = makeOrchestrator();

    const result = await orchestrator.run();

    expect(result.success).toBe(true);
    expect(mockNotifyAmbiguities).not.toHaveBeenCalled();
  });

  // ── haltOnAmbiguity behaviour ─────────────────────────────────────────────

  it('should halt the pipeline when haltOnAmbiguity is true and count exceeds threshold', async () => {
    // threshold=2, count=3 → should halt
    const ambiguities = ['A', 'B', 'C'];
    mockReadFile.mockResolvedValue(buildAnalysisMd(ambiguities));
    const orchestrator = makeOrchestrator({ ambiguityThreshold: 2, haltOnAmbiguity: true });

    const result = await orchestrator.run();

    expect(result.success).toBe(false);
    expect(result.error).toContain('ambiguit');
  });

  it('should include the ambiguity count and threshold in the halt message', async () => {
    const ambiguities = ['A', 'B', 'C'];
    mockReadFile.mockResolvedValue(buildAnalysisMd(ambiguities));
    const orchestrator = makeOrchestrator({ ambiguityThreshold: 2, haltOnAmbiguity: true });

    const result = await orchestrator.run();

    expect(result.error).toContain('3');
    expect(result.error).toContain('2');
  });

  it('should append a halt event to the progress log when pipeline is halted for ambiguities', async () => {
    const ambiguities = ['A', 'B', 'C'];
    mockReadFile.mockResolvedValue(buildAnalysisMd(ambiguities));
    const orchestrator = makeOrchestrator({ ambiguityThreshold: 2, haltOnAmbiguity: true });

    await orchestrator.run();

    const appendCalls = mockProgressAppendEvent.mock.calls.map(([msg]: [string]) => msg);
    expect(appendCalls.some((m) => m.toLowerCase().includes('halt') && m.toLowerCase().includes('ambiguit'))).toBe(true);
  });

  it('should continue the pipeline when haltOnAmbiguity is false even if count exceeds threshold', async () => {
    // threshold=2, count=3, haltOnAmbiguity=false → should NOT halt
    const ambiguities = ['A', 'B', 'C'];
    mockReadFile.mockResolvedValue(buildAnalysisMd(ambiguities));
    const orchestrator = makeOrchestrator({ ambiguityThreshold: 2, haltOnAmbiguity: false });

    const result = await orchestrator.run();

    expect(result.success).toBe(true);
  });

  it('should continue the pipeline when count is exactly at the threshold (not strictly exceeding)', async () => {
    // threshold=2, count=2 → count is not > threshold, so should NOT halt even with haltOnAmbiguity=true
    const ambiguities = ['A', 'B'];
    mockReadFile.mockResolvedValue(buildAnalysisMd(ambiguities));
    const orchestrator = makeOrchestrator({ ambiguityThreshold: 2, haltOnAmbiguity: true });

    const result = await orchestrator.run();

    expect(result.success).toBe(true);
  });

  it('should still log ambiguities and call notifyAmbiguities before halting the pipeline', async () => {
    const ambiguities = ['A', 'B', 'C'];
    mockReadFile.mockResolvedValue(buildAnalysisMd(ambiguities));
    const logger = makeLogger();
    const orchestrator = makeOrchestrator({ ambiguityThreshold: 2, haltOnAmbiguity: true }, logger);

    const result = await orchestrator.run();

    expect(result.success).toBe(false);
    // Ambiguities should still be logged and notified before halting
    const warnMessages = (logger.warn as ReturnType<typeof vi.fn>).mock.calls.map(([msg]: [string]) => msg);
    expect(warnMessages.some((m) => m.includes('A'))).toBe(true);
    expect(mockNotifyAmbiguities).toHaveBeenCalledTimes(1);
  });

  // ── AnalysisAmbiguityGate wiring ──────────────────────────────────────────

  it('should invoke AnalysisAmbiguityGate.validate during phase 1 gate run', async () => {
    const orchestrator = makeOrchestrator();

    await orchestrator.run();

    expect(mockAmbiguityGateValidate).toHaveBeenCalledTimes(1);
  });

  it('should pass the same GateContext to AnalysisAmbiguityGate as to AnalysisToPlanningGate', async () => {
    const orchestrator = makeOrchestrator();

    await orchestrator.run();

    const [analysisCtx] = mockAnalysisGateValidate.mock.calls[0];
    const [ambiguityCtx] = mockAmbiguityGateValidate.mock.calls[0];
    expect(ambiguityCtx.worktreePath).toBe(analysisCtx.worktreePath);
    expect(ambiguityCtx.progressDir).toBe(analysisCtx.progressDir);
    expect(ambiguityCtx.baseCommit).toBe(analysisCtx.baseCommit);
  });

  it('should fail the phase 1 gate when AnalysisAmbiguityGate returns fail (merged result)', async () => {
    // AnalysisToPlanningGate passes, but AnalysisAmbiguityGate fails
    mockAnalysisGateValidate.mockResolvedValue({ status: 'pass', warnings: [], errors: [] });
    mockAmbiguityGateValidate
      .mockResolvedValueOnce({ status: 'fail', warnings: [], errors: ['too many ambiguities'] })
      .mockResolvedValueOnce({ status: 'pass', warnings: [], errors: [] });

    const orchestrator = makeOrchestrator();

    const result = await orchestrator.run();

    // Gate failed triggers retry; second attempt passes → overall success
    expect(mockAmbiguityGateValidate).toHaveBeenCalledTimes(2);
    expect(result.success).toBe(true);
  });

  it('should abort pipeline when merged gate (ambiguity) fails both times', async () => {
    mockAnalysisGateValidate.mockResolvedValue({ status: 'pass', warnings: [], errors: [] });
    mockAmbiguityGateValidate.mockResolvedValue({
      status: 'fail',
      warnings: [],
      errors: ['ambiguity threshold exceeded'],
    });

    const orchestrator = makeOrchestrator();

    const result = await orchestrator.run();

    expect(result.success).toBe(false);
    expect(mockAmbiguityGateValidate).toHaveBeenCalledTimes(2);
  });

  it('should produce a warn merged result when AnalysisAmbiguityGate warns and AnalysisToPlanningGate passes', async () => {
    const checkpoint = makeCheckpointPhase1Only();
    mockAnalysisGateValidate.mockResolvedValue({ status: 'pass', warnings: [], errors: [] });
    mockAmbiguityGateValidate.mockResolvedValue({ status: 'warn', warnings: ['approaching threshold'], errors: [] });

    const orchestrator = new IssueOrchestrator(
      makeConfig(),
      makeIssue(),
      makeWorktree(),
      checkpoint,
      makeMockLauncher(),
      makeMockPlatform(),
      makeLogger() as any,
    );

    const result = await orchestrator.run();

    // warn does not halt the pipeline
    expect(result.success).toBe(true);
    // Gate result recorded should reflect the merged warn
    expect(checkpoint.recordGateResult).toHaveBeenCalledWith(
      1,
      expect.objectContaining({ status: 'warn' }),
    );
  });
});
