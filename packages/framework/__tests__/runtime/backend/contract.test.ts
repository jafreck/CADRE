import { describe, it, expect } from 'vitest';
import {
  getAgentBackendOptions,
  normalizeAgentBackendName,
  ensureValidAgentBackendName,
  type BackendRuntimeConfig,
} from '../../../src/runtime/backend/contract.js';

function makeConfig(): BackendRuntimeConfig {
  return {
    agent: {
      backend: 'copilot',
      timeout: 300_000,
      backends: {
        copilot: { cliCommand: 'copilot', agentDir: '.github/agents' },
        claude: { cliCommand: 'claude' },
      },
    },
    environment: { extraPath: [] },
  };
}

describe('backend contract helpers', () => {
  it('normalizes backend names', () => {
    expect(normalizeAgentBackendName('  CoPiLot  ')).toBe('copilot');
  });

  it('validates backend names', () => {
    expect(() => ensureValidAgentBackendName('  ', 'selection')).toThrow(/must be a non-empty string/);
  });

  it('reads configured backend options', () => {
    const options = getAgentBackendOptions<{ cliCommand?: string; agentDir?: string }>(makeConfig(), 'copilot');
    expect(options).toEqual({ cliCommand: 'copilot', agentDir: '.github/agents' });
  });

  it('normalizes backend lookup names case-insensitively', () => {
    const options = getAgentBackendOptions<{ cliCommand?: string; agentDir?: string }>(makeConfig(), '  CoPiLot ');
    expect(options).toEqual({ cliCommand: 'copilot', agentDir: '.github/agents' });
  });

  it('reads DeepSeek Harness options for the deepseek name', () => {
    const config = makeConfig();
    const deepseekOpts = { cliCommand: 'dsh-alt', approvalPolicy: 'never', profile: 'headless' };
    config.agent.backends = { ...config.agent.backends, deepseek: deepseekOpts };

    expect(getAgentBackendOptions(config, 'deepseek')).toEqual(deepseekOpts);
    expect(getAgentBackendOptions(config, 'deepseek-harness')).toBeUndefined();
    expect(getAgentBackendOptions(config, 'dsh')).toBeUndefined();
  });

  it('reads Antigravity options for the antigravity name', () => {
    const config = makeConfig();
    const agyOpts = { cliCommand: 'agy-alt', outputFormat: 'stream-json', mode: 'auto' };
    config.agent.backends = { ...config.agent.backends, antigravity: agyOpts };

    expect(getAgentBackendOptions(config, 'antigravity')).toEqual(agyOpts);
    expect(getAgentBackendOptions(config, 'agy')).toBeUndefined();
  });

  it('throws when configured backend options are not objects', () => {
    const config = makeConfig();
    config.agent.backends = {
      custom: 'invalid' as unknown as Record<string, unknown>,
    };

    expect(() => getAgentBackendOptions(config, 'custom')).toThrow(/configured options must be an object/);
  });
});
