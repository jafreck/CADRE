import { describe, expect, it } from 'vitest';
import { existsSync, readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const testDir = dirname(fileURLToPath(import.meta.url));
const packageDir = resolve(testDir, '..');
const packageJsonPath = resolve(packageDir, 'package.json');
const packageJson = JSON.parse(readFileSync(packageJsonPath, 'utf8')) as {
  main?: string;
  types?: string;
  exports?: Record<string, { types?: string; default?: string }>;
  typesVersions?: Record<string, Record<string, string[]>>;
};

const expectedExports: Record<string, { types: string; default: string }> = {
  '.': {
    types: './dist/index.d.ts',
    default: './dist/index.js',
  },
  './core': {
    types: './dist/core/index.d.ts',
    default: './dist/core/index.js',
  },
  './runtime': {
    types: './dist/runtime/index.d.ts',
    default: './dist/runtime/index.js',
  },
  './engine': {
    types: './dist/engine/index.d.ts',
    default: './dist/engine/index.js',
  },
  './flow': {
    types: './dist/flow/index.d.ts',
    default: './dist/flow/index.js',
  },
  './notifications': {
    types: './dist/notifications/index.d.ts',
    default: './dist/notifications/index.js',
  },
  './util/fs': {
    types: './dist/engine/util/fs.d.ts',
    default: './dist/engine/util/fs.js',
  },
};

const expectedTypesVersions = {
  '*': {
    core: ['dist/core/index.d.ts'],
    runtime: ['dist/runtime/index.d.ts'],
    engine: ['dist/engine/index.d.ts'],
    flow: ['dist/flow/index.d.ts'],
    notifications: ['dist/notifications/index.d.ts'],
    'util/fs': ['dist/engine/util/fs.d.ts'],
  },
};

describe('framework package contract', () => {
  it('uses dist artifacts in package metadata and explicit subpath exports', () => {
    expect(packageJson.main).toBe('./dist/index.js');
    expect(packageJson.types).toBe('./dist/index.d.ts');
    expect(packageJson.exports).toEqual(expectedExports);
    expect(packageJson.typesVersions).toEqual(expectedTypesVersions);
  });

  it('keeps all export targets scoped to dist artifacts', () => {
    const filesToCheck = [
      packageJson.main,
      packageJson.types,
      ...Object.values(expectedExports).flatMap((entry) => [entry.default, entry.types]),
    ].filter((value): value is string => Boolean(value));

    for (const relativePath of filesToCheck) {
      expect(relativePath.startsWith('./dist/')).toBe(true);
      if (relativePath.endsWith('.d.ts')) {
        expect(relativePath).toMatch(/^\.\/dist\/.+\.d\.ts$/);
      } else {
        expect(relativePath).toMatch(/^\.\/dist\/.+\.js$/);
      }
    }
  });

  it('has built dist artifacts for every declared export target and excludes typecheck-only fixtures', () => {
    const distDir = resolve(packageDir, 'dist');
    if (!existsSync(distDir)) {
      return;
    }

    const targets = [
      packageJson.main,
      packageJson.types,
      ...Object.values(expectedExports).flatMap((entry) => [entry.default, entry.types]),
    ].filter((value): value is string => Boolean(value));

    for (const relativePath of targets) {
      expect(existsSync(resolve(packageDir, relativePath))).toBe(true);
    }

    expect(existsSync(resolve(distDir, 'flow/contracts.typecheck.js'))).toBe(false);
    expect(existsSync(resolve(distDir, 'flow/contracts.typecheck.d.ts'))).toBe(false);
  });

  it('keeps runtime export surface stable across barrel modules', async () => {
    const rootApi = await import('../src/index.ts');
    const coreApi = await import('../src/core/index.ts');
    const runtimeApi = await import('../src/runtime/index.ts');
    const engineApi = await import('../src/engine/index.ts');
    const flowApi = await import('../src/flow/index.ts');
    const notificationsApi = await import('../src/notifications/index.ts');

    expect(Object.keys(rootApi).sort()).toEqual([
      'AgentLauncher',
      'CheckpointManager',
      'ClaudeBackend',
      'CopilotBackend',
      'CostEstimator',
      'CyclicDependencyError',
      'FileSystemCheckpointStore',
      'FleetCheckpointManager',
      'FleetEventBus',
      'FleetProgressWriter',
      'FlowContractError',
      'FlowCycleError',
      'FlowExecutionError',
      'FlowLoopExhaustionError',
      'FlowRunner',
      'FlowTimeoutError',
      'HostProvider',
      'HostSession',
      'IssueProgressWriter',
      'LogProvider',
      'Logger',
      'NotificationManager',
      'PhaseRegistry',
      'PreRunValidationSuite',
      'ProcessTracker',
      'ProviderRegistry',
      'RETRY_ORIGINAL',
      'RetryExecutor',
      'SessionQueue',
      'SlackProvider',
      'TaskQueue',
      'TokenTracker',
      'WebhookProvider',
      'WorkItemDag',
      '_resetLoginShellEnvCache',
      'baselineResultsSchema',
      'buildGateMap',
      'buildRegistry',
      'captureBaseline',
      'catchError',
      'clearGatePlugins',
      'computeRegressions',
      'conditional',
      'createAgentBackend',
      'createDiskValidator',
      'defineFlow',
      'diskValidator',
      'ensureValidAgentBackendName',
      'exec',
      'execShell',
      'extractCadreJson',
      'extractCadreJsonWithError',
      'extractFailures',
      'fromContext',
      'fromStep',
      'fromSteps',
      'gate',
      'gatedStep',
      'getAgentBackendOptions',
      'getPhase',
      'getPhaseCount',
      'getPhaseSubset',
      'getTrackedProcessCount',
      'hasAgentBackendFactory',
      'hasNotificationProviderFactory',
      'invalidateFlowSnapshot',
      'isCopilotCliInvocationError',
      'isLastPhase',
      'isProcessGroupAlive',
      'killAllTrackedProcesses',
      'killAllTrackedProcessesAsync',
      'listAgentBackendFactories',
      'listGatePlugins',
      'listNotificationProviderFactories',
      'loop',
      'map',
      'normalizeAgentBackendName',
      'parallel',
      'parseCopilotJsonl',
      'parseCopilotUsageFile',
      'phaseNames',
      'registerAgentBackendFactory',
      'registerAgentBackends',
      'registerGatePlugin',
      'registerNotificationProviderFactory',
      'resetAgentBackendFactories',
      'resetNotificationProviderFactories',
      'resolveLoginShellEnv',
      'sequence',
      'spawnProcess',
      'step',
      'stripVSCodeEnv',
      'subflow',
      'terminateProcessGroup',
      'trackProcess',
      'unregisterAgentBackendFactory',
      'unregisterGatePlugin',
      'unregisterNotificationProviderFactory',
      'validateFlowContracts',
      'verifyCommand',
      'writeAgentLog',
    ]);

    expect(Object.keys(coreApi).sort()).toEqual([
      'CostEstimator',
      'FleetEventBus',
      'Logger',
      'PreRunValidationSuite',
      'createDiskValidator',
      'diskValidator',
    ]);

    expect(Object.keys(runtimeApi).sort()).toEqual([
      'AgentLauncher',
      'ClaudeBackend',
      'CopilotBackend',
      'HostProvider',
      'HostSession',
      'ProcessTracker',
      'ProviderRegistry',
      'RETRY_ORIGINAL',
      'RetryExecutor',
      'TokenTracker',
      '_resetLoginShellEnvCache',
      'baselineResultsSchema',
      'captureBaseline',
      'computeRegressions',
      'createAgentBackend',
      'ensureValidAgentBackendName',
      'exec',
      'execShell',
      'extractCadreJson',
      'extractCadreJsonWithError',
      'extractFailures',
      'getAgentBackendOptions',
      'getTrackedProcessCount',
      'hasAgentBackendFactory',
      'isCopilotCliInvocationError',
      'isProcessGroupAlive',
      'killAllTrackedProcesses',
      'killAllTrackedProcessesAsync',
      'listAgentBackendFactories',
      'normalizeAgentBackendName',
      'parseCopilotJsonl',
      'parseCopilotUsageFile',
      'registerAgentBackendFactory',
      'registerAgentBackends',
      'resetAgentBackendFactories',
      'resolveLoginShellEnv',
      'spawnProcess',
      'stripVSCodeEnv',
      'terminateProcessGroup',
      'trackProcess',
      'unregisterAgentBackendFactory',
      'verifyCommand',
      'writeAgentLog',
    ]);

    expect(Object.keys(engineApi).sort()).toEqual([
      'CheckpointManager',
      'CyclicDependencyError',
      'FileSystemCheckpointStore',
      'FleetCheckpointManager',
      'FleetProgressWriter',
      'IssueProgressWriter',
      'PhaseRegistry',
      'RETRY_ORIGINAL',
      'RetryExecutor',
      'SessionQueue',
      'TaskQueue',
      'WorkItemDag',
      'buildGateMap',
      'buildRegistry',
      'clearGatePlugins',
      'getPhase',
      'getPhaseCount',
      'getPhaseSubset',
      'isLastPhase',
      'listGatePlugins',
      'phaseNames',
      'registerGatePlugin',
      'unregisterGatePlugin',
    ]);

    expect(Object.keys(flowApi).sort()).toEqual([
      'FlowContractError',
      'FlowCycleError',
      'FlowExecutionError',
      'FlowLoopExhaustionError',
      'FlowRunner',
      'FlowTimeoutError',
      'catchError',
      'conditional',
      'defineFlow',
      'fromContext',
      'fromStep',
      'fromSteps',
      'gate',
      'gatedStep',
      'invalidateFlowSnapshot',
      'loop',
      'map',
      'parallel',
      'sequence',
      'step',
      'subflow',
      'validateFlowContracts',
    ]);

    expect(Object.keys(notificationsApi).sort()).toEqual([
      'LogProvider',
      'NotificationManager',
      'SlackProvider',
      'WebhookProvider',
      'hasNotificationProviderFactory',
      'listNotificationProviderFactories',
      'registerNotificationProviderFactory',
      'resetNotificationProviderFactories',
      'unregisterNotificationProviderFactory',
    ]);
  });
});
