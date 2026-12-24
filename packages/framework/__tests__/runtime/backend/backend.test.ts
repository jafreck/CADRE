import { describe, it, expect, vi, beforeEach } from 'vitest';
import { ChildProcess } from 'node:child_process';
import { PassThrough } from 'node:stream';

vi.mock('../../../src/runtime/commands/exec.js', () => ({
  spawnProcess: vi.fn(),
  stripVSCodeEnv: vi.fn((env: Record<string, string | undefined>) => ({ ...env })),
  trackProcess: vi.fn(),
  killAllTrackedProcesses: vi.fn(),
  getTrackedProcessCount: vi.fn(() => 0),
  exec: vi.fn(),
  execShell: vi.fn(),
}));

vi.mock('node:fs/promises', () => ({
  writeFile: vi.fn(),
  readFile: vi.fn().mockRejectedValue(new Error('ENOENT')),
  unlink: vi.fn().mockResolvedValue(undefined),
  mkdir: vi.fn(),
  access: vi.fn().mockRejectedValue(new Error('not found')),
}));

import { CopilotBackend, isCopilotCliInvocationError } from '../../../src/runtime/backend/copilot-backend.js';
import { ClaudeBackend, parseClaudeJsonEnvelope } from '../../../src/runtime/backend/claude-backend.js';
import type { BackendRuntimeConfig, BackendLoggerLike, AgentBackend, PhysicalInvocationEvent } from '../../../src/runtime/backend/contract.js';
import type { AgentInvocation } from '../../../src/runtime/context/types.js';
import { AgentLauncher } from '../../../src/runtime/launcher/agent-launcher.js';
import type { SandboxExecRequest } from '../../../src/runtime/sandbox/types.js';
import { spawnProcess } from '../../../src/runtime/commands/exec.js';
import { readFile, unlink } from 'node:fs/promises';

const mockSpawnProcess = vi.mocked(spawnProcess);
const mockReadFile = vi.mocked(readFile);
const mockUnlink = vi.mocked(unlink);

function makeConfig(overrides: Partial<BackendRuntimeConfig> = {}): BackendRuntimeConfig {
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
    ...overrides,
  };
}

