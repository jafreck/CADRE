import { afterEach, describe, expect, it } from 'vitest';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  AgentError,
  AgentRunner,
  CostEstimator,
  DEFAULT_MODEL_PRICING,
  FileAgentLogSink,
  RateLimitGate,
  acp,
  antigravity,
  classifyAgentError,
  claude,
  copilot,
  deepseek,
  extractMcpLoopbackPorts,
  formatAgentEvent,
  isProgressAgentEvent,
  parseRetryAfterMs,
  type AgentEvent,
  type PhysicalExecContext,
} from '@cadre-dev/framework/agent';
import {
  AgentTaskError,
  Scheduler,
  agentTask,
  defineGraph,
} from '@cadre-dev/framework/graph';
import { ProcessGroup, Sandbox, ToolchainPresets } from '@cadre-dev/framework/sandbox';

const tempDirs: string[] = [];

function makeTempDir(prefix: string): string {
  const dir = mkdtempSync(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

afterEach(() => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    rmSync(dir, { recursive: true, force: true });
  }
});

function createTestSandbox(scratchBaseDir: string, extraReadRoots: string[] = []): Sandbox {
  const requireConfinement = process.env.CADRE_REQUIRE_CONFINEMENT === '1';
  return new Sandbox({
    mode: requireConfinement ? 'auto' : 'disabled',
    scratchBaseDir,
    extraReadRoots,
    presets: [ToolchainPresets.node()],
  });
}

