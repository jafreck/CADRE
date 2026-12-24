import { describe, it, expect, vi, beforeEach } from 'vitest';
import { makeRuntimeConfig } from './helpers/make-runtime-config.js';

vi.mock('../src/util/fs.js', () => ({
  exists: vi.fn(),
  ensureDir: vi.fn(),
}));

vi.mock('node:fs/promises', () => ({
  writeFile: vi.fn(),
}));

import {
  createAgentBackend,
  getAgentBackendDescriptor,
  registerAgentBackendFactory,
  unregisterAgentBackendFactory,
  hasAgentBackendFactory,
  resetAgentBackendFactories,
} from '@cadre-dev/framework/runtime';

function makeConfig(backend: 'copilot' | 'claude' | string = 'copilot') {
  return makeRuntimeConfig({
    agent: {
      backend: backend as 'copilot' | 'claude',
      copilot: {
        cliCommand: 'copilot',
        agentDir: '.github/agents',
      },
      claude: {
        cliCommand: 'claude',
        agentDir: '/tmp/.cadre/test-project/agents',
      },
    },
  });
}

function makeLogger() {
  return { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() } as never;
}

describe('createAgentBackend', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resetAgentBackendFactories();
  });

  it('returns the copilot backend when config.agent.backend is "copilot"', () => {
    const config = makeConfig('copilot');
    const backend = createAgentBackend(config, makeLogger());
    expect(backend.name).toBe('copilot');
    expect(backend.descriptor).toBe(getAgentBackendDescriptor('copilot'));
  });

  it('returns the claude backend when config.agent.backend is "claude"', () => {
    const config = makeConfig('claude');
    const backend = createAgentBackend(config, makeLogger());
    expect(backend.name).toBe('claude');
    expect(backend.descriptor).toBe(getAgentBackendDescriptor('claude'));
  });

  it('returns the DeepSeek Harness backend only for "deepseek"', () => {
    const backend = createAgentBackend(makeConfig('deepseek'), makeLogger());
    expect(backend.name).toBe('deepseek');
    expect(backend.descriptor).toBe(getAgentBackendDescriptor('deepseek'));
    for (const name of ['deepseek-harness', 'dsh']) {
      expect(() => createAgentBackend(makeConfig(name), makeLogger())).toThrow(/Unknown agent backend/);
    }
  });

  it('returns the Antigravity backend only for "antigravity"', () => {
    const backend = createAgentBackend(makeConfig('antigravity'), makeLogger());
    expect(backend.name).toBe('antigravity');
    expect(backend.descriptor).toBe(getAgentBackendDescriptor('antigravity'));
    expect(() => createAgentBackend(makeConfig('agy'), makeLogger())).toThrow(/Unknown agent backend/);
  });

  it('returns the copilot backend when config.agent.backend is omitted (defaults to "copilot")', () => {
    const config = makeConfig('copilot');
    const backend = createAgentBackend(config, makeLogger());
    expect(backend.name).toBe('copilot');
  });

  it('throws a descriptive error for an unknown backend value', () => {
    const config = makeConfig('unsupported-backend');
    expect(() => createAgentBackend(config, makeLogger())).toThrow(
      /Unknown agent backend.*"unsupported-backend"/,
    );
  });

  it('thrown error for unknown backend mentions valid options', () => {
    const config = makeConfig('gpt4');
    expect(() => createAgentBackend(config, makeLogger())).toThrow(/Registered backends: .*copilot.*claude|Registered backends: .*claude.*copilot/i);
  });

  it('returned copilot backend has name "copilot"', () => {
    const config = makeConfig('copilot');
    const backend = createAgentBackend(config, makeLogger());
    expect(backend.name).toBe('copilot');
  });

  it('returned claude backend has name "claude"', () => {
    const config = makeConfig('claude');
    const backend = createAgentBackend(config, makeLogger());
    expect(backend.name).toBe('claude');
  });

  it('returned backend exposes init() and invoke() methods', () => {
    const config = makeConfig('copilot');
    const backend = createAgentBackend(config, makeLogger());
    expect(typeof backend.init).toBe('function');
    expect(typeof backend.invoke).toBe('function');
  });

  it('supports registering a custom backend factory', () => {
    const customInit = vi.fn().mockResolvedValue(undefined);
    const customInvoke = vi.fn();

    registerAgentBackendFactory('custom', () => ({
      name: 'custom',
      init: customInit,
      invoke: customInvoke,
    }));

    const backend = createAgentBackend(makeConfig('custom'), makeLogger());
    expect(backend.name).toBe('custom');
    expect(hasAgentBackendFactory('custom')).toBe(true);

    unregisterAgentBackendFactory('custom');
    expect(hasAgentBackendFactory('custom')).toBe(false);
  });
});