function makeLogger(): BackendLoggerLike {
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

function mockProcessResult(overrides: Record<string, unknown> = {}) {
  const result = {
    stdout: '',
    stderr: '',
    exitCode: 0,
    timedOut: false,
    ...overrides,
  };
  const child = { pid: 123 };
  mockSpawnProcess.mockReturnValue({
    promise: Promise.resolve(result),
    process: child,
  } as never);
  return result;
}

describe('isCopilotCliInvocationError', () => {
  it('should detect "no such agent:" error', () => {
    expect(isCopilotCliInvocationError('No such agent: foo')).toBe(true);
  });

  it('should detect "error: option" error', () => {
    expect(isCopilotCliInvocationError('error: option --bad is invalid')).toBe(true);
  });

  it('should detect "is invalid. allowed choices are" error', () => {
    expect(isCopilotCliInvocationError('value is invalid. Allowed choices are x, y')).toBe(true);
  });

  it('should detect "unknown option" error', () => {
    expect(isCopilotCliInvocationError('unknown option --foo')).toBe(true);
  });

  it('should return false for normal stderr output', () => {
    expect(isCopilotCliInvocationError('Processing...')).toBe(false);
  });

  it('should return false for empty string', () => {
    expect(isCopilotCliInvocationError('')).toBe(false);
  });
});

describe('CopilotBackend', () => {
  let backend: CopilotBackend;
  let logger: BackendLoggerLike;

  beforeEach(() => {
    vi.clearAllMocks();
    logger = makeLogger();
    backend = new CopilotBackend(makeConfig(), logger);
  });

  it('should have name "copilot"', () => {
    expect(backend.name).toBe('copilot');
  });

  it('should initialize without error', async () => {
    await expect(backend.init()).resolves.toBeUndefined();
    expect(logger.debug).toHaveBeenCalledWith(expect.stringContaining('CopilotBackend initialized'));
  });

  it('should invoke agent and return success result', async () => {
    mockProcessResult({ stdout: 'done', exitCode: 0 });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(true);
    expect(result.agent).toBe('code-writer');
    expect(result.exitCode).toBe(0);
    expect(result.timedOut).toBe(false);
    expect(logger.info).toHaveBeenCalledWith(
      expect.stringContaining('Launching agent (copilot)'),
      expect.any(Object),
    );
  });

  it('should return failure when exit code is non-zero', async () => {
    mockProcessResult({ exitCode: 1, stderr: 'some error' });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(false);
    expect(result.exitCode).toBe(1);
    expect(result.error).toContain('some error');
  });

  it('should return failure when timed out', async () => {
    mockProcessResult({ exitCode: null, timedOut: true, stderr: '' });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(false);
    expect(result.timedOut).toBe(true);
  });

  it('should detect copilot CLI invocation errors in stderr', async () => {
    mockProcessResult({ exitCode: 0, stderr: 'No such agent: code-writer' });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(false);
    expect(logger.error).toHaveBeenCalledWith(
      expect.stringContaining('not found in Copilot agent directory'),
      expect.any(Object),
    );
  });

  it('should use invocation timeout when provided', async () => {
    mockProcessResult();
    const invocation = makeInvocation({ timeout: 60_000 });

    await backend.invoke(invocation, '/tmp/worktree');

    expect(mockSpawnProcess).toHaveBeenCalledWith(
      'copilot',
      expect.any(Array),
      expect.objectContaining({ timeout: 60_000 }),
    );
  });

  it('should include model flag when configured', async () => {
    mockProcessResult();
    const config = makeConfig();
    config.agent.model = 'gpt-4o';
    backend = new CopilotBackend(config, logger);

    await backend.invoke(makeInvocation(), '/tmp/worktree');

    const args = mockSpawnProcess.mock.calls[0][1] as string[];
    expect(args).toContain('--model');
    expect(args).toContain('gpt-4o');
  });

  it('should include sessionId in args when provided', async () => {
    mockProcessResult();

    const result = await backend.invoke(
      makeInvocation({ sessionId: 'session-001' }),
      '/tmp/worktree',
    );

    expect(result.agent).toBe('code-writer');
  });

  it('should parse Copilot JSONL outputTokens, reconstruct stdout, preserve rawStdout, and expose premiumRequests', async () => {
    const jsonl = [
      JSON.stringify({ type: 'assistant.message', data: { messageId: 'm1', content: 'Hello ', outputTokens: 120 } }),
      JSON.stringify({ type: 'assistant.message_delta', data: { deltaContent: 'ignored' } }),
      JSON.stringify({ type: 'assistant.message', data: { messageId: 'm2', content: 'world', outputTokens: 380 } }),
      JSON.stringify({ type: 'result', exitCode: 0, usage: { premiumRequests: 2, totalApiDurationMs: 1200 } }),
    ].join('\n');
    mockProcessResult({ stdout: jsonl, exitCode: 0 });
    const config = makeConfig();
    config.agent.model = 'claude-sonnet-5.5';
    backend = new CopilotBackend(config, logger);

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(true);
    expect(result.stdout).toBe('Hello \nworld');
    expect(result.rawStdout).toBe(jsonl);
    expect(result.premiumRequests).toBe(2);
    expect(result.tokenUsage).toEqual({
      input: 0,
      output: 500,
      model: 'claude-sonnet-5.5',
      status: 'partial',
    });
  });

  it('should extract structured input/output/cachedInput tokens from Copilot JSONL result.usage when present', async () => {
    const jsonl = [
      JSON.stringify({ type: 'assistant.message', data: { content: 'Done', outputTokens: 200 } }),
      JSON.stringify({ type: 'result', exitCode: 0, usage: { inputTokens: 1000, outputTokens: 250, cachedInputTokens: 400, premiumRequests: 1 } }),
    ].join('\n');
    mockProcessResult({ stdout: jsonl, exitCode: 0 });

    const result = await backend.invoke(makeInvocation({ modelOverride: 'gpt-6.2-sol' }), '/tmp/worktree');

    expect(result.tokenUsage).toEqual({
      input: 1000,
      output: 250,
      cachedInput: 400,
      model: 'gpt-6.2-sol',
      status: 'complete',
    });
    expect(result.premiumRequests).toBe(1);
    const args = mockSpawnProcess.mock.calls[0][1] as string[];
    expect(args).toContain('--model');
    expect(args).toContain('gpt-6.2-sol');
  });

  it('should pass --usage-output-file, parse full Copilot CLI usage JSON, and clean up the temp file', async () => {
    const usageJson = JSON.stringify({
      totalPremiumRequestCost: 1,
      currentModel: 'gpt-6.1-sol',
      modelMetrics: {
        'gpt-6.1-sol': {
          usage: {
            inputTokens: 20398,
            outputTokens: 44,
            cacheReadTokens: 17336,
            cacheWriteTokens: 3056,
            reasoningTokens: 0,
          },
        },
      },
    });
    mockReadFile.mockResolvedValueOnce(usageJson as never);
    mockProcessResult({
      stdout: [
        JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'm1', deltaContent: 'OK' } }),
        JSON.stringify({ type: 'assistant.message', data: { messageId: 'm1', content: 'OK', outputTokens: 5 } }),
        JSON.stringify({ type: 'result', exitCode: 0, usage: { premiumRequests: 1 } }),
      ].join('\n'),
      exitCode: 0,
    });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    const args = mockSpawnProcess.mock.calls[0][1] as string[];
    const usageIdx = args.indexOf('--usage-output-file');
    expect(usageIdx).toBeGreaterThanOrEqual(0);
    const usageFilePath = args[usageIdx + 1];
    expect(mockReadFile).toHaveBeenCalledWith(usageFilePath, 'utf-8');
    expect(mockUnlink).toHaveBeenCalledWith(usageFilePath);
    expect(result.stdout).toBe('OK');
    expect(result.premiumRequests).toBe(1);
    expect(result.tokenUsage).toEqual({
      input: 20398,
      output: 44,
      byModel: { 'gpt-6.1-sol': { input: 20398, output: 44, cachedInput: 17336, cacheWriteInput: 3056 } },
      cachedInput: 17336,
      cacheWriteInput: 3056,
      model: 'gpt-6.1-sol',
      status: 'complete',
    });
  });

  it('retains the lower bound of a one-sided receipt and output-only stream together', async () => {
    mockReadFile.mockResolvedValueOnce('{"modelMetrics":{"m":{"usage":{"inputTokens":100}}}}' as never);
    mockProcessResult({ stdout: '{"type":"result","exitCode":0,"usage":{"outputTokens":20}}', exitCode: 0 });
    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');
    expect(result.tokenUsage).toMatchObject({ input: 100, output: 20, status: 'partial' });
  });

  it('should retry without --usage-output-file when an older Copilot CLI rejects the option', async () => {
    mockSpawnProcess
      .mockReturnValueOnce({
        promise: Promise.resolve({
          stdout: '',
          stderr: "error: unknown option '--usage-output-file'",
          exitCode: 1,
          timedOut: false,
        }),
        process: { pid: 1 },
      } as never)
      .mockReturnValueOnce({
        promise: Promise.resolve({
          stdout: JSON.stringify({ type: 'assistant.message', data: { messageId: 'm1', content: 'ok', outputTokens: 12 } }),
          stderr: '',
          exitCode: 0,
          timedOut: false,
        }),
        process: { pid: 2 },
      } as never);

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(true);
    expect(mockSpawnProcess).toHaveBeenCalledTimes(2);
    expect(mockSpawnProcess.mock.calls[0][1]).toContain('--usage-output-file');
    expect(mockSpawnProcess.mock.calls[1][1]).not.toContain('--usage-output-file');
  });

  it('should forward modelOverride and streaming/abort options to spawnProcess', async () => {
    mockProcessResult();
    const config = makeConfig();
    config.agent.model = 'default-model';
    backend = new CopilotBackend(config, logger);
    const onData = vi.fn();
    const controller = new AbortController();

    await backend.invoke(
      makeInvocation({ modelOverride: 'override-model' }),
      '/tmp/worktree',
      { onData, signal: controller.signal },
    );

    const [, args, spawnOpts] = mockSpawnProcess.mock.calls[0];
    expect(args[args.indexOf('--model') + 1]).toBe('override-model');
    expect(spawnOpts).toMatchObject({ onData, signal: controller.signal });
  });

  it('should support inline prompt, systemPrompt, tool restrictions, and Copilot CLI options', async () => {
    mockProcessResult({ stdout: 'ok', exitCode: 0 });
    const config = makeConfig();
    config.agent.backends = {
      ...config.agent.backends,
      copilot: {
        ...config.agent.backends?.copilot,
        noCustomInstructions: true,
        disableBuiltinMcps: true,
        context: 'long_context',
      },
    };
    backend = new CopilotBackend(config, logger);

    await backend.invoke(
      makeInvocation({
        prompt: 'Analyze the diff',
        systemPrompt: 'You are concise.',
        toolPolicy: {
          exclude: ['web_search', 'fetch'],
          deny: ['shell(git push)'],
        },
      }),
      '/tmp/worktree',
    );

    const args = mockSpawnProcess.mock.calls[0][1] as string[];
    expect(args).not.toContain('--agent');
    expect(args[args.indexOf('-p') + 1]).toBe('You are concise.\n\nAnalyze the diff');
    expect(args).toContain('--no-custom-instructions');
    expect(args).toContain('--disable-builtin-mcps');
    expect(args[args.indexOf('--context') + 1]).toBe('long_context');
    expect(args).toContain('--excluded-tools=web_search');
    expect(args).toContain('--excluded-tools=fetch');
    expect(args).toContain('--deny-tool=shell(git push)');
  });

  it('should classify rate-limit and transport failures with retryAfterMs from JSONL sessionErrors and stderr', async () => {
    const rateLimitJsonl = [
      JSON.stringify({
        type: 'session.error',
        data: { errorType: 'rate_limit', statusCode: 429, message: 'Too many requests, retry after 12s' },
      }),
    ].join('\n');
    mockProcessResult({ stdout: rateLimitJsonl, stderr: '', exitCode: 1 });

    const rateResult = await backend.invoke(makeInvocation(), '/tmp/worktree');
    expect(rateResult.success).toBe(false);
    expect(rateResult.failureKind).toBe('rate-limit');
    expect(rateResult.retryAfterMs).toBe(12_000);

    mockProcessResult({ stdout: '', stderr: 'Error: fetch failed ECONNRESET', exitCode: 1 });
    const transportResult = await backend.invoke(makeInvocation(), '/tmp/worktree');
    expect(transportResult.success).toBe(false);
    expect(transportResult.failureKind).toBe('transport');
  });
});

