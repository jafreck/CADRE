import { describe, expect, it, afterEach } from 'vitest';
import { mkdtemp, readdir, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type { SandboxExecRequest, SandboxExecResult, SandboxExecutor } from '@cadre-dev/framework/sandbox';
import {
  AgentRunner,
  antigravity,
  claude,
  copilot,
  CostEstimator,
  deepseek,
  FileAgentLogSink,
  RateLimitGate,
  type AgentEvent,
} from '@cadre-dev/framework/agent';

const tempDirs: string[] = [];
async function makeTempDir(prefix = 'cadre-agent-test-'): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

afterEach(async () => {
  while (tempDirs.length > 0) {
    await rm(tempDirs.pop()!, { recursive: true, force: true }).catch(() => undefined);
  }
});

function createMockSandbox(
  handler: (req: SandboxExecRequest) => Promise<Partial<SandboxExecResult>> | Partial<SandboxExecResult>,
  confined = true,
): { sandbox: SandboxExecutor; requests: SandboxExecRequest[] } {
  const requests: SandboxExecRequest[] = [];
  const sandbox: SandboxExecutor = {
    confined,
    mechanism: confined ? 'seatbelt' : 'direct',
    verify: async () => ({ ok: true, confined, platform: process.platform, mechanism: confined ? 'seatbelt' : 'direct' }),
    checkHealth: async () => ({ ok: true, confined, platform: process.platform, mechanism: confined ? 'seatbelt' : 'direct' }),
    exec: async (req: SandboxExecRequest): Promise<SandboxExecResult> => {
      requests.push(req);
      const partial = await handler(req);
      const stdout = partial.stdout ?? '';
      const stderr = partial.stderr ?? '';
      if (stdout) {
        req.timeout?.isProgress?.(stdout, 'stdout');
        req.onOutput?.(stdout, 'stdout');
      }
      if (stderr) {
        req.timeout?.isProgress?.(stderr, 'stderr');
        req.onOutput?.(stderr, 'stderr');
      }
      return {
        exitCode: 0,
        stdout,
        stderr,
        durationMs: 12,
        timedOut: false,
        cancelled: false,
        ...partial,
      };
    },
  };
  return { sandbox, requests };
}

describe('Multi-runtime AgentRunner & adapters', () => {
  it('translates semantic ToolPolicy, McpServerSpec, and parses Claude JSON envelopes', async () => {
    const dir = await makeTempDir();
    const { sandbox, requests } = createMockSandbox(() => ({
      stdout: JSON.stringify({
        type: 'result',
        subtype: 'success',
        result: 'Plan ready',
        model: 'claude-sonnet-4-6',
        total_cost_usd: 0.042,
        usage: { input_tokens: 100, cache_read_input_tokens: 50, output_tokens: 25 },
      }),
    }));

    const runner = new AgentRunner({
      sandbox,
      adapters: { claude: claude({ model: 'claude-sonnet-4-6', mcpConfigFormat: 'wrapped' }) },
    });

    const events: AgentEvent[] = [];
    const res = await runner.run({
      cwd: dir,
      prompt: 'Analyze repo',
      systemPrompt: 'Be concise',
      effort: 'high',
      tools: { shell: false, write: false, delegate: false },
      mcpServers: { docs: { transport: 'http', url: 'http://127.0.0.1:4000/mcp' } },
      onEvent: (e) => events.push(e),
    });

    expect(res.ok).toBe(true);
    expect(res.status).toBe('completed');
    expect(res.text).toBe('Plan ready');
    expect(res.costUsd).toBe(0.042);
    expect(res.usage).toMatchObject({ input: 150, freshInput: 100, cachedInput: 50, output: 25, status: 'complete' });

    const req = requests[0]!;
    expect(req.command).toBe('claude');
    expect(req.args).toContain('--append-system-prompt');
    expect(req.args).toContain('--disallowedTools');
    const disallowed = req.args![req.args!.indexOf('--disallowedTools') + 1];
    expect(disallowed).toContain('Bash');
    expect(disallowed).toContain('Edit');
    expect(disallowed).toContain('Task');
    expect(req.args).toContain('--mcp-config');
  });

  it('handles Copilot JSONL deduplication, auth token injection, and --usage-output-file fallback', async () => {
    const dir = await makeTempDir();
    let call = 0;
    const { sandbox, requests } = createMockSandbox(() => {
      call += 1;
      if (call === 1) {
        return { exitCode: 1, stderr: "error: unknown option '--usage-output-file'" };
      }
      const lines = [
        JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'm1', deltaContent: 'Hel' } }),
        JSON.stringify({ type: 'assistant.message_delta', data: { messageId: 'm1', deltaContent: 'lo' } }),
        JSON.stringify({ type: 'assistant.message', data: { messageId: 'm1', content: 'Hello', model: 'gpt-5' } }),
        JSON.stringify({ type: 'tool.execution_start', data: { toolCallId: 't1', toolName: 'view', arguments: { path: 'a.ts' } } }),
        JSON.stringify({ type: 'tool.execution_complete', data: { toolCallId: 't1', success: true } }),
        JSON.stringify({ type: 'result', exitCode: 0, usage: { inputTokens: 80, outputTokens: 20, premiumRequests: 1 } }),
      ].join('\n') + '\n';
      return { exitCode: 0, stdout: lines };
    }, false);

    const runner = new AgentRunner({
      sandbox,
      adapters: {
        copilot: copilot({
          resolveAuthToken: async () => 'gh-test-token',
          allowAllTools: true,
        }),
      },
    });

    const events: AgentEvent[] = [];
    const res = await runner.run({
      cwd: dir,
      prompt: 'Inspect file',
      tools: { shell: false, write: false, delegate: false },
      onEvent: (e) => events.push(e),
    });

    expect(call).toBe(2); // Retried once without --usage-output-file
    expect(res.ok).toBe(true);
    expect(res.text).toBe('Hello'); // Deduplicated delta + final message
    expect(res.toolCalls).toEqual([{ name: 'view', ok: true }]);
    expect(res.providerMeta).toEqual({ premiumRequests: 1 });
    expect(requests[0]!.env?.['COPILOT_GITHUB_TOKEN']).toBe('gh-test-token');
    expect(requests[1]!.args).toContain('--deny-tool=shell');
    expect(requests[1]!.args).toContain('--deny-tool=write');
    expect(requests[1]!.args).toContain('--excluded-tools=task');
    expect(events.some((e) => e.type === 'tool_start' && e.name === 'view')).toBe(true);
  });

  it('builds ephemeral DeepSeek --patch file, mounts it readable, and cleans it up', async () => {
    const dir = await makeTempDir();
    let seenPatchContent = '';
    const { sandbox } = createMockSandbox(async (req) => {
      const patchIdx = req.args!.indexOf('--patch');
      expect(patchIdx).toBeGreaterThan(-1);
      const patchPath = req.args![patchIdx + 1]!;
      seenPatchContent = await readFile(patchPath, 'utf-8');
      const stdout = [
        JSON.stringify({ type: 'thinking', text: 'checking tests' }),
        JSON.stringify({ type: 'tool_call', callId: 'c1', tool: 'tool-fs', input: { path: 'src/a.ts' } }),
        JSON.stringify({ type: 'tool_result', callId: 'c1', status: 'ok' }),
        JSON.stringify({ type: 'status', phase: 'step_end', usage: { inputTokens: 120, outputTokens: 30, cacheReadTokens: 40 } }),
        JSON.stringify({ type: 'final', text: 'Done', reason: { kind: 'completed' } }),
      ].join('\n') + '\n';
      return { exitCode: 0, stdout };
    });

    const runner = new AgentRunner({
      sandbox,
      adapters: { dsh: deepseek({ model: 'deepseek-reasoner' }) },
    });

    const res = await runner.run({
      cwd: dir,
      prompt: 'Fix bug',
      tools: { shell: false, write: false, delegate: false },
      mcpServers: { search: { transport: 'stdio', command: 'mcp-search' } },
    });

    expect(res.ok).toBe(true);
    expect(res.text).toBe('Done');
    expect(res.usage).toMatchObject({ input: 160, freshInput: 120, cachedInput: 40, output: 30, status: 'complete' });
    expect(res.toolCalls).toEqual([{ name: 'tool-fs', ok: true }]);

    const patchEntries = JSON.parse(seenPatchContent) as Array<Record<string, unknown>>;
    expect(patchEntries.some((e) => e['id'] === 'tool-bash' && e['disabled'] === true)).toBe(true);
    expect(patchEntries.some((e) => e['id'] === 'tool-fs')).toBe(true);
    expect(patchEntries.some((e) => e['id'] === 'tool-subagent' && e['disabled'] === true)).toBe(true);
    expect(patchEntries.some((e) => Array.isArray(e['insert']))).toBe(true);
  });

  it('seeds Antigravity hooks/MCP/auth into scratchFiles and returns only the final agent_response step', async () => {
    const dir = await makeTempDir();
    const { sandbox, requests } = createMockSandbox(() => {
      const stdout = [
        JSON.stringify({ event: 'init', init: { model: 'gemini-3-pro' } }),
        JSON.stringify({ event: 'step_update', step_update: { step_index: 1, step_type: 'agent_response', state: 'DONE', text_delta: 'Working on it...' } }),
        JSON.stringify({ event: 'step_update', step_update: { step_index: 2, step_type: 'tool', state: 'ACTIVE', tool_name: 'read_file' } }),
        JSON.stringify({ event: 'step_update', step_update: { step_index: 2, step_type: 'tool', state: 'DONE', tool_name: 'read_file' } }),
        JSON.stringify({ event: 'step_update', step_update: { step_index: 3, step_type: 'agent_response', state: 'DONE', text_delta: '{"verdict":"pass"}' } }),
        JSON.stringify({
          event: 'result',
          result: {
            status: 'SUCCESS',
            response: 'Working on it...\n{"verdict":"pass"}',
            usage: { input_tokens: 200, cache_read_tokens: 100, output_tokens: 50 },
          },
        }),
      ].join('\n') + '\n';
      return { exitCode: 0, stdout };
    }, true);

    const runner = new AgentRunner({
      sandbox,
      adapters: {
        agy: antigravity({
          resolveAuth: async () => ({ unifiedSession: true, tokenJson: '{"token":"abc"}' }),
        }),
      },
    });

    const res = await runner.run({
      cwd: dir,
      prompt: 'Review PR',
      tools: { shell: false, write: false, delegate: false },
      mcpServers: { kb: { transport: 'http', url: 'http://127.0.0.1:9999' } },
    });

    expect(res.ok).toBe(true);
    expect(res.text).toBe('{"verdict":"pass"}'); // Final step only, not intermediate prose!
    expect(res.model).toBe('gemini-3-pro');
    expect(res.usage).toMatchObject({ input: 300, freshInput: 200, cachedInput: 100, output: 50, status: 'complete' });
    expect(res.toolCalls).toEqual([{ name: 'read_file', ok: true }]);

    const req = requests[0]!;
    expect(req.network).toEqual({ mode: 'online', allowLocalLoopback: true });
    expect(req.scratchFiles?.['.gemini/config/hooks.json']).toContain('run_command');
    expect(req.scratchFiles?.['.gemini/config/mcp_config.json']).toContain('http://127.0.0.1:9999');
    expect(req.scratchFiles?.['.gemini/antigravity-cli/antigravity-oauth-token-unified']).toBe('{"token":"abc"}');
  });

  it('isolates per-adapter RateLimitGates, streams live logs to FileAgentLogSink, and estimates cost', async () => {
    const dir = await makeTempDir();
    const logDir = join(dir, 'logs');
    const { sandbox } = createMockSandbox((req) => {
      if (req.command === 'claude') {
        return { exitCode: 1, stderr: 'HTTP 429 rate limit exceeded, retry-after: 5s' };
      }
      return {
        exitCode: 0,
        stdout: `${JSON.stringify({ type: 'text', text: 'ok' })}\n${JSON.stringify({ type: 'final', text: 'ok', reason: { kind: 'completed' } })}\n`,
      };
    });

    let now = 1000;
    const runner = new AgentRunner({
      sandbox,
      adapters: {
        claude: claude(),
        dsh: deepseek(),
      },
      defaultAdapter: 'claude',
      logSink: new FileAgentLogSink(logDir),
      now: () => now,
      sleep: async (ms) => { now += ms; },
    });

    const failed = await runner.run({ adapter: 'claude', cwd: dir, prompt: 'hi', tags: { stage: 'plan' } });
    expect(failed.ok).toBe(false);
    expect(failed.error?.kind).toBe('rate-limit');
    expect(failed.error?.retryAfterMs).toBe(5000);

    // Claude gate is paused, DeepSeek gate is NOT paused!
    expect(runner.getRateLimitGate('claude')?.isPaused()).toBe(true);
    expect(runner.getRateLimitGate('dsh')?.isPaused()).toBe(false);

    const ok = await runner.run({ adapter: 'dsh', cwd: dir, prompt: 'hi' });
    expect(ok.ok).toBe(true);
    expect(ok.queueDelayMs).toBeUndefined();

    const files = await readdir(logDir);
    expect(files.some((f) => f.endsWith('.meta.json'))).toBe(true);

    const estimator = new CostEstimator();
    const est = estimator.estimateUsage({ input: 1000, cachedInput: 800, output: 500, model: 'claude-sonnet-4.6' });
    expect(est.totalCost).toBeGreaterThan(0);
    expect(est.cacheSavings).toBeGreaterThan(0);

    // Direct RateLimitGate check
    const gate = new RateLimitGate({ baseDelayMs: 100, maxDelayMs: 500, now: () => now, sleep: async (ms) => { now += ms; } });
    expect(gate.recordRateLimit()).toBe(100);
    expect(await gate.waitIfPaused()).toBe(100);
  });
});
