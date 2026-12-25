import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

vi.mock('../../../src/runtime/commands/exec.js', () => ({
  spawnProcess: vi.fn(),
  stripVSCodeEnv: vi.fn((env: Record<string, string | undefined>) => ({ ...env })),
  trackProcess: vi.fn(),
  killAllTrackedProcesses: vi.fn(),
  getTrackedProcessCount: vi.fn(() => 0),
  exec: vi.fn(),
  execShell: vi.fn(),
}));

import { AntigravityBackend } from '../../../src/runtime/backend/antigravity-backend.js';
import type {
  AntigravityBackendOptions,
  BackendLoggerLike,
  BackendRuntimeConfig,
} from '../../../src/runtime/backend/contract.js';
import type { AgentInvocation } from '../../../src/runtime/context/types.js';
import type { SandboxExecRequest, SandboxExecutor } from '../../../src/runtime/sandbox/types.js';
import { spawnProcess } from '../../../src/runtime/commands/exec.js';

const mockSpawnProcess = vi.mocked(spawnProcess);
const tempDirs: string[] = [];

async function tempDir(): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), 'cadre-agy-test-'));
  tempDirs.push(dir);
  return dir;
}

function makeLogger(): BackendLoggerLike {
  return { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };
}

function makeConfig(antigravity: AntigravityBackendOptions = {}): BackendRuntimeConfig {
  return {
    agent: {
      backend: 'antigravity',
      model: 'claude-sonnet-4.6',
      timeout: 300_000,
      antigravity: {
        cliCommand: 'agy',
        agentDir: '/nonexistent-agent-dir',
        outputFormat: 'json',
        ...antigravity,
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

function mockProcessResult(overrides: Record<string, unknown> = {}) {
  mockSpawnProcess.mockReturnValue({
    promise: Promise.resolve({
      stdout: '',
      stderr: '',
      exitCode: 0,
      timedOut: false,
      signal: null,
      duration: 120,
      ...overrides,
    }),
    process: {} as never,
  } as never);
}

describe('AntigravityBackend', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(async () => {
    while (tempDirs.length > 0) {
      await rm(tempDirs.pop()!, { recursive: true, force: true });
    }
  });

  it('initializes with name "antigravity"', async () => {
    const logger = makeLogger();
    const backend = new AntigravityBackend(makeConfig(), logger);
    expect(backend.name).toBe('antigravity');
    await backend.init();
    expect(logger.debug).toHaveBeenCalledWith(expect.stringContaining('agy'));
  });

  it('invokes agy with default json format and does not forward generic agent.model', async () => {
    const worktree = await tempDir();
    mockProcessResult({
      stdout: JSON.stringify({
        conversation_id: 'conv-1',
        status: 'SUCCESS',
        response: 'Implemented fix.',
        usage: {
          input_tokens: 100,
          output_tokens: 40,
          total_tokens: 140,
        },
      }),
    });

    const backend = new AntigravityBackend(makeConfig(), makeLogger());
    const result = await backend.invoke(makeInvocation(), worktree);

    expect(mockSpawnProcess).toHaveBeenCalledWith(
      'agy',
      ['-p', 'Read your context file at: /tmp/ctx.json', '--output-format', 'json'],
      expect.objectContaining({ cwd: worktree }),
    );
    expect(result.success).toBe(true);
    expect(result.stdout).toBe('Implemented fix.');
    expect(result.terminal).toEqual({ status: 'complete', content: 'Implemented fix.' });
    expect(result.tokenUsageSource).toBe('json-envelope');
    expect(result.tokenUsage).toEqual({
      input: 100,
      output: 40,
      model: 'unknown',
      status: 'complete',
    });
  });

  it('prepends agent role instructions, systemPrompt, and forwards all configured flags', async () => {
    const worktree = await tempDir();
    const agentDir = await tempDir();
    await writeFile(join(agentDir, 'code-writer.md'), 'You are a careful code writer.\n', 'utf-8');

    mockProcessResult({
      stdout: JSON.stringify({
        status: 'SUCCESS',
        response: 'Done',
      }),
    });

    const backend = new AntigravityBackend(
      makeConfig({
        cliCommand: '/opt/agy',
        agentDir,
        mode: 'auto',
        model: 'gemini-2.5-pro',
        effort: 'high',
        sandbox: true,
        dangerouslySkipPermissions: true,
        disableSlashCommands: true,
        noServer: true,
        printTimeout: '10m',
        extraArgs: ['--project', 'my-gcp-project'],
      }),
      makeLogger(),
    );

    await backend.invoke(
      makeInvocation({
        systemPrompt: 'Follow repo conventions.',
        prompt: 'Edit src/app.ts',
        addDirs: ['/extra/dir'],
      }),
      worktree,
    );

    expect(mockSpawnProcess).toHaveBeenCalledWith(
      '/opt/agy',
      [
        '--project', 'my-gcp-project',
        '-p', 'You are a careful code writer.\n\nFollow repo conventions.\n\nEdit src/app.ts',
        '--output-format', 'json',
        '--mode', 'auto',
        '--model', 'gemini-2.5-pro',
        '--effort', 'high',
        '--sandbox',
        '--dangerously-skip-permissions',
        '--disable-slash-commands',
        '--no-server',
        '--print-timeout', '10m',
        '--add-dir', '/extra/dir',
      ],
      expect.objectContaining({ cwd: worktree }),
    );
  });

  it('parses stream-json output when outputFormat is "stream-json"', async () => {
    const worktree = await tempDir();
    mockProcessResult({
      stdout: [
        JSON.stringify({ event: 'init', conversation_id: 's1', init: { model: 'gemini-helium-low', permission_mode: 'always-proceed' } }),
        JSON.stringify({ event: 'step_update', step_update: { step_index: 1, state: 'ACTIVE', step_type: 'tool', tool_name: 'write_file' } }),
        JSON.stringify({ event: 'step_update', step_update: { step_index: 1, state: 'DONE', step_type: 'tool', tool_name: 'write_file' } }),
        JSON.stringify({ event: 'step_update', step_update: { step_index: 2, state: 'DONE', step_type: 'agent_response', text_delta: 'Updated file.' } }),
        JSON.stringify({
          event: 'result',
          result: {
            conversation_id: 's1',
            status: 'SUCCESS',
            response: 'Updated file.',
            usage: { input_tokens: 200, output_tokens: 50, cache_read_tokens: 100, total_tokens: 250 },
          },
        }),
      ].join('\n'),
    });

    const backend = new AntigravityBackend(makeConfig({ outputFormat: 'stream-json' }), makeLogger());
    const result = await backend.invoke(makeInvocation(), worktree);

    expect(result.success).toBe(true);
    expect(result.stdout).toBe('Updated file.');
    expect(result.observedModel).toBe('gemini-helium-low');
    expect(result.toolCalls).toEqual([{ name: 'write_file', status: 'completed' }]);
    expect(result.tokenUsageSource).toBe('jsonl');
    expect(result.tokenUsage).toEqual({
      input: 300,
      freshInput: 200,
      output: 50,
      cachedInput: 100,
      model: 'gemini-helium-low',
      status: 'complete',
    });
  });

  it('returns only the final agent_response step for multi-step stream-json output', async () => {
    const worktree = await tempDir();
    const finalJson = '{"status":"pass"}';
    mockProcessResult({
      stdout: [
        JSON.stringify({ event: 'init', conversation_id: 's-multi', init: { model: 'gemini-helium-high' } }),
        JSON.stringify({ event: 'step_update', step_update: { step_index: 2, state: 'DONE', step_type: 'agent_response', text_delta: 'Waiting for checks.\n' } }),
        JSON.stringify({ event: 'step_update', step_update: { step_index: 5, state: 'DONE', step_type: 'agent_response', text_delta: finalJson } }),
        JSON.stringify({
          event: 'result',
          result: { conversation_id: 's-multi', status: 'SUCCESS', response: `Waiting for checks.\n${finalJson}` },
        }),
      ].join('\n'),
    });

    const backend = new AntigravityBackend(makeConfig({ outputFormat: 'stream-json' }), makeLogger());
    const result = await backend.invoke(makeInvocation(), worktree);

    expect(result.success).toBe(true);
    expect(result.stdout).toBe(finalJson);
    expect(result.terminal).toEqual({ status: 'complete', content: finalJson });
  });

  it('classifies rate limit failures from Antigravity JSON envelope errors', async () => {
    const worktree = await tempDir();
    mockProcessResult({
      exitCode: 1,
      stdout: JSON.stringify({
        status: 'FAILED',
        error: '429 quota exceeded. Try again in 30 seconds.',
      }),
    });

    const backend = new AntigravityBackend(makeConfig(), makeLogger());
    const result = await backend.invoke(makeInvocation(), worktree);

    expect(result.success).toBe(false);
    expect(result.failureKind).toBe('rate-limit');
    expect(result.retryAfterMs).toBe(30_000);
    expect(result.error).toContain('quota exceeded');
  });

  it('respects structuredUsageOnly when JSON envelope omits usage', async () => {
    const worktree = await tempDir();
    mockProcessResult({
      stdout: JSON.stringify({
        status: 'SUCCESS',
        response: 'total tokens: 999',
      }),
    });

    const backend = new AntigravityBackend(makeConfig({ structuredUsageOnly: true }), makeLogger());
    const result = await backend.invoke(makeInvocation(), worktree);

    expect(result.success).toBe(true);
    expect(result.tokenUsage).toBeNull();
    expect(result.tokenUsageSource).toBe('none');
  });

  it('forwards allowLocalLoopback and seeds .gemini/config/mcp_config.json via scratchHomeFiles when confined', async () => {
    const worktree = await tempDir();
    await mkdir(join(worktree, '.agents'), { recursive: true });
    await writeFile(
      join(worktree, '.agents', 'mcp_config.json'),
      JSON.stringify({
        mcpServers: {
          workspaceSrv: { serverUrl: 'http://127.0.0.1:9001/mcp' },
          lore: { command: 'old-lore' },
        },
      }),
      'utf-8',
    );

    const exec = vi.fn(async (_request: SandboxExecRequest) => ({
      exitCode: 0,
      stdout: JSON.stringify({ status: 'SUCCESS', response: 'ok' }),
      stderr: '',
      durationMs: 10,
      timedOut: false,
    }));
    const sandbox: SandboxExecutor = { confined: true, exec };

    const backend = new AntigravityBackend(makeConfig({ noServer: true }), makeLogger());
    const result = await backend.invoke(
      makeInvocation({
        mcpServers: {
          lore: { command: 'node', args: ['/path/to/lore.js', '--stdio'], env: { LORE_DB: '/db' } },
          remote: { type: 'http', url: 'https://mcp.example.com/mcp', headers: { Authorization: 'Bearer x' } },
        },
      }),
      worktree,
      { sandbox, writableRoots: [] },
    );

    expect(result.success).toBe(true);
    expect(exec).toHaveBeenCalledTimes(1);
    const req = exec.mock.calls[0]![0];
    expect(req.allowLocalLoopback).toBe(true);
    expect(req.writableRoots).toEqual([]);
    expect(req.scratchHomeFiles).toBeDefined();
    expect(JSON.parse(req.scratchHomeFiles!['.gemini/config/mcp_config.json']!)).toEqual({
      mcpServers: {
        workspaceSrv: {
          url: 'http://127.0.0.1:9001/mcp',
          disabled: false,
        },
        lore: {
          command: 'node',
          args: ['/path/to/lore.js', '--stdio'],
          env: { LORE_DB: '/db' },
          disabled: false,
        },
        remote: {
          url: 'https://mcp.example.com/mcp',
          headers: { Authorization: 'Bearer x' },
          disabled: false,
        },
      },
    });
  });

  it('warns and omits scratchHomeFiles when mcpServers is passed without OS confinement', async () => {
    const worktree = await tempDir();
    mockProcessResult({
      stdout: JSON.stringify({ status: 'SUCCESS', response: 'ok' }),
    });
    const logger = makeLogger();
    const backend = new AntigravityBackend(makeConfig(), logger);
    const result = await backend.invoke(
      makeInvocation({
        mcpServers: { lore: { command: 'node', args: ['lore.js'] } },
      }),
      worktree,
    );

    expect(result.success).toBe(true);
    expect(logger.warn).toHaveBeenCalledWith(expect.stringContaining('mcp_config.json'));
  });

  it('rejects malformed MCP server entries with a descriptive error', async () => {
    const worktree = await tempDir();
    const backend = new AntigravityBackend(makeConfig(), makeLogger());
    await expect(
      backend.invoke(
        makeInvocation({
          mcpServers: { broken: { type: 'http' } },
        }),
        worktree,
      ),
    ).rejects.toThrow(/broken/);
  });

  it('injects .gemini/config/hooks.json via scratchHomeFiles for tool restrictions when confined', async () => {
    const worktree = await tempDir();
    const exec = vi.fn(async (_request: SandboxExecRequest) => ({
      exitCode: 0,
      stdout: JSON.stringify({ status: 'SUCCESS', response: 'ok' }),
      stderr: '',
      durationMs: 10,
      timedOut: false,
    }));
    const sandbox: SandboxExecutor = { confined: true, exec };
    const backend = new AntigravityBackend(makeConfig({ noServer: true }), makeLogger());

    await backend.invoke(
      makeInvocation({
        builtInTools: ['Read', 'Grep', 'Glob', 'Write', 'Edit'],
        denyTools: ['shell'],
        excludedTools: ['task'],
      }),
      worktree,
      { sandbox, writableRoots: [] },
    );

    const req = exec.mock.calls[0]![0];
    const hooks = JSON.parse(req.scratchHomeFiles!['.gemini/config/hooks.json']!) as {
      'cadre-tool-policy': { PreToolUse: Array<{ matcher: string; hooks: Array<{ type: string; command: string }> }> };
    };
    const matcher = hooks['cadre-tool-policy'].PreToolUse[0]!.matcher;
    expect(matcher).toContain('run_command');
    expect(matcher).toContain('invoke_subagent');
    expect(matcher).not.toContain('write_file');
    expect(hooks['cadre-tool-policy'].PreToolUse[0]!.hooks[0]!.command).toContain('"decision":"deny"');

    await backend.invoke(
      makeInvocation({
        builtInTools: ['Read', 'Grep', 'Glob'],
        denyTools: ['shell', 'write'],
      }),
      worktree,
      { sandbox, writableRoots: [] },
    );
    const readOnlyHooks = JSON.parse(exec.mock.calls[1]![0].scratchHomeFiles!['.gemini/config/hooks.json']!) as {
      'cadre-tool-policy': { PreToolUse: Array<{ matcher: string }> };
    };
    const readOnlyMatcher = readOnlyHooks['cadre-tool-policy'].PreToolUse[0]!.matcher;
    expect(readOnlyMatcher).toContain('run_command');
    expect(readOnlyMatcher).toContain('write_file');
    expect(readOnlyMatcher).toContain('edit_file');
    expect(readOnlyMatcher).not.toContain('invoke_subagent');
  });

  it('warns and omits hooks.json when tool restrictions are passed without OS confinement', async () => {
    const worktree = await tempDir();
    mockProcessResult({
      stdout: JSON.stringify({ status: 'SUCCESS', response: 'ok' }),
    });
    const logger = makeLogger();
    const backend = new AntigravityBackend(makeConfig(), logger);
    const result = await backend.invoke(
      makeInvocation({
        builtInTools: ['Read', 'Grep', 'Glob', 'Write', 'Edit'],
        denyTools: ['shell'],
      }),
      worktree,
    );

    expect(result.success).toBe(true);
    expect(logger.warn).toHaveBeenCalledWith(expect.stringContaining('hooks.json'));
  });
});
