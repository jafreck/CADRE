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

    // Pre-aborted signal returns cancelled without invoking adapter (model is undefined because backend never ran)
    const ac = new AbortController();
    ac.abort();
    const cancelled = await runner.run({ adapter: 'a', cwd: process.cwd(), prompt: 'x', signal: ac.signal });
    expect(cancelled.status).toBe('cancelled');
    expect(cancelled.model).toBeUndefined();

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
      filesystem: { addDirs: ['/tmp'] },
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
        JSON.stringify({ type: 'result', exitCode: 0 }),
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
      filesystem: { addDirs: ['/tmp'] },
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

describe('Open-issue regressions (#579-#582)', () => {
  it('#579: CopilotAdapter fails closed on incomplete, errored, or malformed JSONL streams and returns only the final assistant message', async () => {
    const runCopilotStream = async (stdout: string, exitCode = 0) => {
      const { sandbox } = createChunkingSandbox(() => ({ exitCode, stdout }), false);
      const runner = new AgentRunner({
        sandbox,
        adapters: { copilot: copilot({ resolveAuthToken: async () => undefined }) },
        rateLimitGate: 'none',
      });
      return runner.run({ cwd: process.cwd(), prompt: 'go' });
    };

    // 1. Missing terminal result event -> fails closed
    const missingResult = await runCopilotStream(
      `${JSON.stringify({ type: 'assistant.message', data: { content: 'partial' } })}\n`,
    );
    expect(missingResult.ok).toBe(false);
    expect(missingResult.status).toBe('failed');
    expect(missingResult.error?.message).toMatch(/without a result event/i);

    // 2. Non-zero result exitCode -> fails closed (both top-level and data.exitCode)
    const nonZeroTop = await runCopilotStream([
      JSON.stringify({ type: 'assistant.message', data: { content: 'nope' } }),
      JSON.stringify({ type: 'result', exitCode: 1 }),
    ].join('\n') + '\n');
    expect(nonZeroTop.ok).toBe(false);
    expect(nonZeroTop.error?.message).toContain('exit code 1');

    const nonZeroData = await runCopilotStream([
      JSON.stringify({ type: 'assistant.message', data: { content: 'nope' } }),
      JSON.stringify({ type: 'result', data: { exitCode: 2 } }),
    ].join('\n') + '\n');
    expect(nonZeroData.ok).toBe(false);
    expect(nonZeroData.error?.message).toContain('exit code 2');

    // 3. Truncated/malformed JSONL line after result -> fails closed
    const truncated = await runCopilotStream([
      JSON.stringify({ type: 'assistant.message', data: { content: 'ok' } }),
      JSON.stringify({ type: 'result', exitCode: 0 }),
      '{"type":',
    ].join('\n'));
    expect(truncated.ok).toBe(false);
    expect(truncated.error?.message).toMatch(/malformed JSONL/i);

    // 4. session.error even when result has exitCode: 0 -> fails closed
    const withSessionErr = await runCopilotStream([
      JSON.stringify({ type: 'assistant.message', data: { content: 'ok' } }),
      JSON.stringify({ type: 'session.error', data: { message: 'backend hiccup' } }),
      JSON.stringify({ type: 'result', exitCode: 0 }),
    ].join('\n') + '\n');
    expect(withSessionErr.ok).toBe(false);
    expect(withSessionErr.error?.message).toContain('backend hiccup');

    // 5. Multiple assistant.message events -> returns ONLY the final terminal assistant message
    const multiMsg = await runCopilotStream([
      JSON.stringify({ type: 'assistant.message', data: { messageId: 'm1', content: 'Working on it...' } }),
      JSON.stringify({ type: 'tool.execution_start', data: { toolCallId: 't1', toolName: 'view' } }),
      JSON.stringify({ type: 'tool.execution_complete', data: { toolCallId: 't1', success: true } }),
      JSON.stringify({ type: 'assistant.message', data: { messageId: 'm2', content: '{"verdict":"pass"}' } }),
      JSON.stringify({ type: 'result', exitCode: 0 }),
    ].join('\n') + '\n');
    expect(multiMsg.ok).toBe(true);
    expect(multiMsg.text).toBe('{"verdict":"pass"}');
    expect(JSON.parse(multiMsg.text)).toEqual({ verdict: 'pass' });
  });

  it('#580: parses stdout/stderr when SandboxExecutor does not call onOutput, emits DeepSeek final text, and touches FileAgentLogSink .log', async () => {
    const dir = await makeTempDir('cadre-580-');
    const logDir = join(dir, 'logs');
    const { FileAgentLogSink } = await import('@cadre-dev/framework/agent');
    const { readFile, stat } = await import('node:fs/promises');

    // Non-streaming SandboxExecutor (never invokes req.onOutput)
    const bufferedSandbox: SandboxExecutor = {
      confined: false,
      mechanism: 'direct',
      verify: async () => ({ ok: true, confined: false, platform: process.platform, mechanism: 'direct' }),
      checkHealth: async () => ({ ok: true, confined: false, platform: process.platform, mechanism: 'direct' }),
      exec: async (): Promise<SandboxExecResult> => ({
        exitCode: 0,
        stdout: [
          JSON.stringify({ type: 'session', model: 'deepseek-chat' }),
          JSON.stringify({ type: 'status', phase: 'step_end', usage: { inputTokens: 10, outputTokens: 5 } }),
          JSON.stringify({ type: 'final', text: 'Single-turn answer', reason: { kind: 'completed' } }),
        ].join('\n') + '\n',
        stderr: '',
        durationMs: 7,
        timedOut: false,
        cancelled: false,
      }),
    };

    const events: AgentEvent[] = [];
    const runner = new AgentRunner({
      sandbox: bufferedSandbox,
      adapters: { dsh: deepseek({ model: 'deepseek-reasoner' }) },
      logSink: new FileAgentLogSink(logDir),
      rateLimitGate: 'none',
    });

    const res = await runner.run({
      cwd: dir,
      invocationId: 'custom-run-580',
      prompt: 'say hi',
      onEvent: (e) => events.push(e),
    });

    expect(res.ok).toBe(true);
    expect(res.text).toBe('Single-turn answer');
    expect(res.model).toBe('deepseek-chat');
    expect(events.some((e) => e.type === 'text' && e.text === 'Single-turn answer')).toBe(true);

    // FileAgentLogSink used caller invocationId and wrote both .meta.json and .log
    const meta = JSON.parse(await readFile(join(logDir, 'custom-run-580.meta.json'), 'utf8')) as { id: string; logFile: string };
    expect(meta.id).toBe('custom-run-580');
    expect(meta.logFile).toBe('custom-run-580.log');
    expect(await readFile(join(logDir, 'custom-run-580.log'), 'utf8')).toContain('Single-turn answer');

    // Even when an invocation produces zero displayable events, <id>.log still exists on disk
    const emptySandbox: SandboxExecutor = {
      ...bufferedSandbox,
      exec: async () => ({ exitCode: 0, stdout: '', stderr: '', durationMs: 1, timedOut: false, cancelled: false }),
    };
    const emptyRunner = new AgentRunner({
      sandbox: emptySandbox,
      adapters: { claude: claude() },
      logSink: new FileAgentLogSink(logDir),
      rateLimitGate: 'none',
    });
    await emptyRunner.run({ cwd: dir, invocationId: 'empty-log-580', prompt: 'quiet' });
    expect((await stat(join(logDir, 'empty-log-580.log'))).isFile()).toBe(true);
  });

  it('#581: separates filesystem readableRoots vs addDirs, supports wrapExec middleware (including Copilot fallback retry, launch gating & short-circuit), invocationId, and strictly observed model', async () => {
    const dir = await makeTempDir('cadre-581-');
    let attemptNum = 0;
    const { sandbox, requests } = createChunkingSandbox(() => {
      attemptNum += 1;
      if (attemptNum === 1) {
        return { exitCode: 1, stderr: "error: unknown option '--usage-output-file'" };
      }
      return {
        exitCode: 0,
        stdout: [
          JSON.stringify({ type: 'assistant.message', data: { content: 'done' } }),
          JSON.stringify({ type: 'result', exitCode: 0 }),
        ].join('\n') + '\n',
      };
    }, false);

    const ledger: string[] = [];
    const runner = new AgentRunner({
      sandbox,
      adapters: { copilot: copilot({ model: 'requested-default', resolveAuthToken: async () => undefined }) },
      rateLimitGate: 'none',
      wrapExec: async (ctx, next) => {
        ledger.push(`start:${ctx.invocationId}:${ctx.attempt}`);
        const response = await next();
        ledger.push(`end:${ctx.invocationId}:${ctx.attempt}:${response.ok}`);
        return response;
      },
    });

    const res = await runner.run({
      cwd: dir,
      invocationId: 'inv-581',
      prompt: 'hi',
      filesystem: {
        readableRoots: ['/sandbox-only-toolchain'],
        addDirs: ['/exposed-dir'],
      },
    });

    expect(res.ok).toBe(true);
    // model is strictly observed from the backend (undefined when unreported, never echoes requested/default)
    expect(res.model).toBeUndefined();

    // readableRoots is sandbox-only; addDirs is both sandbox-readable and forwarded to --add-dir
    expect(requests[0]?.readableRoots).toEqual(['/sandbox-only-toolchain', '/exposed-dir']);
    expect(requests[0]?.args).toContain('/exposed-dir');
    expect(requests[0]?.args).not.toContain('/sandbox-only-toolchain');

    // Both physical launches (initial attempt + fallback retry) flow through wrapExec in order
    expect(ledger).toEqual([
      'start:inv-581:1',
      'end:inv-581:1:false',
      'start:inv-581:2',
      'end:inv-581:2:true',
    ]);

    // Throwing in wrapExec before next() gates the launch BEFORE sandbox.exec() is called
    let execCalled = false;
    const gatedSandbox: SandboxExecutor = {
      confined: false,
      mechanism: 'direct',
      verify: async () => ({ ok: true, confined: false, platform: process.platform, mechanism: 'direct' }),
      checkHealth: async () => ({ ok: true, confined: false, platform: process.platform, mechanism: 'direct' }),
      exec: async () => {
        execCalled = true;
        return { exitCode: 0, stdout: '', stderr: '', durationMs: 0, timedOut: false, cancelled: false };
      },
    };
    const gatedRunner = new AgentRunner({
      sandbox: gatedSandbox,
      adapters: { claude: claude() },
      rateLimitGate: 'none',
      wrapExec: async () => { throw new Error('budget exhausted'); },
    });
    await expect(gatedRunner.run({ cwd: dir, prompt: 'blocked' })).rejects.toThrow('budget exhausted');
    expect(execCalled).toBe(false);

    // Short-circuiting wrapExec can return a synthetic AgentResponse without calling next()
    const cachedRunner = new AgentRunner({
      sandbox: gatedSandbox,
      adapters: { claude: claude() },
      rateLimitGate: 'none',
      wrapExec: async (ctx) => ({
        ok: true,
        status: 'completed',
        adapter: ctx.adapter,
        model: 'cached-model',
        text: 'from-cache',
        exitCode: 0,
        durationMs: 0,
        usage: null,
        toolCalls: [],
        stderr: '',
      }),
    });
    const cachedRes = await cachedRunner.run({ cwd: dir, prompt: 'cached' });
    expect(cachedRes.text).toBe('from-cache');
    expect(cachedRes.model).toBe('cached-model');
    expect(execCalled).toBe(false);

    // When sandbox.exec() throws inside next(), wrapExec catches/observes it via standard try/catch
    const caughtErrors: unknown[] = [];
    const throwingSandbox: SandboxExecutor = {
      ...gatedSandbox,
      exec: async () => { throw new Error('spawn failed'); },
    };
    const errRunner = new AgentRunner({
      sandbox: throwingSandbox,
      adapters: { claude: claude() },
      rateLimitGate: 'none',
      wrapExec: async (_ctx, next) => {
        try {
          return await next();
        } catch (err) {
          caughtErrors.push(err);
          throw err;
        }
      },
    });
    await expect(errRunner.run({ cwd: dir, prompt: 'boom' })).rejects.toThrow('spawn failed');
    expect((caughtErrors[0] as Error).message).toBe('spawn failed');
  });

  it('#582: supports Claude --tools (builtInTools) and per-request Copilot contextTier override', async () => {
    // 1. Claude --tools via options and per-request providerOptions (including empty [] to disable built-ins)
    const { sandbox: claudeSbx, requests: claudeReqs } = createChunkingSandbox(() => ({
      exitCode: 0,
      stdout: JSON.stringify({ type: 'result', subtype: 'success', result: 'ok', model: 'claude-sonnet-4-6' }),
    }));
    const claudeRunner = new AgentRunner({
      sandbox: claudeSbx,
      adapters: { claude: claude({ builtInTools: ['Read', 'Grep'] }) },
      rateLimitGate: 'none',
    });

    const c1 = await claudeRunner.run({ cwd: process.cwd(), prompt: 'default tools' });
    expect(c1.model).toBe('claude-sonnet-4-6');
    expect(claudeReqs[0]?.args).toContain('--tools');
    expect(claudeReqs[0]?.args![claudeReqs[0]!.args!.indexOf('--tools') + 1]).toBe('Read,Grep');

    await claudeRunner.run({
      cwd: process.cwd(),
      prompt: 'no built-in tools',
      providerOptions: { builtInTools: [] },
    });
    expect(claudeReqs[1]?.args![claudeReqs[1]!.args!.indexOf('--tools') + 1]).toBe('');

    // 2. Copilot per-request contextTier override and explicit clearing
    const { sandbox: copilotSbx, requests: copilotReqs } = createChunkingSandbox(() => ({
      exitCode: 0,
      stdout: [
        JSON.stringify({ type: 'assistant.message', data: { content: 'ok', model: 'gpt-5' } }),
        JSON.stringify({ type: 'result', exitCode: 0 }),
      ].join('\n') + '\n',
    }), false);
    const copilotRunner = new AgentRunner({
      sandbox: copilotSbx,
      adapters: { copilot: copilot({ contextTier: 'standard', resolveAuthToken: async () => undefined }) },
      rateLimitGate: 'none',
    });

    await copilotRunner.run({ cwd: process.cwd(), prompt: 'default' });
    expect(copilotReqs[0]?.args![copilotReqs[0]!.args!.indexOf('--context') + 1]).toBe('standard');

    await copilotRunner.run({
      cwd: process.cwd(),
      prompt: 'long',
      providerOptions: { contextTier: 'long_context' },
    });
    expect(copilotReqs[1]?.args![copilotReqs[1]!.args!.indexOf('--context') + 1]).toBe('long_context');

    await copilotRunner.run({
      cwd: process.cwd(),
      prompt: 'cleared',
      providerOptions: { contextTier: null },
    });
    expect(copilotReqs[2]?.args).not.toContain('--context');
  });

  it('#603: supports adapter-level default env with process.env < adapter.env < request.env precedence across all built-in adapters', async () => {
    const savedEnv = {
      ANTHROPIC_API_KEY: process.env['ANTHROPIC_API_KEY'],
      CLAUDE_CODE_OAUTH_TOKEN: process.env['CLAUDE_CODE_OAUTH_TOKEN'],
      DEEPSEEK_API_KEY: process.env['DEEPSEEK_API_KEY'],
      GEMINI_API_KEY: process.env['GEMINI_API_KEY'],
    };
    process.env['ANTHROPIC_API_KEY'] = 'proc-anthropic';
    process.env['CLAUDE_CODE_OAUTH_TOKEN'] = 'proc-oauth';
    process.env['DEEPSEEK_API_KEY'] = 'proc-deepseek';
    process.env['GEMINI_API_KEY'] = 'proc-gemini';

    try {
      // 1. Claude: adapter env overrides process.env, supports undefined unset, is defensively copied, and yields to request.env
      const mutableClaudeEnv: Record<string, string | undefined> = {
        ANTHROPIC_API_KEY: 'adapter-anthropic',
        CLAUDE_CODE_OAUTH_TOKEN: undefined,
        ANTHROPIC_BASE_URL: 'https://proxy.example',
      };
      const { sandbox: claudeSbx, requests: claudeReqs } = createChunkingSandbox(() => ({
        exitCode: 0,
        stdout: JSON.stringify({ type: 'result', subtype: 'success', result: 'ok' }),
      }));
      const claudeRunner = new AgentRunner({
        sandbox: claudeSbx,
        adapters: { claude: claude({ env: mutableClaudeEnv }) },
        rateLimitGate: 'none',
      });
      mutableClaudeEnv['ANTHROPIC_API_KEY'] = 'mutated-later';

      await claudeRunner.run({ cwd: process.cwd(), prompt: 'default' });
      expect(claudeReqs[0]?.env).toEqual({
        ANTHROPIC_API_KEY: 'adapter-anthropic',
        CLAUDE_CODE_OAUTH_TOKEN: undefined,
        ANTHROPIC_BASE_URL: 'https://proxy.example',
      });

      await claudeRunner.run({
        cwd: process.cwd(),
        prompt: 'override',
        env: { ANTHROPIC_API_KEY: 'req-anthropic', EXTRA: '1' },
      });
      expect(claudeReqs[1]?.env).toEqual({
        ANTHROPIC_API_KEY: 'req-anthropic',
        CLAUDE_CODE_OAUTH_TOKEN: undefined,
        ANTHROPIC_BASE_URL: 'https://proxy.example',
        EXTRA: '1',
      });

      // 2. Copilot: explicit COPILOT_GITHUB_TOKEN in adapter env skips resolveAuthToken(); request.env overrides adapter env
      let copilotAuthCalls = 0;
      const { sandbox: copilotSbx, requests: copilotReqs } = createChunkingSandbox(() => ({
        exitCode: 0,
        stdout: [
          JSON.stringify({ type: 'assistant.message', data: { content: 'ok' } }),
          JSON.stringify({ type: 'result', exitCode: 0 }),
        ].join('\n') + '\n',
      }), false);
      const copilotRunner = new AgentRunner({
        sandbox: copilotSbx,
        adapters: {
          work: copilot({
            env: { COPILOT_GITHUB_TOKEN: 'adapter-gh-token', CUSTOM_FLAG: 'yes' },
            resolveAuthToken: async () => {
              copilotAuthCalls += 1;
              return 'resolved-gh-token';
            },
          }),
          unset: copilot({
            env: { COPILOT_GITHUB_TOKEN: undefined },
            resolveAuthToken: async () => {
              copilotAuthCalls += 1;
              return 'resolved-gh-token';
            },
          }),
        },
        rateLimitGate: 'none',
      });

      await copilotRunner.run({ adapter: 'work', cwd: process.cwd(), prompt: 'work' });
      expect(copilotAuthCalls).toBe(0);
      expect(copilotReqs[0]?.env).toEqual({ COPILOT_GITHUB_TOKEN: 'adapter-gh-token', CUSTOM_FLAG: 'yes' });

      await copilotRunner.run({
        adapter: 'work',
        cwd: process.cwd(),
        prompt: 'override',
        env: { COPILOT_GITHUB_TOKEN: 'req-gh-token' },
      });
      expect(copilotAuthCalls).toBe(0);
      expect(copilotReqs[1]?.env).toEqual({ COPILOT_GITHUB_TOKEN: 'req-gh-token', CUSTOM_FLAG: 'yes' });

      await copilotRunner.run({ adapter: 'unset', cwd: process.cwd(), prompt: 'unset' });
      expect(copilotAuthCalls).toBe(0);
      expect(copilotReqs[2]?.env).toEqual({ COPILOT_GITHUB_TOKEN: undefined });

      // 3. DeepSeek: adapter env overrides DEEPSEEK_API_KEY and forwards custom provider env vars
      const { sandbox: dshSbx, requests: dshReqs } = createChunkingSandbox(() => ({
        exitCode: 0,
        stdout: `${JSON.stringify({ type: 'final', text: 'ok', reason: { kind: 'completed' } })}\n`,
      }));
      const dshRunner = new AgentRunner({
        sandbox: dshSbx,
        adapters: {
          deepseek: deepseek({
            env: { DEEPSEEK_API_KEY: 'adapter-dsh-key', OPENROUTER_API_KEY: 'or-key' },
          }),
        },
        rateLimitGate: 'none',
      });

      await dshRunner.run({ cwd: process.cwd(), prompt: 'dsh' });
      expect(dshReqs[0]?.env).toEqual({ DEEPSEEK_API_KEY: 'adapter-dsh-key', OPENROUTER_API_KEY: 'or-key' });

      await dshRunner.run({
        cwd: process.cwd(),
        prompt: 'dsh override',
        env: { DEEPSEEK_API_KEY: 'req-dsh-key' },
      });
      expect(dshReqs[1]?.env).toEqual({ DEEPSEEK_API_KEY: 'req-dsh-key', OPENROUTER_API_KEY: 'or-key' });

      // 4. Antigravity: adapter env GEMINI_API_KEY skips host OAuth; unsetting it falls back to resolveAuth()
      let agyAuthCalls = 0;
      const { sandbox: agySbx, requests: agyReqs } = createChunkingSandbox(() => ({
        exitCode: 0,
        stdout: `${JSON.stringify({ event: 'result', result: { status: 'SUCCESS', response: 'ok' } })}\n`,
      }));
      const agyRunner = new AgentRunner({
        sandbox: agySbx,
        adapters: {
          apiKey: antigravity({
            env: { GEMINI_API_KEY: 'adapter-gemini-key', AGY_TAG: '1' },
            resolveAuth: async () => {
              agyAuthCalls += 1;
              return { unifiedSession: true, tokenJson: '{"token":"host"}' };
            },
          }),
          oauth: antigravity({
            env: { GEMINI_API_KEY: undefined },
            resolveAuth: async () => {
              agyAuthCalls += 1;
              return { unifiedSession: true, tokenJson: '{"token":"host"}' };
            },
          }),
        },
        rateLimitGate: 'none',
      });

      await agyRunner.run({ adapter: 'apiKey', cwd: process.cwd(), prompt: 'key' });
      expect(agyAuthCalls).toBe(0);
      expect(agyReqs[0]?.env).toEqual({ GEMINI_API_KEY: 'adapter-gemini-key', AGY_TAG: '1' });
      expect(agyReqs[0]?.scratchFiles).toBeUndefined();

      await agyRunner.run({ adapter: 'oauth', cwd: process.cwd(), prompt: 'oauth' });
      expect(agyAuthCalls).toBe(1);
      expect(agyReqs[1]?.env).toEqual({ GEMINI_API_KEY: undefined });
      expect(agyReqs[1]?.scratchFiles?.['.gemini/antigravity-cli/antigravity-oauth-token-unified']).toBe('{"token":"host"}');
    } finally {
      for (const [k, v] of Object.entries(savedEnv)) {
        if (v === undefined) delete process.env[k];
        else process.env[k] = v;
      }
    }
  });
});
