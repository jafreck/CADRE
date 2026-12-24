import { describe, it, expect, beforeEach, vi } from 'vitest';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  AgentLauncher,
  createAgentBackend,
  formatAgentOutputStream,
  getAgentBackendDescriptor,
  listAgentBackendDescriptors,
  registerAgentBackendFactory,
  resetAgentBackendFactories,
  unregisterAgentBackendFactory,
  type AgentBackendDescriptor,
  type BackendLoggerLike,
  type BackendRuntimeConfig,
} from '../../../src/runtime/index.js';

function makeLogger(): BackendLoggerLike {
  return { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };
}

function makeConfig(backend: string): BackendRuntimeConfig {
  return {
    agent: {
      backend,
      model: 'generic-model',
      timeout: 30_000,
      copilot: { cliCommand: 'copilot', agentDir: '.github/agents' },
      claude: { cliCommand: 'claude', agentDir: '.claude/agents' },
      deepseek: { cliCommand: 'dsh', model: 'deepseek-chat' },
      antigravity: { cliCommand: 'agy', model: 'gemini-3' },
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
        tokenUsage: 0,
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
        usesGenericModel: false,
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
          invoke: async (_inv, _wt, opts) => {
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
      config.agent.deepseek = { cliCommand: 'dsh' };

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
});
