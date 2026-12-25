import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { mkdir, writeFile, rm } from 'node:fs/promises';
import { join } from 'node:path';
import { tmpdir } from 'node:os';

vi.mock('../../../src/runtime/backend/factory.js', () => ({
  createAgentBackend: vi.fn(),
}));

import { AgentLauncher } from '../../../src/runtime/launcher/agent-launcher.js';
import type { BackendRuntimeConfig, LoggerLike, AgentBackend } from '../../../src/runtime/backend/contract.js';
import type { AgentInvocation, AgentResult } from '../../../src/runtime/context/types.js';
import { createAgentBackend } from '../../../src/runtime/backend/factory.js';

const mockCreateAgentBackend = vi.mocked(createAgentBackend);

function makeConfig(): BackendRuntimeConfig {
  return {
    agent: {
      backend: 'copilot',
      timeout: 300_000,
      backends: {
        copilot: { cliCommand: 'copilot', agentDir: '.github/agents' },
        claude: { cliCommand: 'claude' },
      },
    },
    environment: { extraPath: [] },
  };
}

function makeLogger(): LoggerLike {
  return { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };
}

function makeInvocation(overrides: Partial<AgentInvocation> = {}): AgentInvocation {
  return {
    agent: 'code-writer',
    workItemId: '42',
    phase: 3,
    contextPath: '/tmp/ctx.json',
    outputPath: '/tmp/output.md',
    ...overrides,
  };
}

