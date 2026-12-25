import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { readFileSync, existsSync } from 'node:fs';
import { mkdtemp, mkdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Writable } from 'node:stream';

vi.mock('../../../src/runtime/commands/exec.js', () => ({
  spawnProcess: vi.fn(),
  stripVSCodeEnv: vi.fn((env: Record<string, string | undefined>) => ({ ...env })),
  trackProcess: vi.fn(),
  killAllTrackedProcesses: vi.fn(),
  getTrackedProcessCount: vi.fn(() => 0),
  exec: vi.fn(),
  execShell: vi.fn(),
}));

import {
  DeepSeekHarnessBackend,
} from '../../../src/runtime/backend/deepseek-backend.js';
import type {
  BackendLoggerLike,
  BackendRuntimeConfig,
  DeepSeekHarnessBackendOptions,
} from '../../../src/runtime/backend/contract.js';
import type { AgentInvocation } from '../../../src/runtime/context/types.js';
import { spawnProcess } from '../../../src/runtime/commands/exec.js';

const mockSpawnProcess = vi.mocked(spawnProcess);
const tempDirs: string[] = [];

async function tempDir(): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), 'cadre-dsh-test-'));
  tempDirs.push(dir);
  return dir;
}

function makeLogger(): BackendLoggerLike {
  return { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };
}

