import { describe, expect, it, vi } from 'vitest';
import {
  AgentLauncher,
  BackendRegistry,
  HostProvider,
  ProviderRegistry,
  SandboxProvider,
  SandboxService,
  formatAgentOutputStream,
  runCliInvocation,
  sessionToCommandExecutor,
  type CommandExecutor,
  type IsolationSession,
} from '../../src/runtime/index.js';
import { CopilotBackend } from '../../src/runtime/backend/copilot-backend.js';
import { captureBaseline, verifyCommand } from '../../src/diagnostics/index.js';

describe('Unified CommandExecutor & SandboxProvider', () => {
  it('adapts HostProvider sessions as CommandExecutor and supports asyncDispose', async () => {
    const provider = new HostProvider();
    await using session = await provider.createSession({});
    expect(session.confined).toBe(false);

    const executor = sessionToCommandExecutor(session);
    const res = await executor.run({
      command: process.execPath,
      args: ['-e', 'process.stdout.write("hello-host")'],
    });
    expect(res.exitCode).toBe(0);
    expect(res.stdout).toBe('hello-host');
  });

  it('registers SandboxProvider in ProviderRegistry and runs commands via SandboxSession (unconfined mode)', async () => {
    const registry = new ProviderRegistry();
    const service = new SandboxService({
      confinementEnabled: false,
      scratchBaseDir: '/tmp/cadre-sandbox-provider-test',
    });
    registry.register(new SandboxProvider(service));

    const health = await registry.healthCheck('sandbox');
    expect(health.healthy).toBe(true);

    const provider = registry.resolve('sandbox');
    await using session = await provider.createSession({ networkMode: 'none' });
    const executor = sessionToCommandExecutor(session);
    const res = await executor.run({
      command: process.execPath,
      args: ['-e', 'process.stdout.write("from-sandbox-session")'],
      cwd: process.cwd(),
    });
    expect(res.exitCode).toBe(0);
    expect(res.stdout).toBe('from-sandbox-session');
  });

  it('adapts legacy IsolationSession implementations without run() via sessionToCommandExecutor', async () => {
    const legacySession: IsolationSession = {
      sessionId: 'legacy-1',
      async exec(command, args) {
        return { exitCode: 0, stdout: `${command}:${args.join(',')}`, stderr: '' };
      },
      async destroy() {},
      async [Symbol.asyncDispose]() {},
    };
    const executor = sessionToCommandExecutor(legacySession);
    const res = await executor.run({ command: 'echo', args: ['a', 'b'] });
    expect(res.exitCode).toBe(0);
    expect(res.stdout).toBe('echo:a,b');
  });

  it('routes runCliInvocation through options.executor when provided', async () => {
    const run = vi.fn(async () => ({
      exitCode: 0,
      stdout: 'Total tokens: 123',
      stderr: '',
      durationMs: 12,
      timedOut: false,
    }));
    const executor: CommandExecutor = { confined: true, run };
    const logger = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };

    const result = await runCliInvocation({
      cliCommand: 'my-agent',
      args: ['--flag'],
      invocation: {
        agent: 'coder',
        workItemId: '7',
        phase: 3,
        contextPath: '/tmp/ctx.json',
        outputPath: '/tmp/out.md',
      },
      worktreePath: '/tmp/wt',
      config: { agent: { backend: 'custom' }, environment: { extraPath: [] } },
      logger,
      backendName: 'custom',
      timeout: 5000,
      options: { executor },
    });

    expect(run).toHaveBeenCalledTimes(1);
    expect(result.success).toBe(true);
    expect(result.tokenUsage).toEqual({
      input: 0,
      output: 0,
      total: 123,
      model: 'unknown',
      status: 'estimated',
    });
    expect(result.tokenUsageSource).toBe('text');
  });

  it('allows verifyCommand and captureBaseline to execute via a custom CommandExecutor', async () => {
    const calls: string[] = [];
    const executor: CommandExecutor = {
      confined: true,
      async run(req) {
        calls.push(req.command);
        return { exitCode: 0, stdout: 'ok', stderr: '', durationMs: 5, timedOut: false };
      },
    };

    const verifyRes = await verifyCommand({
      command: 'npm run build',
      cwd: '/tmp/wt',
      timeout: 5000,
      maxFixRounds: 1,
      executor,
      onFixNeeded: vi.fn(),
    });
    expect(verifyRes.exitCode).toBe(0);

    const baseline = await captureBaseline({
      cwd: '/tmp/wt',
      buildCommand: 'npm run build',
      testCommand: 'npm test',
      executor,
    });
    expect(baseline.buildExitCode).toBe(0);
    expect(baseline.testExitCode).toBe(0);
    expect(calls).toEqual(['npm run build', 'npm run build', 'npm test']);
  });

  it('supports isolated BackendRegistry instances and backendName hint in formatAgentOutputStream', () => {
    const customRegistry = new BackendRegistry(false);
    expect(customRegistry.list()).toEqual([]);

    const line = JSON.stringify({ type: 'assistant.message', data: { content: 'hello copilot' } });
    expect(formatAgentOutputStream(line, 'copilot')).toBe('hello copilot');
  });

  it('enforces 3-axis inactivityTimeoutMs in HostSession.run()', async () => {
    const provider = new HostProvider();
    await using session = await provider.createSession({});
    const res = await session.run({
      command: process.execPath,
      args: ['-e', 'setTimeout(() => {}, 5000)'],
      inactivityTimeoutMs: 60,
    });
    expect(res.timedOut).toBe(true);
    expect(res.timeoutAxis).toBe('inactivity');
  });

  it('supports configurable envPrefix in runCliInvocation (custom prefix and disabled)', async () => {
    const capturedEnvs: Array<Record<string, string | undefined> | undefined> = [];
    const executor: CommandExecutor = {
      confined: false,
      async run(req) {
        capturedEnvs.push(req.env);
        return { exitCode: 0, stdout: '', stderr: '', durationMs: 1, timedOut: false };
      },
    };
    const logger = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };
    const base = {
      cliCommand: 'my-agent',
      args: [],
      invocation: {
        agent: 'coder',
        workItemId: '42',
        phase: 2,
        contextPath: '/tmp/ctx.json',
        outputPath: '/tmp/out.md',
      },
      worktreePath: '/tmp/wt',
      config: { agent: { backend: 'custom' }, environment: { extraPath: [] } },
      logger,
      backendName: 'custom',
      timeout: 5000,
      options: { executor },
    };

    await runCliInvocation({ ...base, envPrefix: 'MYAPP' });
    await runCliInvocation({ ...base, envPrefix: '' });

    expect(capturedEnvs[0]?.MYAPP_WORK_ITEM_ID).toBe('42');
    expect(capturedEnvs[0]?.MYAPP_PHASE).toBe('2');
    expect(capturedEnvs[0]?.MYAPP_WORKTREE_PATH).toBe('/tmp/wt');
    expect(capturedEnvs[0]?.CADRE_WORK_ITEM_ID).toBeUndefined();
    expect(capturedEnvs[1]?.CADRE_WORK_ITEM_ID).toBeUndefined();
    expect(capturedEnvs[1]?.MYAPP_WORK_ITEM_ID).toBeUndefined();
  });

  it('merges env overrides onto process.env, closes stdin, short-circuits aborts, and enforces destroy() in HostSession', async () => {
    const provider = new HostProvider();
    const session = await provider.createSession({});

    // Env merge preserves PATH so `node` resolves, while applying override
    const envRes = await session.run({
      command: process.execPath,
      args: ['-e', 'process.stdout.write(process.env.CUSTOM_HOST_TEST_VAR ?? "")'],
      env: { CUSTOM_HOST_TEST_VAR: 'merged-ok' },
    });
    expect(envRes.exitCode).toBe(0);
    expect(envRes.stdout).toBe('merged-ok');

    // Stdin is closed when omitted so stdin readers terminate cleanly instead of hanging
    const stdinRes = await session.run({
      command: process.execPath,
      args: ['-e', 'process.stdin.resume(); process.stdin.on("end", () => process.stdout.write("eof"));'],
      timeoutMs: 2_000,
    });
    expect(stdinRes.exitCode).toBe(0);
    expect(stdinRes.stdout).toBe('eof');

    // Pre-aborted signal short-circuits without spawning
    const aborted = new AbortController();
    aborted.abort();
    const abortRes = await session.run({
      command: process.execPath,
      args: ['-e', 'process.stdout.write("should-not-run")'],
      signal: aborted.signal,
    });
    expect(abortRes.cancelled).toBe(true);
    expect(abortRes.stdout).toBe('');

    await session.destroy();
    await expect(session.run({ command: process.execPath, args: ['-v'] })).rejects.toThrow(/destroyed/);
  });

  it('enforces policy.envAllowlist and rejects unsupported networkMode in SandboxProvider', async () => {
    const service = new SandboxService({
      confinementEnabled: false,
      scratchBaseDir: '/tmp/cadre-sandbox-allowlist-test',
    });
    const provider = new SandboxProvider(service);
    expect(provider.capabilities().networkModes).toEqual(['none', 'full']);
    await expect(provider.createSession({ networkMode: 'allowlist' })).rejects.toThrow(/allowlist/i);

    await using session = await provider.createSession({
      networkMode: 'none',
      envAllowlist: ['ALLOWED_VAR', 'PATH'],
    });
    const res = await session.run({
      command: process.execPath,
      args: ['-e', 'process.stdout.write(JSON.stringify({ a: process.env.ALLOWED_VAR, b: process.env.BLOCKED_VAR }))'],
      cwd: process.cwd(),
      env: { ALLOWED_VAR: 'yes', BLOCKED_VAR: 'no' },
    });
    expect(res.exitCode).toBe(0);
    expect(JSON.parse(res.stdout)).toEqual({ a: 'yes' });
  });

  it('allows CopilotBackend to run under confined container executor without throwing on host receipt', async () => {
    const run = vi.fn(async (_req: { args?: readonly string[] }) => ({
      exitCode: 0,
      stdout: JSON.stringify({ type: 'result', data: { exitCode: 0, usage: { inputTokens: 10, outputTokens: 5 } } }),
      stderr: '',
      durationMs: 10,
      timedOut: false,
    }));
    const containerExecutor: CommandExecutor = {
      confined: true,
      supportsWritableRoots: false,
      run,
    };
    const logger = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };
    const backend = new CopilotBackend(
      { agent: { backend: 'copilot', backends: { copilot: { cliCommand: 'copilot' } } }, environment: { extraPath: [] } },
      logger,
    );
    const result = await backend.invoke(
      {
        agent: 'coder',
        workItemId: '1',
        phase: 1,
        contextPath: '/tmp/ctx.json',
        outputPath: '/tmp/out.md',
        prompt: 'hi',
      },
      '/tmp/wt',
      { executor: containerExecutor },
    );
    expect(result.success).toBe(true);
    expect(run).toHaveBeenCalledOnce();
    const argsPassed = run.mock.calls[0]?.[0]?.args ?? [];
    expect(argsPassed).not.toContain('--usage-output-file');
  });

  it('gives per-call options.sandbox precedence over launcher-default executor and handles whitespace backendName', async () => {
    const defaultExecutor: CommandExecutor = {
      confined: false,
      run: vi.fn(async () => ({ exitCode: 0, stdout: 'from-default', stderr: '', durationMs: 1, timedOut: false })),
    };
    const perCallSandbox = {
      confined: false,
      exec: vi.fn(async () => ({ exitCode: 0, stdout: 'from-sandbox', stderr: '', durationMs: 1, timedOut: false })),
    };
    let seenOpts: { executor?: CommandExecutor; sandbox?: unknown } | undefined;
    const launcher = new AgentLauncher(
      { agent: { backend: 'custom' }, environment: { extraPath: [] } },
      { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() },
      {
        executor: defaultExecutor,
        backend: {
          name: 'custom',
          init: async () => {},
          invoke: async (inv, _wt, opts) => {
            seenOpts = opts;
            return {
              agent: inv.agent,
              success: true,
              exitCode: 0,
              timedOut: false,
              duration: 1,
              stdout: '',
              stderr: '',
              tokenUsage: null,
              outputPath: inv.outputPath,
              outputExists: true,
            };
          },
        },
      },
    );
    await launcher.launchAgent(
      { agent: 'coder', workItemId: '1', phase: 1, contextPath: '/tmp/ctx.json', outputPath: '/tmp/out.md' },
      '/tmp/wt',
      { sandbox: perCallSandbox },
    );
    expect(seenOpts?.executor).toBeUndefined();
    expect(seenOpts?.sandbox).toBe(perCallSandbox);
    expect(() => formatAgentOutputStream('plain line', '   ')).not.toThrow();
  });
});