describe('ClaudeBackend', () => {
  let backend: ClaudeBackend;
  let logger: BackendLoggerLike;

  beforeEach(() => {
    vi.clearAllMocks();
    logger = makeLogger();
    backend = new ClaudeBackend(makeConfig(), logger);
  });

  it('should have name "claude"', () => {
    expect(backend.name).toBe('claude');
  });

  it('should initialize without error', async () => {
    await expect(backend.init()).resolves.toBeUndefined();
    expect(logger.debug).toHaveBeenCalledWith(expect.stringContaining('ClaudeBackend initialized'));
  });

  it('should invoke agent and return success result', async () => {
    mockProcessResult({ stdout: '{"result": "ok"}', exitCode: 0 });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(true);
    expect(result.agent).toBe('code-writer');
  });

  it('should return failure when exit code is non-zero', async () => {
    mockProcessResult({ exitCode: 1, stderr: 'claude error' });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(false);
    expect(result.error).toContain('claude error');
  });

  it('should parse structured JSON token usage and result text from stdout', async () => {
    const jsonOutput = JSON.stringify({
      result: 'ok',
      usage: {
        input_tokens: 100,
        output_tokens: 50,
        cache_read_input_tokens: 40,
        cache_creation_input_tokens: 10,
      },
    });
    mockProcessResult({ stdout: jsonOutput, exitCode: 0 });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');

    expect(result.success).toBe(true);
    expect(result.stdout).toBe('ok');
    expect(result.rawStdout).toBe(jsonOutput);
    expect(result.tokenUsage).toEqual({
      input: 150,
      freshInput: 100,
      output: 50,
      cachedInput: 40,
      cacheWriteInput: 10,
      model: 'unknown',
      status: 'complete',
    });
  });

  it('should include model flag when configured', async () => {
    mockProcessResult();
    const config = makeConfig();
    config.agent.model = 'claude-sonnet-4-20250514';
    backend = new ClaudeBackend(config, logger);

    await backend.invoke(makeInvocation(), '/tmp/worktree');

    const args = mockSpawnProcess.mock.calls[0][1] as string[];
    expect(args).toContain('--model');
    expect(args).toContain('claude-sonnet-4-20250514');
  });

  it('should use --output-format json flag', async () => {
    mockProcessResult();

    await backend.invoke(makeInvocation(), '/tmp/worktree');

    const args = mockSpawnProcess.mock.calls[0][1] as string[];
    expect(args).toContain('--output-format');
    expect(args).toContain('json');
  });

  it('should prefer invocation.modelOverride over config default model and forward options', async () => {
    mockProcessResult();
    const config = makeConfig();
    config.agent.model = 'claude-sonnet-5';
    backend = new ClaudeBackend(config, logger);
    const onData = vi.fn();

    await backend.invoke(
      makeInvocation({ modelOverride: 'claude-opus-5.5' }),
      '/tmp/worktree',
      { onData },
    );

    const [, args, spawnOpts] = mockSpawnProcess.mock.calls[0];
    expect(args[args.indexOf('--model') + 1]).toBe('claude-opus-5.5');
    expect(spawnOpts).toMatchObject({ onData });
  });

  it('should forward inline prompt, systemPrompt, toolPolicy allow/deny, and strictMcpConfig', async () => {
    mockProcessResult({ stdout: JSON.stringify({ result: 'done' }), exitCode: 0 });
    const config = makeConfig();
    config.agent.backends = {
      ...config.agent.backends,
      claude: { cliCommand: 'claude', strictMcpConfig: true },
    };
    backend = new ClaudeBackend(config, logger);

    await backend.invoke(
      makeInvocation({
        prompt: 'Summarize changes',
        systemPrompt: 'Be terse.',
        toolPolicy: {
          allow: ['Read', 'Grep'],
          deny: ['Bash'],
        },
      }),
      '/tmp/worktree',
    );

    const args = mockSpawnProcess.mock.calls[0][1] as string[];
    expect(args[args.indexOf('-p') + 1]).toBe('Summarize changes');
    expect(args[args.indexOf('--append-system-prompt') + 1]).toBe('Be terse.');
    expect(args[args.indexOf('--allowedTools') + 1]).toBe('Read,Grep');
    expect(args[args.indexOf('--disallowedTools') + 1]).toBe('Bash');
    expect(args).toContain('--strict-mcp-config');
  });

  it('should treat Claude JSON envelope is_error or subtype=error as failure even with exitCode 0', async () => {
    const errEnvelope = JSON.stringify({
      type: 'result',
      subtype: 'error',
      is_error: true,
      result: 'Rate limit exceeded; retry after 5s',
      usage: { input_tokens: 10, output_tokens: 0 },
    });
    mockProcessResult({ stdout: errEnvelope, exitCode: 0 });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree');
    expect(result.success).toBe(false);
    expect(result.error).toContain('Rate limit exceeded');
    expect(result.failureKind).toBe('rate-limit');
    expect(result.retryAfterMs).toBe(5_000);
    expect(result.rawStdout).toBe(errEnvelope);
  });

  it('supports builtInTools, per-invocation strictMcpConfig, wrapped mcpConfigFormat, and structuredUsageOnly', async () => {
    mockProcessResult({ stdout: JSON.stringify({ result: 'done' }), exitCode: 0 });
    const config = makeConfig();
    config.agent.backends = {
      ...config.agent.backends,
      claude: {
        cliCommand: 'claude',
        mcpConfigFormat: 'wrapped',
        structuredUsageOnly: true,
      },
    };
    backend = new ClaudeBackend(config, logger);

    const result = await backend.invoke(
      makeInvocation({
        prompt: 'Analyze',
        systemPrompt: 'System',
        toolPolicy: { builtIn: ['Read', 'Grep'] },
        backendOptions: { claude: { strictMcpConfig: true } },
        mcpServers: { lore: { command: 'lore', args: ['mcp'] } },
      }),
      '/tmp/worktree',
    );

    const args = mockSpawnProcess.mock.calls[0][1] as string[];
    expect(args[args.indexOf('--tools') + 1]).toBe('Read,Grep');
    expect(args).toContain('--strict-mcp-config');
    expect(JSON.parse(args[args.indexOf('--mcp-config') + 1])).toEqual({
      mcpServers: { lore: { command: 'lore', args: ['mcp'] } },
    });
    expect(result.tokenUsage).toBeNull();
    expect(result.tokenUsageSource).toBe('none');
  });

  it('marks invocation cancelled when AbortSignal is aborted', async () => {
    const ac = new AbortController();
    ac.abort(new Error('user cancel'));
    mockProcessResult({ stdout: '', stderr: '', exitCode: null });

    const result = await backend.invoke(makeInvocation(), '/tmp/worktree', { signal: ac.signal });
    expect(result.success).toBe(false);
    expect(result.cancelled).toBe(true);
    expect(result.error).toBe('Agent invocation cancelled');
  });
});