const FAKE_ACP_SCRIPT = `
const readline = require('node:readline');
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
const mode = process.env.FAKE_ACP_MODE || 'normal';
let pendingCancelResolve = null;
let permResolver = null;
let configCalls = 0;

function send(obj) {
  process.stdout.write(JSON.stringify(obj) + '\\n');
}

rl.on('line', async (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  const msg = JSON.parse(trimmed);

  // Client response to our session/request_permission
  if (msg.id === 701 && msg.result && permResolver) {
    const r = permResolver;
    permResolver = null;
    r(msg.result.outcome?.optionId || null);
    return;
  }

  if (msg.method === 'initialize') {
    send({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        protocolVersion: 1,
        agentInfo: { name: 'fake-node-acp', version: '1.0.0' },
        agentCapabilities: { mcpCapabilities: { http: true }, sessionCapabilities: {} },
      },
    });
    return;
  }

  if (msg.method === 'session/new') {
    send({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        sessionId: 'sess-node-1',
        configOptions: [
          {
            id: 'model',
            name: 'Model',
            category: 'model',
            type: 'select',
            currentValue: 'gpt-5',
            options: [{ value: 'gpt-5', name: 'GPT-5' }],
          },
          {
            id: 'reasoning_effort',
            name: 'Reasoning Effort',
            category: 'thought_level',
            type: 'select',
            currentValue: 'medium',
            options: [{ value: 'medium', name: 'Medium' }, { value: 'high', name: 'High' }],
          },
        ],
      },
    });
    return;
  }

  if (msg.method === 'session/set_config_option') {
    configCalls += 1;
    send({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        configOptions: [
          { id: 'model', name: 'Model', category: 'model', type: 'select', currentValue: 'gpt-5', options: [] },
          { id: 'reasoning_effort', name: 'Reasoning Effort', category: 'thought_level', type: 'select', currentValue: msg.params.value, options: [] },
        ],
      },
    });
    return;
  }

  if (msg.method === 'session/cancel') {
    if (pendingCancelResolve) {
      const r = pendingCancelResolve;
      pendingCancelResolve = null;
      r();
    }
    return;
  }

  if (msg.method === 'session/prompt') {
    const sid = msg.params.sessionId;
    if (mode === 'cancel') {
      send({
        jsonrpc: '2.0',
        method: 'session/update',
        params: {
          sessionId: sid,
          update: { sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'waiting for cancel' } },
        },
      });
      await new Promise((resolve) => { pendingCancelResolve = resolve; });
      send({ jsonrpc: '2.0', id: msg.id, result: { stopReason: 'cancelled' } });
      return;
    }

    if (mode === 'rate_limit') {
      process.stderr.write('HTTP 429 Too Many Requests; Retry-After: 2\\n');
      send({ jsonrpc: '2.0', id: msg.id, error: { code: -32000, message: '429 rate limited' } });
      return;
    }

    send({
      jsonrpc: '2.0',
      method: 'session/update',
      params: {
        sessionId: sid,
        update: { sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'Analyzing request.' } },
      },
    });

    const tcKind = mode === 'deny_shell' ? 'execute' : 'read';
    const tcTitle = mode === 'deny_shell' ? 'Run bash' : 'Read README.md';
    send({
      jsonrpc: '2.0',
      id: 701,
      method: 'session/request_permission',
      params: {
        sessionId: sid,
        toolCall: { toolCallId: 'tc-1', title: tcTitle, kind: tcKind, rawInput: { path: 'README.md' } },
        options: [
          { optionId: 'allow_once', name: 'Allow once', kind: 'allow_once' },
          { optionId: 'reject_once', name: 'Reject', kind: 'reject_once' },
        ],
      },
    });

    const decision = await new Promise((resolve) => { permResolver = resolve; });
    if (decision === 'allow_once') {
      send({
        jsonrpc: '2.0',
        method: 'session/update',
        params: {
          sessionId: sid,
          update: { sessionUpdate: 'tool_call', toolCallId: 'tc-1', title: tcTitle, kind: tcKind, status: 'in_progress' },
        },
      });
      send({
        jsonrpc: '2.0',
        method: 'session/update',
        params: {
          sessionId: sid,
          update: { sessionUpdate: 'tool_call_update', toolCallId: 'tc-1', status: 'completed' },
        },
      });
    }

    const promptText = msg.params.prompt?.[0]?.text || '';
    send({
      jsonrpc: '2.0',
      method: 'session/update',
      params: {
        sessionId: sid,
        update: {
          sessionUpdate: 'agent_message_chunk',
          content: {
            type: 'text',
            text: JSON.stringify({ prompt: promptText, decision, configCalls }),
          },
        },
      },
    });

    send({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        stopReason: 'end_turn',
        usage: {
          inputTokens: 400,
          outputTokens: 60,
          cachedReadTokens: 100,
          cachedWriteTokens: 20,
          thoughtTokens: 15,
          totalTokens: 460,
        },
        _meta: {
          'github.com/copilot': {
            premiumRequests: 1,
            'assistant.usage': { model: 'gpt-5', cost: 0.0055 },
          },
        },
      },
    });
  }
});
`;

const FAKE_CLAUDE_SCRIPT = `
let prompt = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => { prompt += chunk; });
process.stdin.on('end', () => {
  const lines = [
    { type: 'system', subtype: 'init', model: 'claude-sonnet-4-6', session_id: 's-1' },
    { type: 'assistant', message: { model: 'claude-sonnet-4-6', content: [
      { type: 'thinking', thinking: 'Reading prompt.' },
      { type: 'tool_use', id: 'tu-1', name: 'Read', input: { file_path: 'Cargo.toml' } },
    ] } },
    { type: 'user', message: { content: [
      { type: 'tool_result', tool_use_id: 'tu-1', is_error: false, content: 'ok' },
    ] } },
    { type: 'assistant', message: { model: 'claude-sonnet-4-6', content: [
      { type: 'text', text: 'Claude heard: ' + prompt.trim() },
    ] } },
    { type: 'result', subtype: 'success', is_error: false, result: 'Claude heard: ' + prompt.trim(), model: 'claude-sonnet-4-6', total_cost_usd: 0.015, usage: { input_tokens: 120, cache_read_input_tokens: 80, output_tokens: 30 } },
  ];
  for (const l of lines) process.stdout.write(JSON.stringify(l) + '\\n');
});
`;

