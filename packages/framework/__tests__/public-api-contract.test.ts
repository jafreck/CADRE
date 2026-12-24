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
  './flow': {
    types: './dist/flow/index.d.ts',
    default: './dist/flow/index.js',
  },
  './util/fs': {
    types: './dist/util/fs.d.ts',
    default: './dist/util/fs.js',
  },
  './workspace': {
    types: './dist/workspace/index.d.ts',
    default: './dist/workspace/index.js',
  },
};

const expectedTypesVersions = {
  '*': {
    core: ['dist/core/index.d.ts'],
    runtime: ['dist/runtime/index.d.ts'],
    flow: ['dist/flow/index.d.ts'],
    'util/fs': ['dist/util/fs.d.ts'],
    workspace: ['dist/workspace/index.d.ts'],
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
    const flowApi = await import('../src/flow/index.ts');
    const fsApi = await import('../src/util/fs.ts');
    const workspaceApi = await import('../src/workspace/index.ts');

    expect(Object.keys(rootApi).sort()).toEqual([
      'AgentLauncher',
      'AgentLogStreamWriter',
      'AntigravityBackend',
      'ClaudeBackend',
      'CopilotBackend',
      'CostEstimator',
      'CowSeedCache',
      'DEFAULT_AGENT_LOG_TAIL_CHARS',
      'DEFAULT_INFRA_ERROR_RULES',
      'DEFAULT_MODEL_PRICING',
      'DeepSeekHarnessBackend',
      'FlowCycleError',
      'FlowExecutionError',
      'FlowLoopExhaustionError',
      'FlowRunner',
      'FlowTimeoutError',
      'GENERAL_INFRA_ERROR_RULES',
      'GitWorktreeError',
      'GitWorktreeProvisioner',
      'HostProvider',
      'HostSession',
      'Logger',
      'PriorityWorkerPool',
      'PrivateWorktreePool',
      'ProcessExecutionError',
      'ProcessTracker',
      'ProviderRegistry',
      'RETRY_ORIGINAL',
      'RateLimitGate',
      'RetryExecutor',
      'SandboxPolicyError',
      'SandboxProfileSchema',
      'SandboxService',
      'SandboxUnavailableError',
      'ThreeAxisTimeoutController',
      'TokenTracker',
      'UNAMBIGUOUS_INFRA_ERROR_RULES',
      'WorktreePool',
      '_resetGhTokenCache',
      '_resetLoginShellEnvCache',
      'antigravityBackendDescriptor',
      'assertCanonicalRealDir',
      'assertProcessSuccess',
      'atomicWriteFile',
      'atomicWriteJSON',
      'baselineResultsSchema',
      'buildLinuxBwrapArgs',
      'buildMacSeatbeltProfile',
      'captureBaseline',
      'catchError',
      'classifyCommandError',
      'classifyTransientFailure',
      'claudeBackendDescriptor',
      'cloneDirCow',
      'computeCacheSeedKey',
      'computeRegressions',
      'conditional',
      'copilotBackendDescriptor',
      'copyFile',
      'createAgentBackend',
      'createCopilotProgressTracker',
      'deepseekBackendDescriptor',
      'defineFlow',
      'ensureDir',
      'ensureValidAgentBackendName',
      'exec',
      'execOrThrow',
      'execShell',
      'exists',
      'extractCadreJson',
      'extractCadreJsonWithError',
      'extractFailures',
      'fanOut',
      'formatAgentOutputStream',
      'gate',
      'gatedStep',
      'getAgentBackendDescriptor',
      'getAgentBackendOptions',
      'getTrackedProcessCount',
      'hasAgentBackendFactory',
      'hasDisallowedSeedEntries',
      'hashLockfiles',
      'invalidateFlowSnapshot',
      'isCopilotCliInvocationError',
      'isProcessGroupAlive',
      'killAllTrackedProcesses',
      'killAllTrackedProcessesAsync',
      'listAgentBackendDescriptors',
      'listAgentBackendFactories',
      'loop',
      'makeTreeRemovable',
      'map',
      'normalizeAgentBackendName',
      'parallel',
      'parseAntigravityJsonEnvelope',
      'parseAntigravityStreamJson',
      'parseClaudeJsonEnvelope',
      'parseCopilotJsonl',
      'parseCopilotUsageFile',
      'parseDshJsonl',
      'parseRetryAfterMs',
      'planDag',
      'readAgentLogMetaFiles',
      'readAgentLogTail',
      'readJSON',
      'reconcileTokenUsage',
      'registerAgentBackendFactory',
      'registerAgentBackends',
      'resetAgentBackendFactories',
      'resolveDirectShellCommand',
      'resolveLoginShellEnv',
      'runCliInvocation',
      'sanitizeClonedSeedTree',
      'sequence',
      'spawnProcess',
      'step',
      'stripVSCodeEnv',
      'subflow',
      'terminateProcessGroup',
      'trackProcess',
      'unregisterAgentBackendFactory',
      'verifyCommand',
      'withCopilotUsageReceipt',
      'writeAgentLog',
    ]);

    expect(Object.keys(coreApi).sort()).toEqual([
      'CostEstimator',
      'DEFAULT_MODEL_PRICING',
      'Logger',
    ]);

    expect(Object.keys(runtimeApi).sort()).toEqual([
      'AgentLauncher',
      'AgentLogStreamWriter',
      'AntigravityBackend',
      'ClaudeBackend',
      'CopilotBackend',
      'DEFAULT_AGENT_LOG_TAIL_CHARS',
      'DEFAULT_INFRA_ERROR_RULES',
      'DeepSeekHarnessBackend',
      'GENERAL_INFRA_ERROR_RULES',
      'HostProvider',
      'HostSession',
      'ProcessExecutionError',
      'ProcessTracker',
      'ProviderRegistry',
      'RETRY_ORIGINAL',
      'RateLimitGate',
      'RetryExecutor',
      'SandboxPolicyError',
      'SandboxProfileSchema',
      'SandboxService',
      'SandboxUnavailableError',
      'ThreeAxisTimeoutController',
      'TokenTracker',
      'UNAMBIGUOUS_INFRA_ERROR_RULES',
      '_resetGhTokenCache',
      '_resetLoginShellEnvCache',
      'antigravityBackendDescriptor',
      'assertProcessSuccess',
      'baselineResultsSchema',
      'buildLinuxBwrapArgs',
      'buildMacSeatbeltProfile',
      'captureBaseline',
      'classifyCommandError',
      'classifyTransientFailure',
      'claudeBackendDescriptor',
      'computeRegressions',
      'copilotBackendDescriptor',
      'createAgentBackend',
      'createCopilotProgressTracker',
      'deepseekBackendDescriptor',
      'ensureValidAgentBackendName',
      'exec',
      'execOrThrow',
      'execShell',
      'extractCadreJson',
      'extractCadreJsonWithError',
      'extractFailures',
      'formatAgentOutputStream',
      'getAgentBackendDescriptor',
      'getAgentBackendOptions',
      'getTrackedProcessCount',
      'hasAgentBackendFactory',
      'isCopilotCliInvocationError',
      'isProcessGroupAlive',
      'killAllTrackedProcesses',
      'killAllTrackedProcessesAsync',
      'listAgentBackendDescriptors',
      'listAgentBackendFactories',
      'normalizeAgentBackendName',
      'parseAntigravityJsonEnvelope',
      'parseAntigravityStreamJson',
      'parseClaudeJsonEnvelope',
      'parseCopilotJsonl',
      'parseCopilotUsageFile',
      'parseDshJsonl',
      'parseRetryAfterMs',
      'readAgentLogMetaFiles',
      'readAgentLogTail',
      'reconcileTokenUsage',
      'registerAgentBackendFactory',
      'registerAgentBackends',
      'resetAgentBackendFactories',
      'resolveDirectShellCommand',
      'resolveLoginShellEnv',
      'runCliInvocation',
      'spawnProcess',
      'stripVSCodeEnv',
      'terminateProcessGroup',
      'trackProcess',
      'unregisterAgentBackendFactory',
      'verifyCommand',
      'withCopilotUsageReceipt',
      'writeAgentLog',
    ]);

    expect(Object.keys(flowApi).sort()).toEqual([
      'FlowCycleError',
      'FlowExecutionError',
      'FlowLoopExhaustionError',
      'FlowRunner',
      'FlowTimeoutError',
      'PriorityWorkerPool',
      'catchError',
      'conditional',
      'defineFlow',
      'fanOut',
      'gate',
      'gatedStep',
      'invalidateFlowSnapshot',
      'loop',
      'map',
      'parallel',
      'planDag',
      'sequence',
      'step',
      'subflow',
    ]);

    expect(Object.keys(fsApi).sort()).toEqual([
      'CowSeedCache',
      'assertCanonicalRealDir',
      'atomicWriteFile',
      'atomicWriteJSON',
      'cloneDirCow',
      'computeCacheSeedKey',
      'copyFile',
      'ensureDir',
      'exists',
      'hasDisallowedSeedEntries',
      'hashLockfiles',
      'makeTreeRemovable',
      'readJSON',
      'sanitizeClonedSeedTree',
    ]);

    expect(Object.keys(workspaceApi).sort()).toEqual([
      'CowSeedCache',
      'GitWorktreeError',
      'GitWorktreeProvisioner',
      'PrivateWorktreePool',
      'WorktreePool',
      'cloneDirCow',
      'computeCacheSeedKey',
      'hashLockfiles',
      'makeTreeRemovable',
      'sanitizeClonedSeedTree',
    ]);
  });
});
