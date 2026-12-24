import { describe, expect, it } from 'vitest';
import { CadreConfigSchema } from '../src/config/schema.js';
import {
  registerAgentBackendFactory,
  resetAgentBackendFactories,
} from '@cadre-dev/framework/runtime';
import {
  getBackendWorkspaceSpec,
  getCadreArtifactPatterns,
  isAntigravityBackend,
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
  it('recognizes only deepseek as the DeepSeek Harness backend name', () => {
    expect(isDeepSeekHarnessBackend('deepseek')).toBe(true);
    expect(isDeepSeekHarnessBackend('  DEEPSEEK ')).toBe(true);
    expect(isDeepSeekHarnessBackend('deepseek-harness')).toBe(false);
    expect(isDeepSeekHarnessBackend('dsh')).toBe(false);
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
  });

  it('recognizes only antigravity as the Antigravity backend name', () => {
    expect(isAntigravityBackend('antigravity')).toBe(true);
    expect(isAntigravityBackend('  ANTIGRAVITY ')).toBe(true);
    expect(isAntigravityBackend('agy')).toBe(false);
    expect(isAntigravityBackend('claude')).toBe(false);
  });

  it('resolves the Antigravity agent directory and CLI command', () => {
    const agent = CadreConfigSchema.parse({
      ...base,
      agent: {
        backend: 'antigravity',
        antigravity: { cliCommand: '/opt/agy', agentDir: '/tmp/agy-agents' },
      },
    }).agent;

    expect(resolveBackendAgentDir(agent)).toBe('/tmp/agy-agents');
    expect(resolveBackendCliCommand(agent)).toBe('/opt/agy');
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

  it('derives workspace specs and artifact patterns from backend descriptors', () => {
    resetAgentBackendFactories();
    try {
      expect(getBackendWorkspaceSpec('copilot').excludeDirs).toEqual(['.github/agents/']);
      expect(getBackendWorkspaceSpec('claude').mcpConfig?.relPath).toBe('.claude/settings.local.json');
      expect(getBackendWorkspaceSpec('deepseek').agentFiles).toBeUndefined();
      expect(getBackendWorkspaceSpec('antigravity').agentFiles?.destRelDir).toBe('.agents/agents');
      expect(getCadreArtifactPatterns()).toEqual(
        expect.arrayContaining(['.cadre/', 'task-', '.github/agents/', '.claude/agents/', '.dsh/', '.agents/']),
      );

      registerAgentBackendFactory(
        'custom-ws',
        () => ({
          name: 'custom-ws',
          init: async () => {},
          invoke: async () => ({
            agent: 'code-writer',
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
        {
          name: 'custom-ws',
          workspace: {
            excludeDirs: ['.custom-ws/'],
            mcpConfig: { relPath: '.custom-ws/mcp.json' },
          },
        },
      );

      expect(getBackendWorkspaceSpec('custom-ws')).toEqual({
        excludeDirs: ['.custom-ws/'],
        mcpConfig: { relPath: '.custom-ws/mcp.json' },
      });
      expect(getCadreArtifactPatterns()).toContain('.custom-ws/');
    } finally {
      resetAgentBackendFactories();
    }
  });
});