describe('CopilotBackend extensions', () => {
  it('pipes inline input on direct launches and leaves argv and environment defaults intact on the next call', async () => {
    const child = new ChildProcess();
    const input = new PassThrough();
    child.stdin = input;
    mockSpawnProcess.mockClear().mockReturnValueOnce({
      promise: Promise.resolve({ stdout: '', stderr: '', exitCode: 0, signal: null, timedOut: false, duration: 1 }),
      process: child,
    });
    const backend = new CopilotBackend(makeConfig(), makeLogger());
    const prompt = '例\n'.repeat(50_000);
    await backend.invoke(makeInvocation({
      prompt, systemPrompt: 'prefix', promptSeparator: '\r\n',
      backendOptions: { copilot: { promptTransport: 'stdin' } },
    }), '/work', { env: { INPUT_FOLDER: '/input' } });
    expect(input.writableEnded).toBe(true);
    expect(input.read()).toEqual(Buffer.from(`prefix\r\n${prompt}`));
    const [, args, opts] = mockSpawnProcess.mock.calls[0];
    expect(args).not.toContain('-p');
    expect(args.join(' ')).not.toContain('prefix');
    expect(opts?.env).toMatchObject({ INPUT_FOLDER: '/input', CADRE_WORK_ITEM_ID: '42' });

    mockProcessResult();
    await backend.invoke(makeInvocation({ prompt: 'default', systemPrompt: '' }), '/work');
    expect(mockSpawnProcess.mock.calls[1][1].slice(0, 2)).toEqual(['-p', 'default']);
    expect(mockSpawnProcess.mock.calls[1][2]?.env?.INPUT_FOLDER).toBe(process.env.INPUT_FOLDER);
  });

  it('supports excludedToolsFormat=csv, promptSeparator, and structuredUsageOnly', async () => {
    mockProcessResult({ stdout: 'plain response without usage', exitCode: 0 });
    const config = makeConfig();
    config.agent.backend = 'copilot';
    config.agent.backends = {
      ...config.agent.backends,
      copilot: {
        cliCommand: 'copilot',
        excludedToolsFormat: 'csv',
        structuredUsageOnly: true,
      },
    };
    const backend = new CopilotBackend(config, makeLogger());

    const result = await backend.invoke(
      makeInvocation({
        systemPrompt: 'STABLE',
        prompt: 'DYNAMIC',
        promptSeparator: '\n\n---\n\n',
        toolPolicy: { exclude: ['write', 'shell'] },
      }),
      '/tmp/worktree',
    );

    const args = mockSpawnProcess.mock.calls[0][1] as string[];
    expect(args[args.indexOf('-p') + 1]).toBe('STABLE\n\n---\n\nDYNAMIC');
    expect(args).toContain('--excluded-tools=write,shell');
    expect(result.tokenUsage).toBeNull();
    expect(result.tokenUsageSource).toBe('none');
  });
});

