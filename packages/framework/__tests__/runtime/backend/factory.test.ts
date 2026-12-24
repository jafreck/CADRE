import { describe, it, expect, vi, beforeEach } from 'vitest';
import {
  createAgentBackend,
  registerAgentBackendFactory,
  registerAgentBackends,
  unregisterAgentBackendFactory,
  hasAgentBackendFactory,
  listAgentBackendFactories,
  resetAgentBackendFactories,
} from '../../../src/runtime/backend/factory.js';
import { AntigravityBackend } from '../../../src/runtime/backend/antigravity-backend.js';
import { CopilotBackend } from '../../../src/runtime/backend/copilot-backend.js';
import { ClaudeBackend } from '../../../src/runtime/backend/claude-backend.js';
import { DeepSeekHarnessBackend } from '../../../src/runtime/backend/deepseek-backend.js';
import type { BackendRuntimeConfig, LoggerLike } from '../../../src/runtime/backend/contract.js';

function makeConfig(backend: string = 'copilot'): BackendRuntimeConfig {
  return {
    agent: {
      backend,
      timeout: 300_000,
      backends: {
        copilot: { cliCommand: 'copilot', agentDir: '.github/agents' },
        claude: { cliCommand: 'claude' },
      },
    },
    environment: { extraPath: [] },
  };
}

function makeLogger(): LoggerLike {
  return { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };
}

describe('createAgentBackend', () => {
  beforeEach(() => {
    resetAgentBackendFactories();
  });

  it('resets built-in backend factories', () => {
    resetAgentBackendFactories();
    expect(hasAgentBackendFactory('copilot')).toBe(true);
    expect(hasAgentBackendFactory('claude')).toBe(true);
    expect(hasAgentBackendFactory('deepseek')).toBe(true);
    expect(hasAgentBackendFactory('antigravity')).toBe(true);
  });

  it('keeps built-in backends registered when custom backend is registered first', () => {
    registerAgentBackendFactory('custom-first', () => ({
      name: 'custom-first',
      init: async () => {},
      invoke: async () => ({
        agent: 'issue-analyst',
        success: true,
        exitCode: 0,
        timedOut: false,
        duration: 0,
        stdout: '',
        stderr: '',
        tokenUsage: null,
        outputPath: '',
        outputExists: true,
      }),
    }));

    expect(hasAgentBackendFactory('copilot')).toBe(true);
    expect(hasAgentBackendFactory('claude')).toBe(true);
    expect(hasAgentBackendFactory('custom-first')).toBe(true);
  });

  it('should return CopilotBackend for backend "copilot"', () => {
    const backend = createAgentBackend(makeConfig('copilot'), makeLogger());
    expect(backend).toBeInstanceOf(CopilotBackend);
    expect(backend.name).toBe('copilot');
  });

  it('should return ClaudeBackend for backend "claude"', () => {
    const backend = createAgentBackend(makeConfig('claude'), makeLogger());
    expect(backend).toBeInstanceOf(ClaudeBackend);
    expect(backend.name).toBe('claude');
  });

  it('should resolve the DeepSeek Harness backend only by the deepseek name', () => {
    const backend = createAgentBackend(makeConfig('deepseek'), makeLogger());
    expect(backend).toBeInstanceOf(DeepSeekHarnessBackend);
    expect(backend.name).toBe('deepseek');
    expect(hasAgentBackendFactory('deepseek-harness')).toBe(false);
    expect(hasAgentBackendFactory('dsh')).toBe(false);
  });

  it('should resolve the Antigravity backend only by the antigravity name', () => {
    const backend = createAgentBackend(makeConfig('antigravity'), makeLogger());
    expect(backend).toBeInstanceOf(AntigravityBackend);
    expect(backend.name).toBe('antigravity');
    expect(hasAgentBackendFactory('agy')).toBe(false);
  });

  it('should throw for unknown backend', () => {
    expect(() => createAgentBackend(makeConfig('unknown'), makeLogger())).toThrow(
      /Unknown agent backend.*"unknown"/,
    );
  });

  it('should allow registering and unregistering custom backend factories', () => {
    registerAgentBackendFactory('custom', () => ({
      name: 'custom',
      init: async () => {},
      invoke: async () => ({
        agent: 'issue-analyst',
        success: true,
        exitCode: 0,
        timedOut: false,
        duration: 0,
        stdout: '',
        stderr: '',
        tokenUsage: null,
        outputPath: '',
        outputExists: true,
      }),
    }));

    expect(hasAgentBackendFactory('custom')).toBe(true);
    expect(createAgentBackend(makeConfig('custom'), makeLogger()).name).toBe('custom');

    unregisterAgentBackendFactory('custom');
    expect(hasAgentBackendFactory('custom')).toBe(false);
  });

  it('supports batch backend registration', () => {
    registerAgentBackends([
      {
        name: 'batch-a',
        factory: () => ({
          name: 'batch-a',
          init: async () => {},
          invoke: async () => ({
            agent: 'issue-analyst',
            success: true,
            exitCode: 0,
            timedOut: false,
            duration: 0,
            stdout: '',
            stderr: '',
            tokenUsage: null,
            outputPath: '',
            outputExists: true,
          }),
        }),
      },
      {
        name: 'batch-b',
        factory: () => ({
          name: 'batch-b',
          init: async () => {},
          invoke: async () => ({
            agent: 'issue-analyst',
            success: true,
            exitCode: 0,
            timedOut: false,
            duration: 0,
            stdout: '',
            stderr: '',
            tokenUsage: null,
            outputPath: '',
            outputExists: true,
          }),
        }),
      },
    ]);

    expect(listAgentBackendFactories()).toEqual(expect.arrayContaining(['batch-a', 'batch-b', 'claude', 'copilot']));
  });

  it('normalizes backend names for registration and selection', () => {
    registerAgentBackendFactory('  custom-normalized  ', () => ({
      name: 'custom-normalized',
      init: async () => {},
      invoke: async () => ({
        agent: 'issue-analyst',
        success: true,
        exitCode: 0,
        timedOut: false,
        duration: 0,
        stdout: '',
        stderr: '',
        tokenUsage: null,
        outputPath: '',
        outputExists: true,
      }),
    }));

    const backend = createAgentBackend(makeConfig('  CUSTOM-NORMALIZED  '), makeLogger());
    expect(backend.name).toBe('custom-normalized');
  });

  it('throws for empty backend registration names', () => {
    expect(() => registerAgentBackendFactory('   ', () => ({
      name: 'nope',
      init: async () => {},
      invoke: async () => ({
        agent: 'issue-analyst',
        success: true,
        exitCode: 0,
        timedOut: false,
        duration: 0,
        stdout: '',
        stderr: '',
        tokenUsage: null,
        outputPath: '',
        outputExists: true,
      }),
    }))).toThrow(/must be a non-empty string/);
  });

  it('throws for empty backend selections', () => {
    expect(() => createAgentBackend(makeConfig('   '), makeLogger())).toThrow(/must be a non-empty string/);
  });

  it('permanently unregisters a built-in backend even before the first lookup', async () => {
    const { BackendRegistry } = await import('../../../src/runtime/backend/factory.js');
    const registry = new BackendRegistry(true);
    registry.unregister('copilot');
    expect(registry.has('copilot')).toBe(false);
    expect(registry.list()).not.toContain('copilot');
    expect(registry.getDescriptor('copilot')).toBeUndefined();
  });
});
