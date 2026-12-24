import { describe, it, expect, beforeEach, vi } from 'vitest';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  AgentLauncher,
  createAgentBackend,
  createJsonlProgressTracker,
  formatAgentOutputStream,
  getAgentBackendDescriptor,
  listAgentBackendDescriptors,
  registerAgentBackendFactory,
  resetAgentBackendFactories,
  unregisterAgentBackendFactory,
  type AgentBackendDescriptor,
  type AgentInvocationOptions,
  type LoggerLike,
  type BackendRuntimeConfig,
} from '../../../src/runtime/index.js';

function makeLogger(): LoggerLike {
  return { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };
}

function makeConfig(backend: string): BackendRuntimeConfig {
  return {
    agent: {
      backend,
      model: 'generic-model',
      timeout: 30_000,
      backends: {
        copilot: { cliCommand: 'copilot', agentDir: '.github/agents' },
        claude: { cliCommand: 'claude', agentDir: '.claude/agents' },
        deepseek: { cliCommand: 'dsh', model: 'deepseek-chat' },
        antigravity: { cliCommand: 'agy', model: 'gemini-3' },
      },
    },
    environment: { extraPath: [] },
  };
}

describe('unified AgentBackend descriptor interface', () => {
  beforeEach(() => {
    resetAgentBackendFactories();
  });

  it('registers descriptors matching every built-in backend instance', () => {
    const descriptors = listAgentBackendDescriptors();
    expect(descriptors.map((d) => d.name)).toEqual([
      'antigravity',
      'claude',
      'copilot',
      'deepseek',
    ]);

    for (const name of ['copilot', 'claude', 'deepseek', 'antigravity'] as const) {
      const config = makeConfig(name);
      const backend = createAgentBackend(config, makeLogger());
      const descriptor = getAgentBackendDescriptor(name);
      expect(descriptor).toBeDefined();
      expect(backend.descriptor).toBe(descriptor);
      expect(backend.getDefaultModel?.()).toBe(descriptor?.resolveConfiguredModel?.(config));
    }
  });

  it('keeps built-in descriptor metadata when overriding a factory without a new descriptor', () => {
    const customFactory = () => ({
      name: 'copilot',
      init: async () => {},
      invoke: async () => ({
        agent: 'code-writer',
        success: true,
        exitCode: 0,
        timedOut: false,
        duration: 1,
        stdout: '',
        stderr: '',
        tokenUsage: null,
        outputPath: '',
        outputExists: true,
      }),
    });

    registerAgentBackendFactory('copilot', customFactory);
    const descriptor = getAgentBackendDescriptor('copilot');
    expect(descriptor?.defaultCliCommand).toBe('copilot');
    expect(descriptor?.workspace?.excludeDirs).toEqual(['.github/agents/']);
  });

  it('uses custom backend descriptor for log model resolution and output stream formatting', async () => {
    const logDir = await mkdtemp(join(tmpdir(), 'cadre-custom-backend-'));
    try {
      const customDescriptor: AgentBackendDescriptor = {
        name: 'acme',
        defaultCliCommand: 'acme-cli',
        resolveConfiguredModel: () => 'acme-model-v2',
        workspace: {
          excludeDirs: ['.acme/'],
          mcpConfig: { relPath: '.acme/mcp.json' },
        },
        formatOutputEvent: (parsed, _raw, context) => {
          if (parsed['kind'] === 'acme-say' && typeof parsed['msg'] === 'string') {
            context.segments.push({ kind: 'line', text: `[acme] ${parsed['msg']}` });
            return true;
          }
          return false;
        },
      };

      registerAgentBackendFactory(
        'acme',
        () => ({
          name: 'acme',
          descriptor: customDescriptor,
          init: async () => {},
          invoke: async (_inv, _wt, opts?: AgentInvocationOptions) => {
            opts?.onData?.('{"kind":"acme-say","msg":"hello world"}\n', 'stdout');
            return {
              agent: 'code-writer',
              success: true,
              exitCode: 0,
              timedOut: false,
              duration: 5,
              stdout: 'hello world',
              stderr: '',
              tokenUsage: null,
              outputPath: '',
              outputExists: true,
            };
          },
        }),
        customDescriptor,
      );

      expect(formatAgentOutputStream('{"kind":"acme-say","msg":"hello world"}\n')).toBe('[acme] hello world');

      const launcher = new AgentLauncher(makeConfig('acme'), makeLogger(), { agentLogDir: logDir });
      await launcher.launchAgent(
        {
          agent: 'code-writer',
          workItemId: '99',
          phase: 3,
          contextPath: join(logDir, 'ctx.json'),
          outputPath: join(logDir, 'out.md'),
        },
        logDir,
        { logInvocationId: 'acme-1' },
      );

      const meta = JSON.parse(await readFile(join(logDir, 'acme-1.meta.json'), 'utf-8')) as { model: string };
      expect(meta.model).toBe('acme-model-v2');

      unregisterAgentBackendFactory('acme');
      expect(getAgentBackendDescriptor('acme')).toBeUndefined();
    } finally {
      await rm(logDir, { recursive: true, force: true });
    }
  });

  it('logs "unknown" when a backend explicitly disables generic model fallback and sets no model', async () => {
    const logDir = await mkdtemp(join(tmpdir(), 'cadre-nomodel-backend-'));
    try {
      const config = makeConfig('deepseek');
      config.agent.backends = { ...config.agent.backends, deepseek: { cliCommand: 'dsh' } };

      const launcher = new AgentLauncher(config, makeLogger(), {
        agentLogDir: logDir,
        backend: {
          name: 'deepseek',
          descriptor: getAgentBackendDescriptor('deepseek'),
          getDefaultModel: () => undefined,
          init: async () => {},
          invoke: async () => ({
            agent: 'code-writer',
            success: true,
            exitCode: 0,
            timedOut: false,
            duration: 1,
            stdout: '',
            stderr: '',
            tokenUsage: null,
            outputPath: '',
            outputExists: true,
          }),
        },
      });

      await launcher.launchAgent(
        {
          agent: 'code-writer',
          workItemId: '1',
          phase: 1,
          contextPath: join(logDir, 'ctx.json'),
          outputPath: join(logDir, 'out.md'),
        },
        logDir,
        { logInvocationId: 'dsh-1' },
      );

      const meta = JSON.parse(await readFile(join(logDir, 'dsh-1.meta.json'), 'utf-8')) as { model: string };
      expect(meta.model).toBe('unknown');
    } finally {
      await rm(logDir, { recursive: true, force: true });
    }
  });

  it('tracks JSONL progress generically via createJsonlProgressTracker and built-in descriptors', () => {
    const copilot = getAgentBackendDescriptor('copilot')!.isProgressEvent!;
    const deepseek = getAgentBackendDescriptor('deepseek')!.isProgressEvent!;
    const antigravity = getAgentBackendDescriptor('antigravity')!.isProgressEvent!;
    expect(getAgentBackendDescriptor('claude')!.isProgressEvent).toBeUndefined();

    const tracker = createJsonlProgressTracker(copilot);
    expect(tracker('{"type":"assistant.message","data":{}}\n', 'stderr')).toBe(false);
    expect(tracker('{"type":"session.heartbeat"}\n', 'stdout')).toBe(false);
    expect(tracker('not json\n', 'stdout')).toBe(false);
    expect(tracker('{"type":"assistant.', 'stdout')).toBe(false);
    expect(tracker('message_delta"}\n', 'stdout')).toBe(true);

    expect(deepseek({ type: 'tool_call' })).toBe(true);
    expect(deepseek({ type: 'status' })).toBe(false);

    expect(antigravity({ event: 'step_update', step_update: { step_type: 'agent_response' } })).toBe(true);
    expect(antigravity({ event: 'step_update', step_update: { step_type: 'tool' } })).toBe(true);
    expect(antigravity({ event: 'init' })).toBe(false);
    expect(antigravity({ event: 'result' })).toBe(false);
  });

  it('automatically derives isProgressChunk from backend descriptor when progressTimeoutMs is set', async () => {
    let seenOptions: AgentInvocationOptions | undefined;
    const launcher = new AgentLauncher(makeConfig('deepseek'), makeLogger(), {
      backend: {
        name: 'deepseek',
        descriptor: getAgentBackendDescriptor('deepseek'),
        init: async () => {},
        invoke: async (_inv, _wt, opts?: AgentInvocationOptions) => {
          seenOptions = opts;
          return {
            agent: 'code-writer',
            success: true,
            exitCode: 0,
            timedOut: false,
            duration: 1,
            stdout: '',
            stderr: '',
            tokenUsage: null,
            outputPath: '',
            outputExists: true,
          };
        },
      },
    });

    await launcher.launchAgent(
      {
        agent: 'code-writer',
        workItemId: '1',
        phase: 1,
        contextPath: '/tmp/ctx.json',
        outputPath: '/tmp/out.md',
      },
      '/tmp',
      { progressTimeoutMs: 5_000 },
    );

    expect(seenOptions?.isProgressChunk).toBeTypeOf('function');
    expect(seenOptions?.isProgressChunk?.('{"type":"status"}\n', 'stdout')).toBe(false);
    expect(seenOptions?.isProgressChunk?.('{"type":"text","text":"hi"}\n', 'stdout')).toBe(true);

    const customTracker = vi.fn(() => false);
    await launcher.launchAgent(
      {
        agent: 'code-writer',
        workItemId: '1',
        phase: 1,
        contextPath: '/tmp/ctx.json',
        outputPath: '/tmp/out.md',
      },
      '/tmp',
      { progressTimeoutMs: 5_000, isProgressChunk: customTracker },
    );
    expect(seenOptions?.isProgressChunk).toBe(customTracker);
  });
});
