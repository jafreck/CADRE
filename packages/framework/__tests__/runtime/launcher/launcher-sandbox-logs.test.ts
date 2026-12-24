import { afterAll, afterEach, describe, expect, it, vi } from 'vitest';
import { lstat, mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { tmpdir } from 'node:os';
import { randomUUID } from 'node:crypto';
import {
  AgentLauncher,
  AgentLogStreamWriter,
  DEFAULT_AGENT_LOG_TAIL_CHARS,
  SandboxPolicyError,
  SandboxProfileSchema,
  SandboxService,
  SandboxUnavailableError,
  ThreeAxisTimeoutController,
  buildLinuxBwrapArgs,
  buildMacSeatbeltProfile,
  createAgentBackend,
  formatAgentOutputStream,
  readAgentLogMetaFiles,
  readAgentLogTail,
  type AgentInvocation,
  type AgentLogMetadata,
  type BackendRuntimeConfig,
  type LoggerLike,
  type SandboxExecRequest,
  type SandboxExecResult,
  type SandboxExecutor,
} from '@cadre-dev/framework';
import * as runtimeBarrel from '@cadre-dev/framework/runtime';

const TEST_ROOT = resolve(import.meta.dirname, '.tmp-launcher-sandbox-logs-tests');
const createdDirs: string[] = [];

async function makeWorkDir(): Promise<string> {
  const dir = join(TEST_ROOT, randomUUID());
  await mkdir(dir, { recursive: true });
  createdDirs.push(dir);
  return dir;
}

afterEach(async () => {
  while (createdDirs.length > 0) {
    const dir = createdDirs.pop()!;
    await rm(dir, { recursive: true, force: true });
  }
});

afterAll(async () => {
  await rm(TEST_ROOT, { recursive: true, force: true });
});

function makeLogger(): LoggerLike {
  return {
    debug: vi.fn(),
    info: vi.fn(),
    warn: vi.fn(),
    error: vi.fn(),
  };
}

function makeRuntimeConfig(backend: 'copilot' | 'claude', model = 'gpt-5'): BackendRuntimeConfig {
  return {
    agent: {
      backend,
      model,
      timeout: 30_000,
      backends: {
        copilot: { cliCommand: 'copilot' },
        claude: { cliCommand: 'claude' },
      },
    },
    environment: {
      extraPath: [],
    },
  };
}

function makeInvocation(worktreePath: string, overrides: Partial<AgentInvocation> = {}): AgentInvocation {
  return {
    agent: 'implementer',
    workItemId: 'item-42',
    phase: 3,
    contextPath: join(worktreePath, 'ctx.json'),
    outputPath: join(worktreePath, 'out.md'),
    prompt: 'Implement the feature.',
    ...overrides,
  };
}

describe('Framework barrel exports for sandbox, logs, and three-axis timeout', () => {
  it('exports sandbox, logs, and ThreeAxisTimeoutController from both root and runtime barrels', () => {
    expect(SandboxService).toBe(runtimeBarrel.SandboxService);
    expect(SandboxProfileSchema).toBe(runtimeBarrel.SandboxProfileSchema);
    expect(SandboxUnavailableError).toBe(runtimeBarrel.SandboxUnavailableError);
    expect(SandboxPolicyError).toBe(runtimeBarrel.SandboxPolicyError);
    expect(buildMacSeatbeltProfile).toBe(runtimeBarrel.buildMacSeatbeltProfile);
    expect(buildLinuxBwrapArgs).toBe(runtimeBarrel.buildLinuxBwrapArgs);
    expect(AgentLogStreamWriter).toBe(runtimeBarrel.AgentLogStreamWriter);
    expect(formatAgentOutputStream).toBe(runtimeBarrel.formatAgentOutputStream);
    expect(readAgentLogMetaFiles).toBe(runtimeBarrel.readAgentLogMetaFiles);
    expect(readAgentLogTail).toBe(runtimeBarrel.readAgentLogTail);
    expect(DEFAULT_AGENT_LOG_TAIL_CHARS).toBe(runtimeBarrel.DEFAULT_AGENT_LOG_TAIL_CHARS);
    expect(ThreeAxisTimeoutController).toBe(runtimeBarrel.ThreeAxisTimeoutController);
  });
});

describe('AgentLauncher + SandboxExecutor integration', () => {
  const posixConfinement = process.platform === 'darwin' || process.platform === 'linux';

  function usagePath(request: SandboxExecRequest): string {
    const args = request.args ?? [];
    const index = args.indexOf('--usage-output-file');
    if (index < 0 || !args[index + 1]) throw new Error('Missing receipt path');
    return args[index + 1]!;
  }

  it.runIf(posixConfinement)('collects a cumulative Copilot receipt without granting a read-only role any workspace writes', async () => {
    const worktreePath = await makeWorkDir();
    const readonlySource = await makeWorkDir();
    const capturedRequests: SandboxExecRequest[] = [];
    const streamedChunks: Array<{ chunk: string; stream: 'stdout' | 'stderr' }> = [];

    const jsonlChunk1 = `${JSON.stringify({ type: 'assistant.message', data: { content: 'Working on task...', outputTokens: 2 } })}\n`;
    const jsonlChunk2 = `${JSON.stringify({
      type: 'result',
      exitCode: 0,
    })}\n`;

    const sandbox: SandboxExecutor = {
      confined: true,
      exec: vi.fn(async (req: SandboxExecRequest): Promise<SandboxExecResult> => {
        capturedRequests.push(req);
        await writeFile(usagePath(req), JSON.stringify({
          modelMetrics: { 'gpt-5': { usage: { inputTokens: 120, outputTokens: 45, cacheReadTokens: 20 } } },
        }));
        req.onOutputChunk?.(jsonlChunk1, 'stdout');
        req.onOutputChunk?.('warning: minor notice\n', 'stderr');
        req.onOutputChunk?.(jsonlChunk2, 'stdout');
        return {
          exitCode: 0,
          stdout: jsonlChunk1 + jsonlChunk2,
          stderr: 'warning: minor notice\n',
          durationMs: 42,
          timedOut: false,
        };
      }),
    };

    const config = makeRuntimeConfig('copilot', 'gpt-5');
    const logger = makeLogger();
    const backend = createAgentBackend(config, logger);
    const launcher = new AgentLauncher(config, logger, { backend, sandbox });

    const result = await launcher.launchAgent(
      makeInvocation(worktreePath, { sessionId: 'sess-1' }),
      worktreePath,
      {
        writableRoots: [],
        readableRoots: [readonlySource],
        inactivityTimeoutMs: 5_000,
        progressTimeoutMs: 15_000,
        onData: (chunk, stream) => streamedChunks.push({ chunk, stream }),
      },
    );

    expect(result.success).toBe(true);
    expect(result.stdout).toBe('Working on task...');
    expect(result.tokenUsageSource).toBe('usage-file');
    expect(result.tokenUsage).toMatchObject({ input: 120, output: 45, cachedInput: 20, status: 'complete' });
    expect(capturedRequests).toHaveLength(1);

    const req = capturedRequests[0]!;
    expect(req.command).toBe('copilot');
    expect(req.profile).toBe('online-agent');
    expect(req.cwd).toBe(worktreePath);
    expect(req.args).toContain('--usage-output-file');
    const receiptRoot = dirname(usagePath(req));
    expect(req.writableRoots).toEqual([receiptRoot]);
    expect(receiptRoot).not.toBe(worktreePath);
    expect(receiptRoot).not.toBe(tmpdir());
    await expect(lstat(receiptRoot)).rejects.toMatchObject({ code: 'ENOENT' });
    expect(req.readableRoots).toEqual([readonlySource]);
    expect(req.timeoutMs).toBe(30_000);
    expect(req.inactivityTimeoutMs).toBe(5_000);
    expect(req.progressTimeoutMs).toBe(15_000);
    expect(req.env).toEqual({
      CADRE_WORK_ITEM_ID: 'item-42',
      CADRE_WORKTREE_PATH: worktreePath,
      CADRE_PHASE: '3',
      CADRE_SESSION_ID: 'sess-1',
    });

    expect(streamedChunks).toEqual([
      { chunk: jsonlChunk1, stream: 'stdout' },
      { chunk: 'warning: minor notice\n', stream: 'stderr' },
      { chunk: jsonlChunk2, stream: 'stdout' },
    ]);
  });

  it.runIf(posixConfinement).each(['default', 'explicit'])('preserves %s workspace grants across an unsupported receipt option retry', async (kind) => {
    const worktreePath = await makeWorkDir();
    const roots = kind === 'explicit' ? [await makeWorkDir()] : undefined;
    const requests: SandboxExecRequest[] = [];
    const sandbox: SandboxExecutor = {
      confined: true,
      async exec(request) {
        requests.push(request);
        const unsupported = request.args?.includes('--usage-output-file');
        return { exitCode: unsupported ? 1 : 0, stdout: '', stderr: unsupported ? "error: unknown option '--usage-output-file'" : '', durationMs: 1, timedOut: false };
      },
    };
    const backend = createAgentBackend(makeRuntimeConfig('copilot'), makeLogger());
    const result = await backend.invoke(makeInvocation(worktreePath), worktreePath, { sandbox, writableRoots: roots });
    expect(result.success).toBe(true);
    expect(requests).toHaveLength(2);
    const [first, retry] = requests;
    const receiptRoot = dirname(usagePath(first!));
    expect(first!.writableRoots).toEqual([...(roots ?? [worktreePath]), receiptRoot]);
    expect(retry!.writableRoots).toEqual(roots);
    expect(retry!.args).not.toContain('--usage-output-file');
    await expect(lstat(receiptRoot)).rejects.toMatchObject({ code: 'ENOENT' });
  });

  it.runIf(posixConfinement)('does not re-dispatch when another option was rejected', async () => {
    const worktree = await makeWorkDir();
    const exec = vi.fn(async () => ({
      exitCode: 1, stdout: '', stderr: "error: unknown option '--other'\nAvailable: --usage-output-file", durationMs: 1, timedOut: false,
    }));
    const backend = createAgentBackend(makeRuntimeConfig('copilot'), makeLogger());
    const result = await backend.invoke(makeInvocation(worktree), worktree, { sandbox: { confined: true, exec } });
    expect(result.success).toBe(false);
    expect(exec).toHaveBeenCalledOnce();
  });

  it('executes ClaudeBackend through injected SandboxExecutor and forwards timeoutAxis on timeout', async () => {
    const worktreePath = await makeWorkDir();
    const capturedRequests: SandboxExecRequest[] = [];
    const streamedChunks: Array<{ chunk: string; stream: 'stdout' | 'stderr' }> = [];

    const claudeEnvelope = JSON.stringify({
      type: 'result',
      result: 'Done from Claude',
      is_error: false,
      model: 'claude-sonnet-4-5',
      usage: {
        input_tokens: 100,
        output_tokens: 50,
        cache_read_input_tokens: 30,
      },
    });

    const sandbox: SandboxExecutor = {
      confined: true,
      exec: vi.fn(async (req: SandboxExecRequest): Promise<SandboxExecResult> => {
        capturedRequests.push(req);
        req.onOutputChunk?.(claudeEnvelope, 'stdout');
        return {
          exitCode: 0,
          stdout: claudeEnvelope,
          stderr: '',
          durationMs: 25,
          timedOut: false,
        };
      }),
    };

    const config = makeRuntimeConfig('claude', 'claude-sonnet-4-5');
    const logger = makeLogger();
    const backend = createAgentBackend(config, logger);
    const launcher = new AgentLauncher(config, logger, { backend });

    const okResult = await launcher.launchAgent(makeInvocation(worktreePath), worktreePath, {
      sandbox,
      writableRoots: [worktreePath],
      readableRoots: [worktreePath],
      inactivityTimeoutMs: 4_000,
      progressTimeoutMs: 12_000,
      onData: (chunk, stream) => streamedChunks.push({ chunk, stream }),
    });

    expect(okResult.success).toBe(true);
    expect(okResult.stdout).toBe('Done from Claude');
    expect(okResult.tokenUsage).toEqual({
      input: 130,
      freshInput: 100,
      output: 50,
      cachedInput: 30,
      model: 'claude-sonnet-4-5',
      status: 'complete',
    });
    expect(capturedRequests).toHaveLength(1);
    expect(capturedRequests[0]!.command).toBe('claude');
    expect(capturedRequests[0]!.profile).toBe('online-agent');
    expect(capturedRequests[0]!.writableRoots).toEqual([worktreePath]);
    expect(capturedRequests[0]!.readableRoots).toEqual([worktreePath]);
    expect(streamedChunks).toEqual([{ chunk: claudeEnvelope, stream: 'stdout' }]);

    const timeoutSandbox: SandboxExecutor = {
      confined: true,
      exec: vi.fn(async (): Promise<SandboxExecResult> => ({
        exitCode: 124,
        stdout: '',
        stderr: 'Process timed out (inactivity)',
        durationMs: 4_000,
        timedOut: true,
        timeoutAxis: 'inactivity',
      })),
    };

    const timedOutResult = await launcher.launchAgent(makeInvocation(worktreePath), worktreePath, {
      sandbox: timeoutSandbox,
      inactivityTimeoutMs: 4_000,
    });

    expect(timedOutResult.success).toBe(false);
    expect(timedOutResult.timedOut).toBe(true);
    expect(timedOutResult.timeoutAxis).toBe('inactivity');
  });
});

describe('AgentLauncher + agentLogDir live streaming integration', () => {
  it('writes running meta.json before exit, streams chunks live to .log, and updates meta.json to ok', async () => {
    const baseDir = await makeWorkDir();
    const worktreePath = join(baseDir, 'worktree');
    const agentLogDir = join(baseDir, 'agent-logs');
    await mkdir(worktreePath, { recursive: true });

    const invocationId = 'stage3-impl-01';
    const expectedMetaPath = join(agentLogDir, `${invocationId}.meta.json`);
    const expectedLogPath = join(agentLogDir, `${invocationId}.log`);

    let midFlightStatus: string | undefined;
    const callerChunks: Array<{ chunk: string; stream: 'stdout' | 'stderr' }> = [];

    const claudeEnvelope = JSON.stringify({
      type: 'result',
      result: 'Implemented module cleanly.',
      is_error: false,
      model: 'claude-sonnet-4-5',
      usage: {
        input_tokens: 200,
        output_tokens: 80,
        cache_read_input_tokens: 50,
      },
    });

    const sandbox: SandboxExecutor = {
      confined: true,
      exec: vi.fn(async (req: SandboxExecRequest): Promise<SandboxExecResult> => {
        // Verify <id>.meta.json is already on disk with status: 'running' while agent executes.
        const runningMeta = JSON.parse(await readFile(expectedMetaPath, 'utf-8')) as AgentLogMetadata;
        midFlightStatus = runningMeta.status;

        req.onOutputChunk?.(`${claudeEnvelope}\n`, 'stdout');
        req.onOutputChunk?.('diagnostic line\n', 'stderr');
        return {
          exitCode: 0,
          stdout: `${claudeEnvelope}\n`,
          stderr: 'diagnostic line\n',
          durationMs: 123,
          timedOut: false,
        };
      }),
    };

    const config = makeRuntimeConfig('claude', 'claude-sonnet-4-5');
    const logger = makeLogger();
    const backend = createAgentBackend(config, logger);
    const launcher = new AgentLauncher(config, logger, {
      backend,
      sandbox,
      agentLogDir,
    });

    const result = await launcher.launchAgent(makeInvocation(worktreePath), worktreePath, {
      logInvocationId: invocationId,
      logMeta: { stage: 'stage3', unitId: 'unit-core', attempt: 2 },
      onData: (chunk, stream) => callerChunks.push({ chunk, stream }),
    });

    expect(result.success).toBe(true);
    expect(midFlightStatus).toBe('running');
    expect(callerChunks).toEqual([
      { chunk: `${claudeEnvelope}\n`, stream: 'stdout' },
      { chunk: 'diagnostic line\n', stream: 'stderr' },
    ]);

    const entries = await readAgentLogMetaFiles(agentLogDir);
    expect(entries).toHaveLength(1);
    const meta = entries[0]!.meta;
    expect(meta.id).toBe(invocationId);
    expect(meta.stage).toBe('stage3');
    expect(meta.role).toBe('implementer');
    expect(meta.unitId).toBe('unit-core');
    expect(meta.attempt).toBe(2);
    expect(meta.status).toBe('ok');
    expect(meta.completedAt).toBeDefined();
    expect(meta.inputTokens).toBe(250);
    expect(meta.cachedTokens).toBe(50);
    expect(meta.outputTokens).toBe(80);

    const tail = await readAgentLogTail(expectedLogPath);
    expect(tail.raw).toContain(claudeEnvelope);
    expect(tail.raw).toContain('[stderr] diagnostic line\n');
    expect(tail.formatted).toContain('Implemented module cleanly.');
    expect(tail.formatted).toContain('[stderr] diagnostic line');
  });

  it('writes fallback stdout/stderr when 0 chunks streamed and marks meta.json failed on non-zero exit', async () => {
    const baseDir = await makeWorkDir();
    const worktreePath = join(baseDir, 'worktree');
    const agentLogDir = join(baseDir, 'agent-logs');
    await mkdir(worktreePath, { recursive: true });

    const invocationId = 'stage3-fail-02';
    const sandbox: SandboxExecutor = {
      confined: true,
      exec: vi.fn(async (): Promise<SandboxExecResult> => ({
        // Deliberately emit 0 chunks via onOutputChunk to exercise fallback persistence.
        exitCode: 1,
        stdout: 'partial output before crash\n',
        stderr: 'fatal: compilation error\n',
        durationMs: 77,
        timedOut: false,
      })),
    };

    const config = makeRuntimeConfig('copilot', 'gpt-5');
    const logger = makeLogger();
    const backend = createAgentBackend(config, logger);
    const launcher = new AgentLauncher(config, logger, {
      backend,
      sandbox,
      agentLogDir,
    });

    const result = await launcher.launchAgent(makeInvocation(worktreePath), worktreePath, {
      logInvocationId: invocationId,
    });

    expect(result.success).toBe(false);

    const entries = await readAgentLogMetaFiles(agentLogDir);
    expect(entries).toHaveLength(1);
    expect(entries[0]!.meta.status).toBe('failed');
    expect(entries[0]!.meta.error).toContain('fatal: compilation error');

    const tail = await readAgentLogTail(entries[0]!.logPath);
    expect(tail.raw).toBe('partial output before crash\n[stderr] fatal: compilation error\n');
  });

  it('transitions meta.json from running to failed when backend.invoke throws', async () => {
    const baseDir = await makeWorkDir();
    const worktreePath = join(baseDir, 'worktree');
    const agentLogDir = join(baseDir, 'agent-logs');
    await mkdir(worktreePath, { recursive: true });

    const invocationId = 'stage3-throw-03';
    const sandbox: SandboxExecutor = {
      confined: true,
      exec: vi.fn(async () => {
        throw new SandboxPolicyError('Writable root overlaps protected root');
      }),
    };

    const config = makeRuntimeConfig('copilot', 'gpt-5');
    const logger = makeLogger();
    const backend = createAgentBackend(config, logger);
    const launcher = new AgentLauncher(config, logger, {
      backend,
      sandbox,
      agentLogDir,
    });

    await expect(
      launcher.launchAgent(makeInvocation(worktreePath), worktreePath, {
        logInvocationId: invocationId,
      }),
    ).rejects.toThrow('Writable root overlaps protected root');

    const entries = await readAgentLogMetaFiles(agentLogDir);
    expect(entries).toHaveLength(1);
    expect(entries[0]!.meta.status).toBe('failed');
    expect(entries[0]!.meta.error).toBe('Writable root overlaps protected root');
    expect(entries[0]!.meta.completedAt).toBeDefined();
  });

  it('uses the DeepSeek Harness model option for log metadata instead of the generic agent.model', async () => {
    const baseDir = await makeWorkDir();
    const worktreePath = join(baseDir, 'worktree');
    const agentLogDir = join(baseDir, 'agent-logs');
    await mkdir(worktreePath, { recursive: true });
    const baseConfig = makeRuntimeConfig('claude');
    const config: BackendRuntimeConfig = {
      ...baseConfig,
      agent: {
        ...baseConfig.agent,
        backend: 'deepseek',
        model: 'claude-sonnet-4.6',
        backends: { ...baseConfig.agent.backends, deepseek: { model: 'deepseek-chat' } },
      },
    };
    const backend = {
      name: 'deepseek',
      init: async () => {},
      invoke: async (invocation: AgentInvocation) => ({
        agent: invocation.agent,
        success: true,
        exitCode: 0,
        timedOut: false,
        duration: 1,
        stdout: '',
        stderr: '',
        tokenUsage: null,
        outputPath: invocation.outputPath,
        outputExists: true,
      }),
    };
    const launcher = new AgentLauncher(config, makeLogger(), { backend, agentLogDir });

    await launcher.launchAgent(makeInvocation(worktreePath), worktreePath, {
      logInvocationId: 'dsh-model',
    });

    const entries = await readAgentLogMetaFiles(agentLogDir);
    expect(entries[0]?.meta.model).toBe('deepseek-chat');
  });

  it('uses the Antigravity model option for log metadata instead of the generic agent.model', async () => {
    const baseDir = await makeWorkDir();
    const worktreePath = join(baseDir, 'worktree');
    const agentLogDir = join(baseDir, 'agent-logs');
    await mkdir(worktreePath, { recursive: true });
    const baseConfig = makeRuntimeConfig('claude');
    const config: BackendRuntimeConfig = {
      ...baseConfig,
      agent: {
        ...baseConfig.agent,
        backend: 'antigravity',
        model: 'claude-sonnet-4.6',
        backends: { ...baseConfig.agent.backends, antigravity: { model: 'gemini-2.5-pro' } },
      },
    };
    const backend = {
      name: 'antigravity',
      init: async () => {},
      invoke: async (invocation: AgentInvocation) => ({
        agent: invocation.agent,
        success: true,
        exitCode: 0,
        timedOut: false,
        duration: 1,
        stdout: '',
        stderr: '',
        tokenUsage: null,
        outputPath: invocation.outputPath,
        outputExists: true,
      }),
    };
    const launcher = new AgentLauncher(config, makeLogger(), { backend, agentLogDir });

    await launcher.launchAgent(makeInvocation(worktreePath), worktreePath, {
      logInvocationId: 'agy-model',
    });

    const entries = await readAgentLogMetaFiles(agentLogDir);
    expect(entries[0]?.meta.model).toBe('gemini-2.5-pro');
  });
});
