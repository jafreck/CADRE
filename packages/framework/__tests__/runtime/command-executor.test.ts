import { describe, expect, it, vi } from 'vitest';
import {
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
});