function makeConfig(deepseek: DeepSeekHarnessBackendOptions = {}): BackendRuntimeConfig {
  return {
    agent: {
      backend: 'deepseek',
      model: 'claude-sonnet-4.6',
      timeout: 300_000,
      deepseek: {
        cliCommand: 'dsh',
        profile: 'headless',
        agentDir: '/nonexistent-agent-dir',
        permissionMode: 'workspace-write',
        approvalPolicy: 'never',
        extraArgs: [],
        ...deepseek,
      },
    },
    environment: { extraPath: [] },
  };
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

function sink(): { stream: Writable; chunks: string[] } {
  const chunks: string[] = [];
  const stream = new Writable({
    write(chunk, _encoding, callback) {
      chunks.push(chunk.toString());
      callback();
    },
  });
  return { stream, chunks };
}

function mockProcessResult(overrides: Record<string, unknown> = {}): string[] {
  const { stream, chunks } = sink();
  mockSpawnProcess.mockReturnValue({
    promise: Promise.resolve({
      stdout: '',
      stderr: '',
      exitCode: 0,
      timedOut: false,
      ...overrides,
    }),
    process: { stdin: stream } as never,
  } as never);
  return chunks;
}

function completedStream(): string {
  return [
    { type: 'session', sessionId: 'session-abc', cwd: '/worktree' },
    { type: 'status', phase: 'step_end', turn: 1, step: 1, usage: { inputTokens: 10, outputTokens: 4 } },
    { type: 'final', sessionId: 'session-abc', reason: { kind: 'completed' }, text: 'finished' },
  ].map((event) => JSON.stringify(event)).join('\n');
}

describe('DeepSeekHarnessBackend', () => {
  let logger: BackendLoggerLike;

  beforeEach(() => {
    vi.clearAllMocks();
    logger = makeLogger();
  });

  afterEach(async () => {
    await Promise.all(tempDirs.splice(0).map((dir) => rm(dir, { recursive: true, force: true })));
  });

  it('has the canonical name and initializes without error', async () => {
    const backend = new DeepSeekHarnessBackend(makeConfig(), logger);
    expect(backend.name).toBe('deepseek');
    await expect(backend.init()).resolves.toBeUndefined();
    expect(logger.debug).toHaveBeenCalledWith(expect.stringContaining('DeepSeekHarnessBackend initialized'));
  });

  it('builds the headless JSON stdin invocation, injects the role instructions, and parses usage', async () => {
    const agentDir = await tempDir();
    await writeFile(join(agentDir, 'code-writer.md'), 'ROLE INSTRUCTIONS\n');
    const backend = new DeepSeekHarnessBackend(makeConfig({ agentDir }), logger);
    const chunks = mockProcessResult({ stdout: completedStream() });

    const result = await backend.invoke(
      makeInvocation({ prompt: 'Do the work', systemPrompt: 'Be careful' }),
      '/tmp/worktree',
    );

    const [cmd, args] = mockSpawnProcess.mock.calls[0];
    expect(cmd).toBe('dsh');
    expect(args).toEqual([
      '--profile', 'headless',
      '--json',
      '--permission-mode', 'workspace-write',
      '--approval-policy', 'never',
      '-',
    ]);
    expect(chunks.join('')).toBe('ROLE INSTRUCTIONS\n\nBe careful\n\nDo the work');
    expect(result).toMatchObject({
      success: true,
      terminal: { status: 'complete', content: 'finished' },
      stdout: 'finished',
      rawStdout: completedStream(),
      tokenUsage: {
        input: 10,
        freshInput: 10,
        output: 4,
        model: 'unknown',
        status: 'complete',
      },
      tokenUsageSource: 'jsonl',
    });
  });

  it('uses the context-file prompt when no inline prompt or instruction file exists', async () => {
    const backend = new DeepSeekHarnessBackend(makeConfig(), logger);
    const chunks = mockProcessResult({ stdout: completedStream() });

    await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(chunks.join('')).toBe('Read your context file at: /tmp/ctx.json');
  });

  it('resolves a relative agentDir against the invocation worktree', async () => {
    const worktree = await tempDir();
    await mkdir(join(worktree, '.dsh', 'agents'), { recursive: true });
    await writeFile(join(worktree, '.dsh', 'agents', 'code-writer.md'), 'WORKTREE ROLE\n');
    const backend = new DeepSeekHarnessBackend(makeConfig({ agentDir: '.dsh/agents' }), logger);
    const chunks = mockProcessResult({ stdout: completedStream() });

    await backend.invoke(makeInvocation(), worktree);

    expect(chunks.join('')).toContain('WORKTREE ROLE');
  });

  it('forwards extra directories, extra args, and DSH approval options before the stdin marker', async () => {
    const backend = new DeepSeekHarnessBackend(
      makeConfig({ permissionMode: 'danger-full-access', approvalPolicy: 'never', extraArgs: ['--patch', '/tmp/extra.yml'] }),
      logger,
    );
    mockProcessResult({ stdout: completedStream() });

    await backend.invoke(
      makeInvocation({ addDirs: ['/repo/.git', '/cache'] }),
      '/tmp/worktree',
    );

    expect(mockSpawnProcess.mock.calls[0][1]).toEqual([
      '--profile', 'headless',
      '--patch', '/tmp/extra.yml',
      '--json',
      '--permission-mode', 'danger-full-access',
      '--approval-policy', 'never',
      '--add-dir', '/repo/.git',
      '--add-dir', '/cache',
      '-',
    ]);
  });

  it('treats a non-completed final reason as a classified failure', async () => {
    const backend = new DeepSeekHarnessBackend(makeConfig(), logger);
    mockProcessResult({
      exitCode: 1,
      stdout: JSON.stringify({
        type: 'final',
        reason: {
          kind: 'error',
          error: { code: 'RATE_LIMIT', message: 'rate limit exceeded', status: 429, providerRetryAfterMs: 5000 },
        },
        text: '',
      }),
    });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(false);
    expect(result.terminal).toEqual({ status: 'error' });
    expect(result.error).toContain('rate limit exceeded');
    expect(result.failureKind).toBe('rate-limit');
    expect(result.retryAfterMs).toBe(5000);
  });

  it('reports a runner error event as a failure even when stdout is a valid JSONL stream', async () => {
    const backend = new DeepSeekHarnessBackend(makeConfig(), logger);
    mockProcessResult({
      exitCode: 1,
      stdout: JSON.stringify({ type: 'error', message: 'session "missing" does not exist' }),
    });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(false);
    expect(result.error).toContain('does not exist');
    expect(result.tokenUsage).toBeNull();
    expect(result.tokenUsageSource).toBe('none');
  });

  it('falls back to plain stdout for older or wrapped CLIs', async () => {
    const backend = new DeepSeekHarnessBackend(makeConfig({ structuredUsageOnly: true }), logger);
    mockProcessResult({ stdout: 'plain answer\nusage: 99 tokens' });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(true);
    expect(result.stdout).toBe('plain answer\nusage: 99 tokens');
    expect(result.terminal).toEqual({ status: 'incomplete' });
    expect(result.rawStdout).toBeUndefined();
    expect(result.tokenUsage).toBeNull();
    expect(result.tokenUsageSource).toBe('none');
  });

  it('writes and removes a per-invocation DSH model override patch', async () => {
    const backend = new DeepSeekHarnessBackend(
      makeConfig({ provider: 'deepseek-official', model: 'deepseek-chat' }),
      logger,
    );
    let capturedPatch: unknown;
    let capturedPatchPath: string | undefined;
    let capturedArgs: string[] = [];
    mockSpawnProcess.mockImplementation(((_cmd, args) => {
      capturedArgs = args;
      const index = args.indexOf('--patch');
      if (index >= 0) {
        capturedPatchPath = args[index + 1];
        capturedPatch = JSON.parse(readFileSync(capturedPatchPath!, 'utf-8'));
      }
      const { stream } = sink();
      return {
        promise: Promise.resolve({
          stdout: completedStream(),
          stderr: '',
          exitCode: 0,
          timedOut: false,
        }),
        process: { stdin: stream } as never,
      };
    }) as never);

    const result = await backend.invoke(
      makeInvocation({ modelOverride: 'deepseek-reasoner', effort: 'high' }),
      '/tmp/worktree',
    );

    expect(result.success).toBe(true);
    expect(capturedPatch).toEqual([{
      id: 'agent-default-model',
      config: { provider: 'deepseek-official', model: 'deepseek-reasoner', reasoningEffort: 'high' },
    }]);
    expect(capturedArgs.slice(0, 4)).toEqual(['--profile', 'headless', '--patch', capturedPatchPath]);
    expect(existsSync(capturedPatchPath!)).toBe(false);
  });

  it('translates workspace and invocation MCP servers into a DSH mcp-client patch', async () => {
    const worktree = await tempDir();
    await mkdir(join(worktree, '.dsh'));
    await writeFile(
      join(worktree, '.dsh', 'mcp.json'),
      JSON.stringify({
        mcpServers: {
          lore: { command: 'lore', args: ['mcp', '--db', '/tmp/lore.db'], env: { LORE_MODE: 'test' } },
        },
      }),
    );
    const backend = new DeepSeekHarnessBackend(makeConfig(), logger);
    let capturedPatch: unknown;
    mockSpawnProcess.mockImplementation(((_cmd, args) => {
      const index = args.indexOf('--patch');
      if (index >= 0) capturedPatch = JSON.parse(readFileSync(args[index + 1], 'utf-8'));
      const { stream } = sink();
      return {
        promise: Promise.resolve({ stdout: completedStream(), stderr: '', exitCode: 0, timedOut: false }),
        process: { stdin: stream } as never,
      };
    }) as never);

    await backend.invoke(
      makeInvocation({
        mcpServers: {
          'docs.server': {
            type: 'url',
            url: 'http://localhost:9000/mcp',
            headers: { Authorization: 'Bearer token' },
          },
        },
      }),
      worktree,
    );

    expect(capturedPatch).toEqual([{
      insert: [
        {
          id: 'cadre-mcp-lore',
          name: '@deepseek-ai/dsh-mcp-client',
          config: {
            serverName: 'lore',
            transport: 'stdio',
            command: 'lore',
            args: ['mcp', '--db', '/tmp/lore.db'],
            env: { LORE_MODE: 'test' },
          },
        },
        {
          id: expect.stringMatching(/^cadre-mcp-docs-server-[a-f0-9]{8}$/),
          name: '@deepseek-ai/dsh-mcp-client',
          config: {
            serverName: expect.stringMatching(/^docs-server-[a-f0-9]{8}$/),
            transport: 'streamable-http',
            url: 'http://localhost:9000/mcp',
            headers: { Authorization: 'Bearer token' },
          },
        },
      ],
    }]);
  });

  it('rejects MCP server configs that cannot be represented by DSH', async () => {
    const backend = new DeepSeekHarnessBackend(makeConfig(), logger);

    await expect(backend.invoke(
      makeInvocation({ mcpServers: { bad: { type: 'sse' } } }),
      '/tmp/worktree',
    )).rejects.toThrow(/cannot map MCP server "bad"/);
  });

  it('disables shell and delegation plugins in the DSH patch for edit-only invocations', async () => {
    const backend = new DeepSeekHarnessBackend(makeConfig(), logger);
    let capturedPatch: unknown;
    mockSpawnProcess.mockImplementation(((_cmd, args) => {
      const index = args.indexOf('--patch');
      if (index >= 0) capturedPatch = JSON.parse(readFileSync(args[index + 1], 'utf-8'));
      const { stream } = sink();
      return {
        promise: Promise.resolve({ stdout: completedStream(), stderr: '', exitCode: 0, timedOut: false }),
        process: { stdin: stream } as never,
      };
    }) as never);

    await backend.invoke(
      makeInvocation({
        builtInTools: ['Read', 'Grep', 'Glob', 'Write', 'Edit'],
        denyTools: ['shell'],
        excludedTools: ['task'],
      }),
      '/tmp/worktree',
    );

    expect(capturedPatch).toEqual([
      { id: 'tool-bash', disabled: true },
      { id: 'tool-pwsh', disabled: true },
      { id: 'tool-jobs', disabled: true },
      { id: 'tool-subagent', disabled: true },
      { id: 'tool-subagent-fork', disabled: true },
      { id: 'tool-subagent-control', disabled: true },
      { id: 'tool-agent-team', disabled: true },
      { id: 'tool-workflow', disabled: true },
    ]);
  });

  it('disables shell and filesystem writes in the DSH patch for read-only invocations', async () => {
    const backend = new DeepSeekHarnessBackend(makeConfig(), logger);
    let capturedPatch: unknown;
    mockSpawnProcess.mockImplementation(((_cmd, args) => {
      const index = args.indexOf('--patch');
      if (index >= 0) capturedPatch = JSON.parse(readFileSync(args[index + 1], 'utf-8'));
      const { stream } = sink();
      return {
        promise: Promise.resolve({ stdout: completedStream(), stderr: '', exitCode: 0, timedOut: false }),
        process: { stdin: stream } as never,
      };
    }) as never);

    await backend.invoke(
      makeInvocation({
        builtInTools: ['Read', 'Grep', 'Glob'],
        denyTools: ['shell', 'write'],
      }),
      '/tmp/worktree',
    );

    expect(capturedPatch).toEqual([
      { id: 'tool-bash', disabled: true },
      { id: 'tool-pwsh', disabled: true },
      { id: 'tool-jobs', disabled: true },
      {
        id: 'tool-fs',
        config: { read: true, readImage: true, write: false, edit: false, applyPatch: false },
      },
    ]);
  });

  it('does not add tool patches when no tool restrictions are provided', async () => {
    const backend = new DeepSeekHarnessBackend(makeConfig(), logger);
    let sawPatch = false;
    mockSpawnProcess.mockImplementation(((_cmd, args) => {
      sawPatch = args.includes('--patch');
      const { stream } = sink();
      return {
        promise: Promise.resolve({ stdout: completedStream(), stderr: '', exitCode: 0, timedOut: false }),
        process: { stdin: stream } as never,
      };
    }) as never);

    await backend.invoke(makeInvocation(), '/tmp/worktree');
    expect(sawPatch).toBe(false);
  });
});
