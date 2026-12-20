import { describe, expect, it } from 'vitest';
import { CadreConfigSchema } from '../src/config/schema.js';
import {
  isDeepSeekHarnessBackend,
  resolveBackendAgentDir,
  resolveBackendCliCommand,
} from '../src/config/backend-options.js';

const base = {
  projectName: 'test-project',
  platform: 'github' as const,
  repository: 'owner/repo',
  repoPath: '/tmp/repo',
  issues: { ids: [1] },
};

describe('CADRE backend option resolution', () => {
  it('recognizes the DeepSeek Harness aliases case-insensitively', () => {
    expect(isDeepSeekHarnessBackend('deepseek')).toBe(true);
    expect(isDeepSeekHarnessBackend('  DSH ')).toBe(true);
    expect(isDeepSeekHarnessBackend('deepseek-harness')).toBe(true);
    expect(isDeepSeekHarnessBackend('claude')).toBe(false);
  });

  it('resolves the DeepSeek Harness agent directory and CLI command', () => {
    const agent = CadreConfigSchema.parse({
      ...base,
      agent: {
        backend: 'deepseek',
        deepseek: { cliCommand: '/opt/dsh', agentDir: '/tmp/dsh-agents' },
      },
    }).agent;

    expect(resolveBackendAgentDir(agent)).toBe('/tmp/dsh-agents');
    expect(resolveBackendCliCommand(agent)).toBe('/opt/dsh');
    expect(resolveBackendAgentDir(agent, 'dsh')).toBe('/tmp/dsh-agents');
    expect(resolveBackendCliCommand(agent, 'deepseek-harness')).toBe('/opt/dsh');
  });

  it('prefers generic options for custom backends and falls back for unknown ones', () => {
    const agent = CadreConfigSchema.parse({
      ...base,
      agent: {
        backend: 'custom',
        copilot: { cliCommand: 'copilot', agentDir: '/tmp/copilot-agents' },
        backends: {
          custom: { cliCommand: 'custom-cli', agentDir: '/tmp/custom-agents' },
        },
      },
    }).agent;

    expect(resolveBackendAgentDir(agent)).toBe('/tmp/custom-agents');
    expect(resolveBackendCliCommand(agent)).toBe('custom-cli');
    expect(resolveBackendAgentDir(agent, 'unknown')).toBe('/tmp/copilot-agents');
    expect(resolveBackendCliCommand(agent, 'unknown')).toBe('copilot');
  });
});
