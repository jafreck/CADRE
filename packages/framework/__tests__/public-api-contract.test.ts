import { describe, expect, it } from 'vitest';
import { existsSync, readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const testDir = dirname(fileURLToPath(import.meta.url));
const packageDir = resolve(testDir, '..');
const packageJson = JSON.parse(readFileSync(resolve(packageDir, 'package.json'), 'utf8')) as {
  version: string;
  main?: string;
  types?: string;
  exports?: Record<string, { types?: string; default?: string }>;
  typesVersions?: Record<string, Record<string, string[]>>;
  dependencies?: Record<string, string>;
};

describe('@cadre-dev/framework public API contract', () => {
  it('declares 3 clean subpath exports and zero external runtime dependencies', () => {
    expect(packageJson.version).toMatch(/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/);
    expect(packageJson.dependencies).toBeUndefined();
    expect(packageJson.main).toBe('./dist/index.js');
    expect(packageJson.types).toBe('./dist/index.d.ts');
    expect(packageJson.exports).toEqual({
      '.': { types: './dist/index.d.ts', default: './dist/index.js' },
      './sandbox': { types: './dist/sandbox/index.d.ts', default: './dist/sandbox/index.js' },
      './agent': { types: './dist/agent/index.d.ts', default: './dist/agent/index.js' },
      './graph': { types: './dist/graph/index.d.ts', default: './dist/graph/index.js' },
    });
    expect(packageJson.typesVersions).toEqual({
      '*': {
        sandbox: ['dist/sandbox/index.d.ts'],
        agent: ['dist/agent/index.d.ts'],
        graph: ['dist/graph/index.d.ts'],
      },
    });
  });

  it('produces dist artifacts for every declared export target', () => {
    const distDir = resolve(packageDir, 'dist');
    if (!existsSync(distDir)) return;
    for (const entry of Object.values(packageJson.exports ?? {})) {
      if (entry.default) expect(existsSync(resolve(packageDir, entry.default))).toBe(true);
      if (entry.types) expect(existsSync(resolve(packageDir, entry.types))).toBe(true);
    }
  });

  it('keeps the runtime export surface clean and minimal across all subpaths', async () => {
    const rootApi = await import('../src/index.ts');
    const sandboxApi = await import('../src/sandbox/index.ts');
    const agentApi = await import('../src/agent/index.ts');
    const graphApi = await import('../src/graph/index.ts');

    expect(Object.keys(sandboxApi).sort()).toEqual([
      'AppContainerDriver',
      'BwrapDriver',
      'DirectDriver',
      'LOOPBACK_LISTENER_PORTS_ENV',
      'ProcessExecutionError',
      'Sandbox',
      'SandboxPolicyError',
      'SandboxUnavailableError',
      'SeatbeltDriver',
      'ThreeAxisTimeoutController',
      'WINDOWS_LOOPBACK_HANDLES_ENV',
      'WINDOWS_LOOPBACK_PORTS_ENV',
      'buildLinuxBwrapArgs',
      'buildLinuxHostPortForwardBootstrap',
      'buildLinuxLoopbackBootstrap',
      'buildMacSeatbeltProfile',
      'createPlatformSandboxDriver',
      'getTrackedProcessCount',
      'isProcessGroupAlive',
      'isWindowsSystemRoot',
      'killAllTrackedProcesses',
      'openHostPortForwarders',
      'resolveShellCommand',
      'resolveWindowsAppContainerLauncher',
      'runProcess',
      'serializeWindowsLauncherConfig',
      'stripVSCodeEnv',
      'trackProcess',
      'validateForwardHostPorts',
      'windowsAppContainerLauncherPath',
      'windowsProtectedSystemRoots',
    ]);

    expect(Object.keys(agentApi).sort()).toEqual([
      'AgentRunner',
      'AntigravityAdapter',
      'ClaudeAdapter',
      'CopilotAdapter',
      'CostEstimator',
      'DEFAULT_MODEL_PRICING',
      'DeepSeekAdapter',
      'FileAgentLogSink',
      'RateLimitGate',
      'antigravity',
      'claude',
      'copilot',
      'deepseek',
      'formatAgentEvent',
      'isProgressAgentEvent',
    ]);

    expect(Object.keys(graphApi).sort()).toEqual([
      'AgentTaskError',
      'GraphCycleError',
      'GraphError',
      'GraphLoopExhaustionError',
      'GraphTimeoutError',
      'Scheduler',
      'agentTask',
      'branch',
      'chain',
      'defineGraph',
      'executeWithRetry',
      'expand',
      'forEach',
      'invalidateCheckpoint',
      'isValidSegment',
      'loop',
      'planDag',
      'task',
    ]);

    const expectedRoot = [
      'AgentRunner',
      'AgentTaskError',
      'AntigravityAdapter',
      'AppContainerDriver',
      'BwrapDriver',
      'ClaudeAdapter',
      'CopilotAdapter',
      'CostEstimator',
      'DEFAULT_MODEL_PRICING',
      'DeepSeekAdapter',
      'DirectDriver',
      'FileAgentLogSink',
      'GraphCycleError',
      'GraphError',
      'GraphLoopExhaustionError',
      'GraphTimeoutError',
      'ProcessExecutionError',
      'RateLimitGate',
      'Sandbox',
      'SandboxPolicyError',
      'SandboxUnavailableError',
      'Scheduler',
      'SeatbeltDriver',
      'ThreeAxisTimeoutController',
      'agentTask',
      'antigravity',
      'branch',
      'chain',
      'claude',
      'copilot',
      'createPlatformSandboxDriver',
      'deepseek',
      'defineGraph',
      'executeWithRetry',
      'expand',
      'forEach',
      'formatAgentEvent',
      'invalidateCheckpoint',
      'isProgressAgentEvent',
      'loop',
      'planDag',
      'runProcess',
      'task',
    ];
    expect(Object.keys(rootApi).sort()).toEqual(expectedRoot);
  });
});