describe('physical invocation lifecycle', () => {
  const unsupported = {
    exitCode: 1, stdout: '', stderr: "error: unknown option '--usage-output-file'\nprivate details", durationMs: 1, timedOut: false,
  };
  const success = { exitCode: 0, stdout: '', stderr: '', durationMs: 2, timedOut: false };

  it('awaits each reservation and settlement around the fallback without changing bytes or grants', async () => {
    const launcher = new AgentLauncher(makeConfig({
      agent: {
        backend: 'copilot',
        backends: {
          copilot: { allowAllTools: true, effort: 'high', context: 'default', structuredUsageOnly: true },
        },
      },
    }), makeLogger());
    const requests: SandboxExecRequest[] = [];
    const order: string[] = [];
    const events: PhysicalInvocationEvent[] = [];
    const stdout = [
      { type: 'assistant.message', data: { content: 'working' } },
      { type: 'assistant.message', data: { content: ' done\n', model: 'observed' } },
      { type: 'result', data: { exitCode: 0, usage: { inputTokens: 7, outputTokens: 2 } } },
    ].map(event => JSON.stringify(event)).join('\n');
    const isProgressChunk = vi.fn(() => true);
    const roots = ['/source', '/input dir'];
    const result = await launcher.launchAgent(makeInvocation({
      systemPrompt: '前\n', prompt: '\n後 ', promptSeparator: '', effort: 'medium', modelOverride: 'requested',
      backendOptions: { copilot: { promptTransport: 'stdin', context: 'long_context' } },
      toolPolicy: { builtIn: ['view', 'grep'], allow: ['read'], deny: ['shell', 'write'], exclude: ['task'] },
      addDirs: roots,
    }), '/work', {
      writableRoots: [], readableRoots: roots, env: { SOURCE_FOLDER: roots[0], INPUT_FOLDER: undefined },
      progressTimeoutMs: 1200, isProgressChunk,
      async onInvocation(event) {
        await Promise.resolve();
        events.push(event);
        order.push(event.phase);
      },
      sandbox: {
        confined: false,
        async exec(request) {
          requests.push(request);
          order.push('exec');
          return requests.length === 1 ? unsupported : { ...success, stdout };
        },
      },
    });
    expect(order).toEqual(['before', 'exec', 'after', 'before', 'exec', 'after']);
    expect(events).toMatchObject([
      { phase: 'before', reason: 'initial' },
      { phase: 'after', result: { success: false, tokenUsage: null },
        fallback: { reason: 'unsupported-usage-output-file', message: 'Copilot CLI rejected --usage-output-file' } },
      { phase: 'before', reason: 'unsupported-usage-output-file' },
      { phase: 'after', result, fallback: undefined },
    ]);
    expect(requests[0].args).toContain('--usage-output-file');
    expect(requests[1].args).not.toContain('--usage-output-file');
    for (const request of requests) {
      expect(request).toMatchObject({
        stdin: '前\n\n後 ', env: { SOURCE_FOLDER: '/source', INPUT_FOLDER: undefined, CADRE_WORK_ITEM_ID: '42' },
        readableRoots: roots, writableRoots: [], progressTimeoutMs: 1200, isProgressChunk,
      });
      expect(request.args).toEqual(expect.arrayContaining([
        '--available-tools', 'view', 'grep', '--allow-tool=read', '--deny-tool=shell', '--deny-tool=write', '--excluded-tools=task',
        '--context', 'long_context', '--reasoning-effort', 'medium', '--model', 'requested',
      ]));
      expect(request.args?.flatMap((arg, i, args) => arg === '--add-dir' ? [args[i + 1]] : [])).toEqual(roots);
      for (const flag of ['--allow-all-tools', '-p', '--agent', '--effort', 'default']) expect(request.args).not.toContain(flag);
    }
    expect(result).toMatchObject({
      terminal: { status: 'complete', content: ' done\n' }, observedModel: 'observed',
      tokenUsage: { input: 7, output: 2 }, stdout: 'working\n done\n',
    });
  });

  it.each(['initial', 'unsupported-usage-output-file'])('does not execute or settle a refused %s reservation', async reason => {
    const refusal = new Error('refused');
    const exec = vi.fn(async () => unsupported);
    const events: string[] = [];
    await expect(new CopilotBackend(makeConfig(), makeLogger()).invoke(makeInvocation(), '/work', {
      sandbox: { confined: false, exec },
      async onInvocation(event) {
        events.push(event.phase);
        if (event.phase === 'before' && event.reason === reason) throw refusal;
      },
    })).rejects.toBe(refusal);
    expect(exec).toHaveBeenCalledTimes(reason === 'initial' ? 0 : 1);
    expect(events).toEqual(reason === 'initial' ? ['before'] : ['before', 'after', 'before']);
  });

  it('reports a thrown execution failure exactly once and preserves the cause', async () => {
    const cause = new Error('sandbox unavailable');
    const onInvocation = vi.fn();
    await expect(new ClaudeBackend(makeConfig(), makeLogger()).invoke(makeInvocation(), '/work', {
      sandbox: { confined: false, async exec() { throw cause; } }, onInvocation,
    })).rejects.toBe(cause);
    expect(onInvocation.mock.calls).toEqual([
      [{ phase: 'before', reason: 'initial' }],
      [{ phase: 'error', reason: 'initial', cause }],
    ]);
  });

  it('does not start a process if cancellation arrives during an accepted reservation', async () => {
    const controller = new AbortController();
    const cause = new Error('cancelled');
    const events: PhysicalInvocationEvent[] = [];
    const exec = vi.fn(async () => success);
    await expect(new ClaudeBackend(makeConfig(), makeLogger()).invoke(makeInvocation(), '/work', {
      signal: controller.signal, sandbox: { confined: false, exec },
      async onInvocation(event) {
        events.push(event);
        if (event.phase === 'before') controller.abort(cause);
      },
    })).rejects.toBe(cause);
    expect(exec).not.toHaveBeenCalled();
    expect(events).toEqual([{ phase: 'before', reason: 'initial' }, { phase: 'error', reason: 'initial', cause }]);
  });

  it('keeps Claude prompts separate, forwards scoped grants and reports actual provider metadata', async () => {
    const exec = vi.fn(async (_request: SandboxExecRequest) => ({
      ...success, stdout: JSON.stringify({ result: 'final', model: 'actual', total_cost_usd: 0.015 }),
    }));
    const result = await new ClaudeBackend(makeConfig(), makeLogger()).invoke(makeInvocation({
      systemPrompt: 'prefix', prompt: 'suffix', promptSeparator: '', effort: 'low', modelOverride: 'chosen',
      toolPolicy: { builtIn: ['Read'], allow: ['Read'] },
      addDirs: ['/source'],
      backendOptions: { copilot: { promptTransport: 'stdin' } },
    }), '/work', { sandbox: { confined: false, exec }, env: { SOURCE_FOLDER: '/source' } });
    const request = exec.mock.calls[0][0];
    expect(request.env?.SOURCE_FOLDER).toBe('/source');
    expect(request.stdin).toBeUndefined();
    expect(request.args).toEqual([
      '-p', 'suffix', '--append-system-prompt', 'prefix', '--effort', 'low', '--add-dir', '/source',
      '--tools', 'Read', '--allowedTools', 'Read', '--output-format', 'json', '--model', 'chosen',
    ]);
    expect(result).toMatchObject({
      terminal: { status: 'complete', content: 'final' }, observedModel: 'actual', providerCostUsd: 0.015,
    });
  });
});

