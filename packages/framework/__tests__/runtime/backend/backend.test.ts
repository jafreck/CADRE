import { describe, it, expect, vi, beforeEach } from 'vitest';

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

import {
  CopilotBackend,
  ClaudeBackend,
  isCopilotCliInvocationError,
  parseClaudeJsonEnvelope,
} from '../../../src/runtime/backend/backend.js';
import type { BackendRuntimeConfig, BackendLoggerLike, AgentBackend } from '../../../src/runtime/backend/contract.js';
import type { AgentInvocation } from '../../../src/runtime/context/types.js';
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
      copilot: { cliCommand: 'copilot', agentDir: '.github/agents' },
      claude: { cliCommand: 'claude' },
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
    config.agent.copilot = {
      ...config.agent.copilot,
      noCustomInstructions: true,
      disableBuiltinMcps: true,
      context: 'long_context',
    };
    backend = new CopilotBackend(config, logger);

    await backend.invoke(
      makeInvocation({
        prompt: 'Analyze the diff',
        systemPrompt: 'You are concise.',
        excludedTools: ['web_search', 'fetch'],
        denyTools: ['shell(git push)'],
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

  it('should forward inline prompt, systemPrompt, allowedTools, disallowedTools, and strictMcpConfig', async () => {
    mockProcessResult({ stdout: JSON.stringify({ result: 'done' }), exitCode: 0 });
    const config = makeConfig();
    config.agent.claude = { cliCommand: 'claude', strictMcpConfig: true };
    backend = new ClaudeBackend(config, logger);

    await backend.invoke(
      makeInvocation({
        prompt: 'Summarize changes',
        systemPrompt: 'Be terse.',
        allowedTools: ['Read', 'Grep'],
        disallowedTools: ['Bash'],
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
    config.agent.claude = {
      cliCommand: 'claude',
      mcpConfigFormat: 'wrapped',
      structuredUsageOnly: true,
    };
    backend = new ClaudeBackend(config, logger);

    const result = await backend.invoke(
      makeInvocation({
        prompt: 'Analyze',
        systemPrompt: 'System',
        builtInTools: ['Read', 'Grep'],
        strictMcpConfig: true,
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
  it('supports excludedToolsFormat=csv, promptSeparator, and structuredUsageOnly', async () => {
    mockProcessResult({ stdout: 'plain response without usage', exitCode: 0 });
    const config = makeConfig();
    config.agent.backend = 'copilot';
    config.agent.copilot = {
      cliCommand: 'copilot',
      excludedToolsFormat: 'csv',
      structuredUsageOnly: true,
    };
    const backend = new CopilotBackend(config, makeLogger());

    const result = await backend.invoke(
      makeInvocation({
        systemPrompt: 'STABLE',
        prompt: 'DYNAMIC',
        promptSeparator: '\n\n---\n\n',
        excludedTools: ['write', 'shell'],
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

describe('parseClaudeJsonEnvelope', () => {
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
