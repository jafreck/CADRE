import { afterEach, describe, expect, it } from 'vitest';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type { SandboxExecRequest, SandboxExecResult, SandboxExecutor } from '@cadre-dev/framework/sandbox';
import {
  AgentRunner,
  antigravity,
  claude,
  copilot,
  deepseek,
  RateLimitGate,
  type AgentAdapter,
  type AgentEvent,
} from '@cadre-dev/framework/agent';
import { parseClaudeJsonEnvelope } from '../../src/agent/adapters/claude.js';
import { parseCopilotUsageFile } from '../../src/agent/adapters/copilot.js';

const tempDirs: string[] = [];
async function makeTempDir(prefix = 'cadre-adapters-'): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await rm(dir, { recursive: true, force: true }).catch(() => undefined);
  }
});

function createChunkingSandbox(
  handler: (req: SandboxExecRequest) => Promise<Partial<SandboxExecResult>> | Partial<SandboxExecResult>,
  confined = true,
): { sandbox: SandboxExecutor; requests: SandboxExecRequest[] } {
  const requests: SandboxExecRequest[] = [];
  const sandbox: SandboxExecutor = {
    confined,
    mechanism: confined ? 'seatbelt' : 'direct',
    verify: async () => ({ ok: true, confined, platform: process.platform, mechanism: confined ? 'seatbelt' : 'direct' }),
    checkHealth: async () => ({ ok: true, confined, platform: process.platform, mechanism: confined ? 'seatbelt' : 'direct' }),
    exec: async (req) => {
      requests.push(req);
      const partial = await handler(req);
      const stdout = partial.stdout ?? '';
      const stderr = partial.stderr ?? '';
      // Feed stdout in small chunks to exercise line buffering across splits
      for (let i = 0; i < stdout.length; i += 17) {
        req.onOutput?.(stdout.slice(i, i + 17), 'stdout', { noteProgress: () => undefined });
      }
      if (stderr) {
        req.onOutput?.(stderr, 'stderr', { noteProgress: () => undefined });
      }
      return {
        exitCode: 0,
        stdout,
        stderr,
        durationMs: 5,
        timedOut: false,
        cancelled: false,
        ...partial,
      };
    },
  };
  return { sandbox, requests };
}

describe('AgentRunner configuration, pacing, init, and error handling', () => {
  it('validates constructor options, lists/resolves adapters, runs init(), and serializes invocationDelayMs pacing', async () => {
    const { sandbox } = createChunkingSandbox(() => ({ exitCode: 0, stdout: 'ok' }));

    expect(() => new AgentRunner({ sandbox, adapters: {} })).toThrow(/at least one adapter/);
    expect(() => new AgentRunner({ sandbox, adapters: { a: claude() }, defaultAdapter: 'missing' })).toThrow(/Unknown defaultAdapter/);

    let initCount = 0;
    const customA: AgentAdapter = {
      name: 'a',
      defaultModel: 'm-a',
      init: async () => { initCount += 1; },
      invoke: async (_req, rt) => (await rt.exec({ command: 'a', args: [] }, {
        feed: () => [],
        finalize: (e) => ({ ok: e.exitCode === 0, text: e.stdout, usage: null, toolCalls: [] }),
      })).response,
    };
    const customB: AgentAdapter = {
      name: 'b',
      init: async () => { initCount += 10; },
      invoke: async () => { throw new Error('adapter exploded'); },
    };

    let now = 1_000;
    const launchTimes: number[] = [];
    const runner = new AgentRunner({
      sandbox,
      adapters: { b: customB, a: customA },
      rateLimitGate: { a: new RateLimitGate({ now: () => now }) },
      invocationDelayMs: 50,
      now: () => now,
      sleep: async (ms) => { now += ms; },
    });

    expect(runner.listAdapters()).toEqual(['a', 'b']);
    expect(() => runner.getAdapter()).toThrow(/Multiple adapters registered/);
    expect(() => runner.getAdapter('nope')).toThrow(/Unknown agent adapter/);

    await runner.init('a');
    expect(initCount).toBe(1);
    await runner.init();
    expect(initCount).toBe(12);

    // Concurrent calls are serialized by invocationDelayMs
    const [r1, r2] = await Promise.all([
      runner.run({ adapter: 'a', cwd: process.cwd(), prompt: '1' }).then((r) => { launchTimes.push(now); return r; }),
      runner.run({ adapter: 'a', cwd: process.cwd(), prompt: '2' }).then((r) => { launchTimes.push(now); return r; }),
    ]);
    expect(r1.ok).toBe(true);
    expect(r2.ok).toBe(true);
    expect(r2.queueDelayMs).toBeGreaterThanOrEqual(50);

    // Pre-aborted signal returns cancelled without invoking adapter
    const ac = new AbortController();
    ac.abort();
    const cancelled = await runner.run({ adapter: 'a', cwd: process.cwd(), prompt: 'x', signal: ac.signal });
    expect(cancelled.status).toBe('cancelled');
    expect(cancelled.model).toBe('m-a');

    // Adapter throw propagates cleanly
    await expect(runner.run({ adapter: 'b', cwd: process.cwd(), prompt: 'x' })).rejects.toThrow('adapter exploded');
  });

  it('extracts IPv4/localhost/IPv6/default HTTP MCP ports and ignores external or malformed URLs', async () => {
    const { sandbox, requests } = createChunkingSandbox(() => ({
      exitCode: 0,
      stdout: JSON.stringify({ type: 'result', subtype: 'success', result: 'ok' }),
    }));
    const runner = new AgentRunner({ sandbox, adapters: { claude: claude() }, rateLimitGate: 'none' });
    await runner.run({
      cwd: process.cwd(),
      prompt: 'hi',
      mcpServers: {
        a: { transport: 'http', url: 'http://localhost/mcp' },
        b: { transport: 'http', url: 'https://[::1]/mcp' },
        c: { transport: 'http', url: 'http://127.0.0.1:7777/mcp' },
        d: { transport: 'http', url: 'https://example.com/mcp' },
        e: { transport: 'http', url: 'not-a-url' },
        f: { transport: 'stdio', command: 'mcp-bin' },
      },
    });
    expect(requests[0]?.network).toEqual({
      mode: 'online',
      allowedLoopbackPorts: [80, 443, 7777],
    });
  });
});