describe('parseClaudeJsonEnvelope', () => {
  it.each([
    ['plain text', 'incomplete'],
    ['{"type":"message","result":"wrong type"}', 'incomplete'],
    ['{"subtype":"pending","result":"pending"}', 'incomplete'],
    ['{"is_error":0,"result":"bad flag"}', 'incomplete'],
    ['{"result":42}', 'incomplete'],
    ['{"result":"bad","error":"failed"}', 'error'],
    ['{"result":"bad","is_error":true}', 'error'],
    ['{"result":"bad","subtype":"error_max_turns"}', 'error'],
  ])('exposes strict status for %s independently of legacy stdout handling', async (stdout, status) => {
    mockProcessResult({ stdout });
    const result = await new ClaudeBackend(makeConfig(), makeLogger()).invoke(makeInvocation(), '/work');
    expect(result.terminal).toEqual({ status });
    if (stdout === 'plain text') expect(result).toMatchObject({ success: true, stdout });
  });

  it('retains usage and zero cost on invalid content without reporting the requested model as observed', () => {
    const parsed = parseClaudeJsonEnvelope('{"result":null,"total_cost_usd":0,"usage":{"input_tokens":5}}', 'requested');
    expect(parsed).toMatchObject({ terminal: { status: 'incomplete' }, tokenUsage: { input: 5 }, providerCostUsd: 0 });
    expect(parsed?.observedModel).toBeUndefined();
    expect(parseClaudeJsonEnvelope('{"result":"ok","total_cost_usd":-1}')?.providerCostUsd).toBeUndefined();
  });

  it('preserves disjoint per-model fresh and cache buckets even when aggregate usage is empty', () => {
    const parsed = parseClaudeJsonEnvelope(JSON.stringify({
      usage: {}, modelUsage: {
        small: { inputTokens: 10, cacheReadInputTokens: 5, cacheCreationInputTokens: 3, outputTokens: 1 },
        large: { inputTokens: 12, outputTokens: 4 },
      },
    }));
    expect(parsed?.tokenUsage).toEqual({
      input: 30, freshInput: 22, cachedInput: 5, cacheWriteInput: 3, output: 5, model: 'mixed', status: 'complete',
      byModel: { small: { input: 18, cachedInput: 5, cacheWriteInput: 3, output: 1 }, large: { input: 12, output: 4 } },
    });
  });

  it('reports absent versus one-sided usage and preserves trustworthy aggregate-only counts', () => {
    expect(parseClaudeJsonEnvelope('{"usage":{}}')?.tokenUsage).toBeNull();
    expect(parseClaudeJsonEnvelope('{"usage":{"input_tokens":-1,"output_tokens":5}}')?.tokenUsage)
      .toMatchObject({ input: 0, output: 5, status: 'partial' });
    expect(parseClaudeJsonEnvelope('{"usage":{"input_tokens":8,"output_tokens":3},"modelUsage":{"m":{"inputTokens":2}}}')?.tokenUsage)
      .toMatchObject({ input: 8, output: 3, status: 'complete', byModel: { m: { input: 2, output: 0 }, unknown: { input: 6, output: 3 } } });
    expect(parseClaudeJsonEnvelope('{"usage":{"cache_read_input_tokens":100},"modelUsage":{"m":{"inputTokens":10,"outputTokens":4}}}')?.tokenUsage)
      .toMatchObject({ input: 110, output: 4, cachedInput: 100, status: 'partial' });
  });

  it('returns null for non-JSON or unrelated JSON objects', () => {
    expect(parseClaudeJsonEnvelope('')).toBeNull();
    expect(parseClaudeJsonEnvelope('plain text')).toBeNull();
    expect(parseClaudeJsonEnvelope('{"foo": 1}')).toBeNull();
  });

  it('parses result, model, error flags, and structured TokenUsageDetail', () => {
    const parsed = parseClaudeJsonEnvelope(
      JSON.stringify({
        type: 'result',
        subtype: 'success',
        is_error: false,
        result: 'hello',
        model: 'claude-sonnet-4.6',
        usage: {
          input_tokens: 200,
          output_tokens: 80,
          cache_read_input_tokens: 500,
          cache_creation_input_tokens: 100,
        },
      }),
    );

    expect(parsed).toEqual({
      terminal: { status: 'complete', content: 'hello' },
      observedModel: 'claude-sonnet-4.6',
      result: 'hello',
      isError: false,
      model: 'claude-sonnet-4.6',
      tokenUsage: {
        input: 800,
        freshInput: 200,
        output: 80,
        cachedInput: 500,
        cacheWriteInput: 100,
        model: 'claude-sonnet-4.6',
        status: 'complete',
      },
    });
  });
});