describe('AgentLauncher', () => {
  let mockBackend: { name: string; init: ReturnType<typeof vi.fn>; invoke: ReturnType<typeof vi.fn> };

  beforeEach(() => {
    vi.clearAllMocks();
    mockBackend = {
      name: 'copilot',
      init: vi.fn().mockResolvedValue(undefined),
      invoke: vi.fn().mockResolvedValue({
        agent: 'code-writer',
        success: true,
        exitCode: 0,
        timedOut: false,
        duration: 1000,
        stdout: '',
        stderr: '',
        tokenUsage: { input: 60, output: 40, model: 'test', status: 'complete' },
        outputPath: '/tmp/output.md',
        outputExists: true,
      } satisfies AgentResult),
    };
    mockCreateAgentBackend.mockReturnValue(mockBackend as unknown as AgentBackend);
  });

  it('should create backend via createAgentBackend', () => {
    const config = makeConfig();
    const logger = makeLogger();
    new AgentLauncher(config, logger);

    expect(mockCreateAgentBackend).toHaveBeenCalledWith(config, logger);
  });

  it('should delegate init() to the backend', async () => {
    const launcher = new AgentLauncher(makeConfig(), makeLogger());
    await launcher.init();

    expect(mockBackend.init).toHaveBeenCalledOnce();
  });

  it('should delegate launchAgent() to the backend invoke()', async () => {
    const launcher = new AgentLauncher(makeConfig(), makeLogger());
    const invocation = makeInvocation();

    const result = await launcher.launchAgent(invocation, '/tmp/worktree');

    expect(mockBackend.invoke).toHaveBeenCalledWith(invocation, '/tmp/worktree');
    expect(result.success).toBe(true);
    expect(result.agent).toBe('code-writer');
  });

  it('should propagate backend invoke failure', async () => {
    mockBackend.invoke.mockResolvedValue({
      agent: 'code-writer',
      success: false,
      exitCode: 1,
      timedOut: false,
      duration: 500,
      stdout: '',
      stderr: 'error',
      tokenUsage: null,
      outputPath: '/tmp/output.md',
      outputExists: false,
      error: 'process failed',
    } satisfies AgentResult);

    const launcher = new AgentLauncher(makeConfig(), makeLogger());
    const result = await launcher.launchAgent(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(false);
    expect(result.error).toBe('process failed');
  });

  it('should accept an injected backend instance without calling global createAgentBackend', async () => {
    const injectedBackend: AgentBackend = {
      name: 'custom-injected',
      init: vi.fn().mockResolvedValue(undefined),
      invoke: vi.fn().mockResolvedValue({
        agent: 'code-writer',
        success: true,
        exitCode: 0,
        timedOut: false,
        duration: 10,
        stdout: 'ok',
        stderr: '',
        tokenUsage: null,
        outputPath: '/tmp/output.md',
        outputExists: true,
      }),
    };

    const launcher = new AgentLauncher(makeConfig(), makeLogger(), { backend: injectedBackend });
    expect(mockCreateAgentBackend).not.toHaveBeenCalled();

    await launcher.init();
    await launcher.launchAgent(makeInvocation(), '/tmp/worktree');
    expect(injectedBackend.init).toHaveBeenCalledOnce();
    expect(injectedBackend.invoke).toHaveBeenCalledOnce();
  });

  it('should accept an injected backendFactory without touching global createAgentBackend', () => {
    const customFactory = vi.fn(() => mockBackend as unknown as AgentBackend);
    const config = makeConfig();
    const logger = makeLogger();
    new AgentLauncher(config, logger, { backendFactory: customFactory });

    expect(customFactory).toHaveBeenCalledWith(config, logger);
    expect(mockCreateAgentBackend).not.toHaveBeenCalled();
  });

  it('should invoke onLog hook and coordinate with rateLimitGate', async () => {
    let clock = 0;
    const sleeps: number[] = [];
    const { RateLimitGate } = await import('../../../src/runtime/launcher/rate-limit-gate.js');
    const gate = new RateLimitGate({
      baseDelayMs: 1_000,
      now: () => clock,
      sleep: async (ms) => {
        sleeps.push(ms);
        clock += ms;
      },
    });
    const onLog = vi.fn();

    mockBackend.invoke
      .mockResolvedValueOnce({
        agent: 'code-writer',
        success: false,
        exitCode: 1,
        timedOut: false,
        duration: 100,
        stdout: '',
        stderr: '429 rate limit',
        tokenUsage: null,
        outputPath: '/tmp/output.md',
        outputExists: false,
        error: '429 rate limit',
        failureKind: 'rate-limit',
        retryAfterMs: 1_500,
      } satisfies AgentResult)
      .mockResolvedValueOnce({
        agent: 'code-writer',
        success: true,
        exitCode: 0,
        timedOut: false,
        duration: 100,
        stdout: 'ok',
        stderr: '',
        tokenUsage: { input: 6, output: 4, model: 'test', status: 'complete' },
        outputPath: '/tmp/output.md',
        outputExists: true,
      } satisfies AgentResult);

    const launcher = new AgentLauncher(makeConfig(), makeLogger(), {
      rateLimitGate: gate,
      onLog,
    });

    const first = await launcher.launchAgent(makeInvocation(), '/tmp/worktree');
    expect(first.success).toBe(false);
    expect(gate.isPaused()).toBe(true);

    const second = await launcher.launchAgent(makeInvocation(), '/tmp/worktree');
    expect(second.success).toBe(true);
    expect(sleeps).toEqual([1_500]);
    expect(onLog).toHaveBeenCalledTimes(2);
  });
});

describe('AgentLauncher.validateAgentFiles', () => {
  let tempDir: string;

  beforeEach(async () => {
    tempDir = join(tmpdir(), `agent-launcher-test-${Date.now()}`);
    await mkdir(tempDir, { recursive: true });
  });

  afterEach(async () => {
    await rm(tempDir, { recursive: true, force: true });
  });

  it('should return empty array when all agent files exist and are non-empty', async () => {
    await writeFile(join(tempDir, 'alpha.md'), 'content');
    await writeFile(join(tempDir, 'beta.md'), 'content');

    const issues = await AgentLauncher.validateAgentFiles(tempDir, [
      { name: 'alpha' },
      { name: 'beta' },
    ]);

    expect(issues).toEqual([]);
  });

  it('should report missing agent files', async () => {
    const issues = await AgentLauncher.validateAgentFiles(tempDir, [
      { name: 'missing-agent' },
    ]);

    expect(issues).toHaveLength(1);
    expect(issues[0]).toContain('Missing');
    expect(issues[0]).toContain('missing-agent.md');
  });

  it('should report empty agent files', async () => {
    await writeFile(join(tempDir, 'empty-agent.md'), '');

    const issues = await AgentLauncher.validateAgentFiles(tempDir, [
      { name: 'empty-agent' },
    ]);

    expect(issues).toHaveLength(1);
    expect(issues[0]).toContain('Empty');
  });

  it('should return empty array for no agent definitions', async () => {
    const issues = await AgentLauncher.validateAgentFiles(tempDir, []);
    expect(issues).toEqual([]);
  });
});