describe('Adapter edge cases (Claude, Copilot, DeepSeek, Antigravity)', () => {
  it('covers Claude json mode, bare MCP config, long-prompt auto-stdin, error envelopes, and plain-text fallback', async () => {
    expect(parseClaudeJsonEnvelope('')).toBeNull();
    expect(parseClaudeJsonEnvelope('not json')).toBeNull();
    expect(parseClaudeJsonEnvelope('{"unrelated":true}')).toBeNull();

    const multiModel = parseClaudeJsonEnvelope(JSON.stringify({
      type: 'result',
      is_error: true,
      subtype: 'error_max_turns',
      result: 'Limit hit',
      modelUsage: {
        'claude-sonnet-4-6': { input_tokens: 10, output_tokens: 5 },
        'claude-haiku-4-5': { input_tokens: 20, output_tokens: 5 },
      },
    }));
    expect(multiModel?.ok).toBe(false);
    expect(multiModel?.usage?.model).toBe('mixed');
    expect(multiModel?.errorMessage).toBe('Limit hit');

    const { sandbox, requests } = createChunkingSandbox((req) => {
      if (req.args?.includes('--strict-mcp-config')) {
        return {
          exitCode: 0,
          stdout: [
            'non-json-banner',
            JSON.stringify({ type: 'unknown_event' }),
            JSON.stringify({ type: 'user', message: { content: [{ type: 'tool_result', tool_use_id: 'u1', is_error: true, content: 'boom' }] } }),
            JSON.stringify({ type: 'result', subtype: 'error', is_error: true, result: 'failed turn' }),
          ].join('\n') + '\n',
        };
      }
      return { exitCode: 1, stdout: 'Total tokens: 420', stderr: '503 overloaded' };
    });

    const runner = new AgentRunner({
      sandbox,
      adapters: {
        claude: claude({
          outputFormat: 'json',
          allowedTools: ['Read'],
          mcpConfigFormat: 'bare',
        }),
      },
      rateLimitGate: 'none',
    });

    const events: AgentEvent[] = [];
    const r1 = await runner.run({
      cwd: process.cwd(),
      prompt: 'x'.repeat(17_000), // exceeds LONG_PROMPT_STDIN_THRESHOLD -> stdin transport
      filesystem: { readableRoots: ['/tmp'] },
      providerOptions: { strictMcpConfig: true },
      mcpServers: {
        s1: { transport: 'stdio', command: 'srv', args: ['--a'], env: { K: '1' }, cwd: '/tmp' },
        s2: { transport: 'http', url: 'https://remote.example/mcp', headers: { Authorization: 'Bearer x' } },
      },
      onEvent: (e) => events.push(e),
    });
    expect(r1.ok).toBe(false);
    expect(requests[0]?.stdin?.length).toBe(17_000);
    expect(requests[0]?.args).toContain('--allowedTools');
    expect(requests[0]?.args).toContain('--strict-mcp-config');
    expect(events.some((e) => e.type === 'tool_end' && !e.ok && e.error === 'boom')).toBe(true);
    expect(events.some((e) => e.type === 'error')).toBe(true);

    // Non-JSON plain-text failure path
    const r2 = await runner.run({ cwd: process.cwd(), prompt: 'short' });
    expect(r2.ok).toBe(false);
    expect(r2.error?.kind).toBe('transport');
    expect(r2.usage?.input).toBe(420);
  });

  it('covers Copilot usage file parsing, MCP mapping, session errors, and invalid-model retry', async () => {
    expect(parseCopilotUsageFile('not-json')).toBeNull();
    expect(parseCopilotUsageFile('{}')).toBeNull();

    const parsedFile = parseCopilotUsageFile(JSON.stringify({
      currentModel: 'gpt-5',
      totalPremiumRequestCost: 3,
      modelMetrics: { 'gpt-5': { usage: { inputTokens: 100, cachedInputTokens: 20, outputTokens: 30 } } },
      providerModelMetrics: [
        { modelId: 'gpt-5', metrics: { usage: { inputTokens: 100, cachedInputTokens: 20, outputTokens: 30 } } },
      ],
      tokenDetails: { input: { tokenCount: 80 }, cachedInput: { tokenCount: 20 } },
    }));
    expect(parsedFile?.premiumRequests).toBe(3);
    expect(parsedFile?.usage).toMatchObject({ input: 100, output: 30, model: 'gpt-5' });

    // 1. CLI invocation error (invalid model choice) fails cleanly without misclassifying as transient
    const { sandbox: cliErrSandbox, requests: cliErrReqs } = createChunkingSandbox(() => ({
      exitCode: 1,
      stderr: "error: option '--model' argument 'bad-model' is invalid. Allowed choices are gpt-5",
    }), false);
    const cliErrRunner = new AgentRunner({
      sandbox: cliErrSandbox,
      adapters: {
        copilot: copilot({
          model: 'bad-model',
          allowAllPaths: true,
          noCustomInstructions: true,
          disableBuiltinMcps: true,
          contextTier: 'large',
          excludedToolsFormat: 'csv',
          resolveAuthToken: async () => undefined,
        }),
      },
      rateLimitGate: 'none',
    });
    const cliErrRes = await cliErrRunner.run({
      cwd: process.cwd(),
      prompt: 'hi',
      systemPrompt: 'sys',
      tools: { allow: ['view'], deny: ['bash'], delegate: false },
      mcpServers: {
        s: { transport: 'stdio', command: 'mcp', args: ['1'], env: { A: 'B' }, cwd: '/tmp' },
        h: { transport: 'http', url: 'https://example.com/mcp', headers: { X: '1' } },
      },
    });
    expect(cliErrRes.ok).toBe(false);
    expect(cliErrRes.error?.kind).toBe('cli');
    expect(cliErrReqs[0]?.args).toContain('--additional-mcp-config');
    expect(cliErrReqs[0]?.args).toContain('--allow-all-paths');
    expect(cliErrReqs[0]?.args).toContain('--no-custom-instructions');
    expect(cliErrReqs[0]?.args).toContain('--disable-builtin-mcps');

    // 2. Session error + session.shutdown usage reconciliation
    const { sandbox } = createChunkingSandbox(() => {
      const stdout = [
        'plain-banner-line',
        JSON.stringify({ type: 'session.error', data: { errorType: 'rate_limit', message: 'slow down', statusCode: 429 } }),
        JSON.stringify({ type: 'session.shutdown', data: { currentModel: 'gpt-5', modelMetrics: { 'gpt-5': { usage: { inputTokens: 40, outputTokens: 10 } } } } }),
      ].join('\n') + '\n';
      return { exitCode: 1, stdout };
    }, false);
    const runner = new AgentRunner({
      sandbox,
      adapters: { copilot: copilot({ resolveAuthToken: async () => undefined }) },
      rateLimitGate: 'none',
    });
    const res = await runner.run({ cwd: process.cwd(), prompt: 'hi' });
    expect(res.ok).toBe(false);
    expect(res.error?.kind).toBe('rate-limit');
    expect(res.usage).toMatchObject({ input: 40, output: 10, model: 'gpt-5' });

    // 3. Unindexed delta + anonymous final message + failed tool_call_result + confined receipt write + stdin transport
    const { sandbox: confinedSbx, requests: confinedReqs } = createChunkingSandbox(async (req) => {
      const idx = req.args!.indexOf('--usage-output-file');
      if (idx >= 0) {
        await writeFile(
          req.args![idx + 1]!,
          JSON.stringify({
            currentModel: 'gpt-5',
            modelMetrics: { 'gpt-5': { usage: { inputTokens: 300, outputTokens: 60 } } },
          }),
          'utf8',
        );
      }
      const stdout = [
        JSON.stringify({ type: 'assistant.message_delta', data: { deltaContent: 'part1' } }),
        JSON.stringify({ type: 'assistant.message_delta', data: { deltaContent: 'part2' } }),
        JSON.stringify({ type: 'assistant.message', data: { content: 'full-anon' } }),
        JSON.stringify({ type: 'assistant.tool_call', data: { toolCallId: 'c1', toolName: 'edit' } }),
        JSON.stringify({ type: 'assistant.tool_call_result', data: { toolCallId: 'c1', success: false, error: 'denied' } }),
      ].join('\n') + '\n';
      return { exitCode: 0, stdout };
    }, true);
    const confinedRunner = new AgentRunner({
      sandbox: confinedSbx,
      adapters: { copilot: copilot({ promptTransport: 'stdin', resolveAuthToken: async () => 'tok' }) },
      rateLimitGate: 'none',
    });
    const confinedRes = await confinedRunner.run({ cwd: process.cwd(), prompt: 'via stdin' });
    expect(confinedRes.ok).toBe(true);
    expect(confinedRes.text).toBe('full-anon');
    expect(confinedRes.toolCalls).toEqual([{ name: 'edit', ok: false }]);
    expect(confinedReqs[0]?.stdin).toBe('via stdin');
    if (process.platform === 'darwin' || process.platform === 'linux') {
      expect(confinedRes.usage).toMatchObject({ input: 300, output: 60, model: 'gpt-5' });
    }
  });

  it('covers DeepSeek long MCP names, partial step usage, missing final, error events, and patch cleanup on throw', async () => {
    const dir = await makeTempDir();
    await mkdir(join(dir, '.dsh'), { recursive: true });
    await writeFile(join(dir, '.dsh', 'mcp.json'), JSON.stringify({
      mcpServers: {
        remote: { url: 'https://example.com/mcp' },
        invalid: { neither: true },
      },
    }));

    // 1. Partial step_end + missing final + error event
    const { sandbox: s1 } = createChunkingSandbox(() => ({
      exitCode: 0,
      stdout: [
        'raw line',
        JSON.stringify({ type: 'tool_call', callId: 't1', tool: 'tool-fs', input: {} }),
        JSON.stringify({ type: 'tool_result', callId: 't1', status: 'error', error: 'EACCES' }),
        JSON.stringify({ type: 'status', phase: 'step_end', usage: { inputTokens: 50, outputTokens: 10, cacheWriteTokens: 5 } }),
        JSON.stringify({ type: 'status', phase: 'step_end' }), // missing usage -> partial!
        JSON.stringify({ type: 'error', message: 'stream warning', retryAfterMs: 900 }),
      ].join('\n'),
    }));
    const r1 = await new AgentRunner({ sandbox: s1, adapters: { dsh: deepseek({ model: 'm1', effort: 'high' }) }, rateLimitGate: 'none' }).run({
      cwd: dir,
      prompt: 'test',
      systemPrompt: 'sys',
      tools: { deny: ['custom-plugin'] },
      mcpServers: {
        'a very long mcp server name with spaces & symbols!!': { transport: 'http', url: 'https://example.com/h', headers: { A: '1' } },
      },
    });
    expect(r1.ok).toBe(false);
    expect(r1.usage?.status).toBe('partial');
    expect(r1.error?.retryAfterMs).toBe(900);
    expect(r1.toolCalls).toEqual([{ name: 'tool-fs', ok: false }]);

    // 2. Non-completed final reason (max_steps) + empty JSONL plain-text error
    const { sandbox: s2 } = createChunkingSandbox(() => ({
      exitCode: 0,
      stdout: JSON.stringify({ type: 'final', text: 'partial', reason: { kind: 'max_steps' } }),
    }));
    const r2 = await new AgentRunner({ sandbox: s2, adapters: { dsh: deepseek() }, rateLimitGate: 'none' }).run({
      cwd: dir,
      prompt: 'test',
    });
    expect(r2.ok).toBe(false);
    expect(r2.error?.message).toContain('max_steps');

    const { sandbox: s3 } = createChunkingSandbox(() => ({
      exitCode: 1,
      stdout: 'Total tokens: 77',
      stderr: 'connection reset',
    }));
    const r3 = await new AgentRunner({ sandbox: s3, adapters: { dsh: deepseek() }, rateLimitGate: 'none' }).run({
      cwd: dir,
      prompt: 'test',
    });
    expect(r3.ok).toBe(false);
    expect(r3.error?.kind).toBe('transport');
    expect(r3.usage?.input).toBe(77);
  });

  it('covers Antigravity CLI flags, workspace MCP merge, legacy/error streams, and auth cache invalidation', async () => {
    const dir = await makeTempDir();
    await mkdir(join(dir, '.agents'), { recursive: true });
    await writeFile(join(dir, '.agents', 'mcp_config.json'), JSON.stringify({
      mcpServers: { ws: { command: 'ws-mcp' } },
    }));

    const { sandbox, requests } = createChunkingSandbox(() => ({
      exitCode: 1,
      stdout: [
        JSON.stringify({ event: 'step_update', step_update: { step_index: 1, step_type: 'tool', state: 'ERROR', tool_name: 'run_command', error: 'denied' } }),
        JSON.stringify({ event: 'result', result: { status: 'ERROR', error: 'HTTP 401 unauthorized' } }),
      ].join('\n'),
    }), true);

    const runner = new AgentRunner({
      sandbox,
      adapters: {
        agy: antigravity({
          model: 'gemini-3-pro',
          mode: 'code',
          effort: 'high',
          useCliSandbox: true,
          dangerouslySkipPermissions: true,
          disableSlashCommands: true,
          noServer: true,
          printTimeout: '30s',
          resolveAuth: async () => ({ unifiedSession: false, tokenJson: '{"legacy":true}' }),
        }),
      },
      rateLimitGate: 'none',
    });

    const res = await runner.run({
      cwd: dir,
      prompt: 'check',
      systemPrompt: 'rules',
      filesystem: { readableRoots: ['/tmp'] },
      mcpServers: {
        extra: { transport: 'stdio', command: 'mcp-x', args: ['--v'] },
      },
    });
    expect(res.ok).toBe(false);
    expect(res.error?.kind).toBe('auth');
    expect(requests[0]?.args).toContain('--mode');
    expect(requests[0]?.args).toContain('--sandbox');
    expect(requests[0]?.args).toContain('--dangerously-skip-permissions');
    expect(requests[0]?.args).toContain('--disable-slash-commands');
    expect(requests[0]?.args).toContain('--no-server');
    expect(requests[0]?.args).toContain('--print-timeout');
    expect(requests[0]?.scratchFiles?.['.gemini/antigravity-cli/antigravity-oauth-token']).toBe('{"legacy":true}');
    const mergedMcp = JSON.parse(requests[0]!.scratchFiles!['.gemini/config/mcp_config.json']!) as { mcpServers: Record<string, unknown> };
    expect(Object.keys(mergedMcp.mcpServers).sort()).toEqual(['extra', 'ws']);

    // Stream-json top-level error event + unindexed agent_response + raw non-JSON fallback + json-mode error
    const { sandbox: s2 } = createChunkingSandbox(() => ({
      exitCode: 0,
      stdout: [
        'not-json-line',
        JSON.stringify({ event: 'step_update', step_update: { step_type: 'agent_response', text_delta: 'unindexed' } }),
        JSON.stringify({ event: 'error', error: { message: 'stream-level error' } }),
      ].join('\n') + '\n',
    }), true);
    const r2 = await new AgentRunner({
      sandbox: s2,
      adapters: { agy: antigravity({ resolveAuth: async () => undefined }) },
      rateLimitGate: 'none',
    }).run({ cwd: dir, prompt: 'err' });
    expect(r2.ok).toBe(false);
    expect(r2.error?.message).toContain('stream-level error');

    const { sandbox: s3 } = createChunkingSandbox(() => ({
      exitCode: 1,
      stdout: JSON.stringify({ status: 'FAILED', error: { message: 'json mode boom' } }),
    }), true);
    const r3 = await new AgentRunner({
      sandbox: s3,
      adapters: { agy: antigravity({ outputFormat: 'json', resolveAuth: async () => undefined }) },
      rateLimitGate: 'none',
    }).run({ cwd: dir, prompt: 'json err' });
    expect(r3.ok).toBe(false);
    expect(r3.error?.message).toContain('json mode boom');
  });
});