describe('@cadre-dev/framework/agent', () => {
  it('runs ACP agent end-to-end with streaming, usage, cost, ToolPolicy, FileAgentLogSink, and wrapExec', async () => {
    const root = makeTempDir('cadre-agent-acp-');
    const workDir = join(root, 'work');
    mkdirSync(workDir, { recursive: true });
    const logDir = join(root, 'logs');
    const scriptPath = join(root, 'fake-acp.cjs');
    writeFileSync(scriptPath, FAKE_ACP_SCRIPT, 'utf8');
    const sandbox = createTestSandbox(join(root, 'scratch'), [root]);

    const wrapCalls: PhysicalExecContext[] = [];
    const runner = new AgentRunner({
      adapters: {
        fake: acp({
          name: 'fake',
          command: process.execPath,
          args: [scriptPath],
        }),
      },
      sandbox,
      logSink: new FileAgentLogSink(logDir),
      costEstimator: new CostEstimator(),
      wrapExec: async (ctx, next) => {
        wrapCalls.push(ctx);
        return await next();
      },
    });

    const liveEvents: AgentEvent[] = [];
    const resp = await runner.run({
      invocationId: 'node-acp-1',
      prompt: 'Summarize CADRE',
      cwd: workDir,
      effort: 'high',
      onEvent: (ev) => liveEvents.push(ev),
    });

    expect(resp.ok).toBe(true);
    expect(resp.status).toBe('completed');
    expect(resp.model).toBe('gpt-5');
    expect(resp.costUsd).toBeCloseTo(0.0055, 6);
    expect(resp.toolCalls).toEqual([{ name: 'Read README.md', ok: true }]);

    const payload = JSON.parse(resp.text) as { prompt: string; decision: string; configCalls: number };
    expect(payload.prompt).toBe('Summarize CADRE');
    expect(payload.decision).toBe('allow_once');
    expect(payload.configCalls).toBe(1);

    expect(resp.usage).not.toBeNull();
    expect(resp.usage?.input).toBe(400);
    expect(resp.usage?.output).toBe(60);
    expect(resp.usage?.cacheRead).toBe(100);
    expect(resp.usage?.cacheWrite).toBe(20);
    expect(resp.usage?.thoughtTokens).toBe(15);
    expect(resp.usage?.observedModel).toBe('gpt-5');

    expect(liveEvents.some((e) => e.type === 'thinking')).toBe(true);
    expect(liveEvents.some((e) => e.type === 'tool_start')).toBe(true);
    expect(liveEvents.some((e) => e.type === 'tool_end' && e.ok)).toBe(true);
    expect(liveEvents.some((e) => e.type === 'usage')).toBe(true);

    expect(wrapCalls).toHaveLength(1);
    expect(wrapCalls[0]?.invocationId).toBe('node-acp-1');
    expect(wrapCalls[0]?.command).toBe(process.execPath);

    // Verify FileAgentLogSink outputs
    const meta = JSON.parse(readFileSync(join(logDir, 'node-acp-1.meta.json'), 'utf8')) as {
      status: string;
      inputTokens: number;
    };
    expect(meta.status).toBe('completed');
    expect(meta.inputTokens).toBe(400);
    const jsonlLines = readFileSync(join(logDir, 'node-acp-1.jsonl'), 'utf8').trim().split('\n');
    expect(jsonlLines.length).toBeGreaterThanOrEqual(4);
  });

  it('supports AsyncIterable streaming via runner.stream() and enforces ToolPolicy denial', async () => {
    const root = makeTempDir('cadre-agent-stream-');
    const scriptPath = join(root, 'fake-acp.cjs');
    writeFileSync(scriptPath, FAKE_ACP_SCRIPT, 'utf8');
    const sandbox = createTestSandbox(join(root, 'scratch'), [root]);

    const runner = new AgentRunner({
      adapters: {
        fake: acp({ command: process.execPath, args: [scriptPath] }),
      },
      sandbox,
    });

    const stream = runner.stream({
      prompt: 'Attempt shell',
      cwd: root,
      tools: { shell: false },
      env: { FAKE_ACP_MODE: 'deny_shell' },
    });

    const streamed: AgentEvent[] = [];
    for await (const ev of stream) {
      streamed.push(ev);
    }
    const resp = await stream.result;

    expect(resp.ok).toBe(true);
    expect(resp.toolCalls).toEqual([]);
    const payload = JSON.parse(resp.text) as { decision: string };
    expect(payload.decision).toBe('reject_once');
    expect(streamed.some((e) => e.type === 'text')).toBe(true);
  });

  it('cancels ACP sessions gracefully via AbortSignal -> session/cancel', async () => {
    const root = makeTempDir('cadre-agent-cancel-');
    const scriptPath = join(root, 'fake-acp.cjs');
    writeFileSync(scriptPath, FAKE_ACP_SCRIPT, 'utf8');
    const sandbox = createTestSandbox(join(root, 'scratch'), [root]);

    const runner = new AgentRunner({
      adapters: {
        fake: acp({ command: process.execPath, args: [scriptPath] }),
      },
      sandbox,
    });

    const controller = new AbortController();
    const stream = runner.stream({
      prompt: 'Hang until cancelled',
      cwd: root,
      env: { FAKE_ACP_MODE: 'cancel' },
      signal: controller.signal,
    });

    for await (const ev of stream) {
      if (ev.type === 'thinking') {
        controller.abort('user cancelled');
      }
    }
    const resp = await stream.result;
    expect(resp.ok).toBe(false);
    expect(resp.status).toBe('cancelled');
    expect(resp.error?.message).toBe('user cancelled');
  });

  it('cancels and terminates child promptly when breaking early or throwing inside for-await stream', async () => {
    const root = makeTempDir('cadre-agent-early-break-');
    const scriptPath = join(root, 'fake-acp.cjs');
    writeFileSync(scriptPath, FAKE_ACP_SCRIPT, 'utf8');
    const group = new ProcessGroup();
    const requireConfinement = process.env.CADRE_REQUIRE_CONFINEMENT === '1';
    const sandbox = new Sandbox({
      mode: requireConfinement ? 'auto' : 'disabled',
      scratchBaseDir: join(root, 'scratch'),
      extraReadRoots: [root],
      presets: [ToolchainPresets.node()],
      processGroup: group,
    });

    const runner = new AgentRunner({
      adapters: {
        fake: acp({ command: process.execPath, args: [scriptPath] }),
      },
      sandbox,
    });

    // 1. Breaking early out of `for await`
    const breakStream = runner.stream({
      prompt: 'Hang until break',
      cwd: root,
      env: { FAKE_ACP_MODE: 'cancel' },
    });
    for await (const ev of breakStream) {
      if (ev.type === 'thinking') {
        expect(group.trackedCount).toBe(1);
        break;
      }
    }
    const breakResp = await breakStream.result;
    expect(breakResp.ok).toBe(false);
    expect(breakResp.status).toBe('cancelled');
    expect(breakResp.error?.message).toBe('Agent stream aborted');
    expect(group.trackedCount).toBe(0);

    // 2. Throwing inside `for await`
    const throwStream = runner.stream({
      prompt: 'Hang until throw',
      cwd: root,
      env: { FAKE_ACP_MODE: 'cancel' },
    });
    await expect(
      (async () => {
        for await (const ev of throwStream) {
          if (ev.type === 'thinking') {
            expect(group.trackedCount).toBe(1);
            throw new Error('consumer failed');
          }
        }
      })(),
    ).rejects.toThrow('consumer failed');

    const throwResp = await throwStream.result;
    expect(throwResp.ok).toBe(false);
    expect(throwResp.status).toBe('cancelled');
    expect(throwResp.error?.message).toBe('Agent stream aborted');
    expect(group.trackedCount).toBe(0);
  });

  it('runs ClaudeStreamJsonAdapter fallback end-to-end inside Sandbox', async () => {
    const root = makeTempDir('cadre-agent-claude-');
    const scriptPath = join(root, 'fake-claude.cjs');
    writeFileSync(scriptPath, FAKE_CLAUDE_SCRIPT, 'utf8');
    const sandbox = createTestSandbox(join(root, 'scratch'), [root]);

    const runner = new AgentRunner({
      adapters: {
        claude: claude({
          cliCommand: process.execPath,
          extraArgs: [scriptPath],
        }),
      },
      sandbox,
    });

    const resp = await runner.run({
      prompt: 'Hello Claude fallback',
      cwd: root,
    });

    expect(resp.ok).toBe(true);
    expect(resp.adapter).toBe('claude');
    expect(resp.model).toBe('claude-sonnet-4-6');
    expect(resp.text).toBe('Claude heard: Hello Claude fallback');
    expect(resp.costUsd).toBeCloseTo(0.015, 6);
    expect(resp.usage?.input).toBe(200);
    expect(resp.usage?.freshInput).toBe(120);
    expect(resp.usage?.cacheRead).toBe(80);
    expect(resp.usage?.output).toBe(30);
    expect(resp.toolCalls).toEqual([{ name: 'Read', ok: true }]);
  });

  it('executes agentTask inside a Scheduler graph with mapResult and AgentTaskError retries', async () => {
    const root = makeTempDir('cadre-agent-graph-');
    const scriptPath = join(root, 'fake-acp.cjs');
    writeFileSync(scriptPath, FAKE_ACP_SCRIPT, 'utf8');
    const sandbox = createTestSandbox(join(root, 'scratch'), [root]);

    const runner = new AgentRunner({
      adapters: {
        fake: acp({ command: process.execPath, args: [scriptPath] }),
      },
      sandbox,
      rateLimitGate: 'none',
    });

    let attempts = 0;
    const graph = defineGraph('agent-graph-test', [
      agentTask({
        id: 'summarize',
        runner,
        request: { prompt: 'Graph prompt', cwd: root },
        mapResult: (resp) => (JSON.parse(resp.text) as { prompt: string }).prompt,
      }),
      agentTask({
        id: 'retry-rl',
        dependsOn: ['summarize'],
        runner,
        retry: { maxAttempts: 2, maxInfraRetries: 2, baseDelayMs: 1, maxDelayMs: 10, backoff: 'fixed' },
        request: () => {
          attempts += 1;
          return {
            prompt: 'Retry prompt',
            cwd: root,
            env: { FAKE_ACP_MODE: attempts === 1 ? 'rate_limit' : 'normal' },
          };
        },
      }),
    ]);

    const scheduler = new Scheduler({ concurrency: 2 });
    const runResult = await scheduler.run(graph, {});
    expect(runResult.status).toBe('completed');
    expect(runResult.rootOutputs['summarize']).toBe('Graph prompt');
    expect(attempts).toBe(2);

    // Direct throwOnFailure check (Scheduler rejects with GraphError wrapping AgentTaskError)
    const failingGraph = defineGraph('fail-graph', [
      agentTask({
        id: 'fail-node',
        runner,
        request: { prompt: 'fail', cwd: root, env: { FAKE_ACP_MODE: 'rate_limit' } },
      }),
    ]);
    let caught: unknown;
    try {
      await scheduler.run(failingGraph, {});
    } catch (err) {
      caught = err;
    }
    expect(caught).toBeInstanceOf(Error);
    expect((caught as Error).cause).toBeInstanceOf(AgentTaskError);
    expect(((caught as Error).cause as AgentTaskError).code).toBe('AGENT_RATE_LIMITED');
  });

  it('exposes RateLimitGate, CostEstimator, helper utilities, and typed AgentError codes', async () => {
    // RateLimitGate + AbortSignal cancellation code
    const gate = new RateLimitGate({ baseDelayMs: 500, maxDelayMs: 2_000, transportStormThreshold: 2 });
    expect(gate.recordTransportFailure()).toBe(0);
    expect(gate.recordTransportFailure()).toBe(500);
    expect(gate.isPaused()).toBe(true);

    const aborted = new AbortController();
    aborted.abort('stop waiting');
    await expect(gate.waitIfPaused(aborted.signal)).rejects.toMatchObject({
      name: 'AgentError',
      code: 'AGENT_CANCELLED',
    });
    gate.reset();
    expect(gate.isPaused()).toBe(false);

    // Invalid config throws AgentError with AGENT_INVALID_CONFIG
    expect(() => new RateLimitGate({ backoffMultiplier: 0.5 })).toThrow(AgentError);
    try {
      new RateLimitGate({ backoffMultiplier: 0.5 });
    } catch (err) {
      expect(err).toBeInstanceOf(AgentError);
      expect((err as AgentError).code).toBe('AGENT_INVALID_CONFIG');
    }

    // CostEstimator
    expect(DEFAULT_MODEL_PRICING['claude-sonnet-4-6']).toBeDefined();
    const warned: string[] = [];
    const estimator = new CostEstimator({
      onUnknownModel: (m) => warned.push(m),
    });
    const est = estimator.estimate(2_000, 1_000, 'claude-sonnet-4-6', 1_000, 0);
    expect(est.totalCost).toBeCloseTo(0.0183, 6);
    expect(CostEstimator.formatUsd(est.totalCost)).toBe('$0.0183');
    estimator.estimate(100, 100, 'unseen-model');
    estimator.estimate(100, 100, 'unseen-model');
    expect(warned).toEqual(['unseen-model']);

    // Helpers & adapter factories
    expect(classifyAgentError('HTTP 429 rate limit; Retry-After: 7')).toEqual({
      kind: 'rate-limit',
      retryAfterMs: 7_000,
    });
    expect(parseRetryAfterMs('try again in 15s')).toBe(15_000);
    expect(
      extractMcpLoopbackPorts({
        a: { transport: 'http', url: 'http://127.0.0.1:4100/mcp' },
        b: { transport: 'http', url: 'https://example.com/mcp' },
      }),
    ).toEqual([4100]);
    expect(formatAgentEvent({ type: 'thinking', text: 'plan' })).toBe('[thinking] plan\n');
    expect(isProgressAgentEvent({ type: 'text', text: 'hi' })).toBe(true);
    expect(isProgressAgentEvent({ type: 'raw', stream: 'stderr', text: 'err' })).toBe(false);

    // Built-in launch profiles prepareLaunch sanity check & credential redaction
    const copilotLaunch = await copilot({ noCustomInstructions: true, authToken: 'gho_secret_tok' }).prepareLaunch(
      { prompt: 'hi', cwd: tmpdir(), env: { MY_API_KEY: 'sk-123', SAFE_FLAG: 'yes' } },
      true,
    );
    expect(copilotLaunch.command).toBe('copilot');
    expect(copilotLaunch.args).toContain('--acp');
    expect(copilotLaunch.args).toContain('--no-custom-instructions');
    expect(copilotLaunch.env['COPILOT_GITHUB_TOKEN']).toBe('[REDACTED]');
    expect(copilotLaunch.env['MY_API_KEY']).toBe('[REDACTED]');
    expect(copilotLaunch.env['SAFE_FLAG']).toBe('yes');
    expect('scratchFiles' in (copilotLaunch as unknown as Record<string, unknown>)).toBe(false);

    const agyLaunch = await antigravity({
      authSeed: { unifiedSession: true, tokenJson: '{"access_token":"oauth-secret"}' },
    }).prepareLaunch({ prompt: 'hi', cwd: tmpdir() }, false);
    expect(agyLaunch.command).toBe('agy');
    expect(agyLaunch.args).toEqual(['acp', '--stdio']);
    expect(agyLaunch.allowLocalLoopback).toBe(true);
    expect('scratchFiles' in (agyLaunch as unknown as Record<string, unknown>)).toBe(false);
    expect(JSON.stringify(agyLaunch)).not.toContain('oauth-secret');

    const dshLaunch = await deepseek().prepareLaunch({ prompt: 'hi', cwd: tmpdir() }, true);
    expect(dshLaunch.command).toBe('dsh');
    expect(dshLaunch.args).toEqual(['--profile', 'acp']);
  });

  it('routes explicit per-adapter rateLimitGate maps through Rust for both run() and stream()', async () => {
    const root = makeTempDir('cadre-agent-explicit-gate-');
    const scriptPath = join(root, 'fake-acp.cjs');
    writeFileSync(scriptPath, FAKE_ACP_SCRIPT, 'utf8');
    const sandbox = createTestSandbox(join(root, 'scratch'), [root]);

    const gate = new RateLimitGate({ baseDelayMs: 120, maxDelayMs: 10_000 });
    const runner = new AgentRunner({
      adapters: {
        fake: acp({ command: process.execPath, args: [scriptPath] }),
      },
      sandbox,
      rateLimitGate: { fake: gate },
    });

    expect(runner.getRateLimitGate('fake')).toBe(gate);

    // 1. A rate-limited run records the failure on the caller-supplied explicit gate.
    const rlResp = await runner.run({
      prompt: 'trigger 429',
      cwd: root,
      env: { FAKE_ACP_MODE: 'rate_limit' },
    });
    expect(rlResp.ok).toBe(false);
    expect(rlResp.error?.kind).toBe('rate-limit');
    expect(gate.isPaused()).toBe(true);
    expect(gate.getState().consecutiveRateLimits).toBe(1);

    // Replace the 2s Retry-After pause with a fast 120ms pause for deterministic timing.
    gate.reset();
    gate.recordRateLimit(120);
    expect(gate.isPaused()).toBe(true);

    // 2. stream() waits on the explicit gate, reports queueDelayMs, and resets gate on success.
    const stream = runner.stream({ prompt: 'after stream pause', cwd: root });
    for await (const _ev of stream) {
      // drain
    }
    const streamResp = await stream.result;
    expect(streamResp.ok).toBe(true);
    expect(streamResp.queueDelayMs).toBeGreaterThanOrEqual(80);
    expect(gate.getState().consecutiveRateLimits).toBe(0);

    // 3. run() also waits on the explicit gate and reports queueDelayMs.
    gate.recordRateLimit(120);
    const runResp = await runner.run({ prompt: 'after run pause', cwd: root });
    expect(runResp.ok).toBe(true);
    expect(runResp.queueDelayMs).toBeGreaterThanOrEqual(80);
    expect(gate.getState().consecutiveRateLimits).toBe(0);

    // 4. Aborting while paused returns a clean cancelled response (does not throw) for both run() and stream().
    gate.recordRateLimit(10_000);
    const runAbort = new AbortController();
    setTimeout(() => runAbort.abort('aborted while queued in run'), 40);
    const cancelledRun = await runner.run({
      prompt: 'cancelled while paused',
      cwd: root,
      signal: runAbort.signal,
    });
    expect(cancelledRun.ok).toBe(false);
    expect(cancelledRun.status).toBe('cancelled');
    expect(cancelledRun.error?.code).toBe('AGENT_CANCELLED');
    expect(cancelledRun.error?.message).toBe('aborted while queued in run');

    const streamAbort = new AbortController();
    setTimeout(() => streamAbort.abort('aborted while queued in stream'), 40);
    const cancelledStream = runner.stream({
      prompt: 'cancelled stream while paused',
      cwd: root,
      signal: streamAbort.signal,
    });
    for await (const _ev of cancelledStream) {
      // drain
    }
    const cancelledStreamResp = await cancelledStream.result;
    expect(cancelledStreamResp.ok).toBe(false);
    expect(cancelledStreamResp.status).toBe('cancelled');
    expect(cancelledStreamResp.error?.code).toBe('AGENT_CANCELLED');
    expect(cancelledStreamResp.error?.message).toBe('aborted while queued in stream');

    gate.reset();
  });
});
