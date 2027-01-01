import { describe, expect, it } from 'vitest';
import { existsSync, readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const testDir = dirname(fileURLToPath(import.meta.url));
const frameworkDir = resolve(testDir, '..');
const bindingsNodeDir = resolve(frameworkDir, '..');
const nativeDir = resolve(bindingsNodeDir, 'native');
const workspaceDir = resolve(bindingsNodeDir, 'workspace');

interface PkgJson {
  name: string;
  version: string;
  main?: string;
  types?: string;
  exports?: Record<string, { types?: string; default?: string }>;
  typesVersions?: Record<string, Record<string, string[]>>;
  dependencies?: Record<string, string>;
}

function readPkg(dir: string): PkgJson {
  return JSON.parse(readFileSync(resolve(dir, 'package.json'), 'utf8')) as PkgJson;
}

describe('CADRE v1.0 public API contract', () => {
  it('declares clean exports and @cadre-dev/native dependency on @cadre-dev/framework', () => {
    const pkg = readPkg(frameworkDir);
    expect(pkg.name).toBe('@cadre-dev/framework');
    expect(pkg.version).toMatch(/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/);
    expect(pkg.dependencies).toEqual({ '@cadre-dev/native': pkg.version });
    expect(pkg.main).toBe('./dist/index.js');
    expect(pkg.types).toBe('./dist/index.d.ts');
    expect(pkg.exports).toEqual({
      '.': { types: './dist/index.d.ts', default: './dist/index.js' },
      './sandbox': { types: './dist/sandbox/index.d.ts', default: './dist/sandbox/index.js' },
      './agent': { types: './dist/agent/index.d.ts', default: './dist/agent/index.js' },
      './graph': { types: './dist/graph/index.d.ts', default: './dist/graph/index.js' },
    });
    expect(pkg.typesVersions).toEqual({
      '*': {
        sandbox: ['dist/sandbox/index.d.ts'],
        agent: ['dist/agent/index.d.ts'],
        graph: ['dist/graph/index.d.ts'],
      },
    });
    for (const entry of Object.values(pkg.exports ?? {})) {
      if (entry.default) expect(existsSync(resolve(frameworkDir, entry.default))).toBe(true);
      if (entry.types) expect(existsSync(resolve(frameworkDir, entry.types))).toBe(true);
    }
  });

  it('declares clean exports on @cadre-dev/workspace and @cadre-dev/native', () => {
    const wsPkg = readPkg(workspaceDir);
    expect(wsPkg.name).toBe('@cadre-dev/workspace');
    expect(wsPkg.dependencies).toEqual({ '@cadre-dev/native': wsPkg.version });
    expect(wsPkg.exports).toEqual({
      '.': { types: './dist/index.d.ts', default: './dist/index.js' },
    });

    const nativePkg = readPkg(nativeDir);
    expect(nativePkg.name).toBe('@cadre-dev/native');
    expect(nativePkg.exports).toEqual({
      '.': { types: './dist/index.d.ts', default: './dist/index.js' },
    });
  });

  it('locks down the complete v1.0 runtime export surface across all subpaths and packages', async () => {
    const rootApi = await import('@cadre-dev/framework');
    const sandboxApi = await import('@cadre-dev/framework/sandbox');
    const agentApi = await import('@cadre-dev/framework/agent');
    const graphApi = await import('@cadre-dev/framework/graph');
    const workspaceApi = await import('@cadre-dev/workspace');
    const nativeApi = await import('@cadre-dev/native');

    expect(Object.keys(sandboxApi).sort()).toEqual([
      'ConfinedChild',
      'DockerSandboxDriver',
      'FsPolicy',
      'ProcessGroup',
      'Sandbox',
      'SandboxError',
      'ToolchainPresets',
      'createDockerSandboxDriver',
      'resolveHelperPath',
    ]);

    expect(Object.keys(agentApi).sort()).toEqual([
      'AgentError',
      'AgentRunStream',
      'AgentRunner',
      'CostEstimator',
      'DEFAULT_MODEL_PRICING',
      'FileAgentLogSink',
      'RateLimitGate',
      'acp',
      'antigravity',
      'classifyAgentError',
      'claude',
      'copilot',
      'deepseek',
      'extractMcpLoopbackPorts',
      'formatAgentEvent',
      'isProgressAgentEvent',
      'isTransientErrorKind',
      'parseRetryAfterMs',
      'rethrowAgentError',
      'toAgentError',
    ]);

    expect(Object.keys(graphApi).sort()).toEqual([
      'AgentTaskError',
      'CHECKPOINT_SCHEMA_VERSION',
      'GraphCycleError',
      'GraphError',
      'GraphLoopExhaustionError',
      'GraphTimeoutError',
      'LanePool',
      'Scheduler',
      'agentTask',
      'branch',
      'chain',
      'cloneJsonData',
      'defineGraph',
      'executeWithRetry',
      'expand',
      'forEach',
      'invalidateCheckpoint',
      'isValidSegment',
      'loop',
      'planDag',
      'rethrowGraphError',
      'task',
      'toGraphError',
      'validateCheckpoint',
    ]);

    const expectedRoot = Array.from(
      new Set([
        ...Object.keys(sandboxApi),
        ...Object.keys(agentApi),
        ...Object.keys(graphApi),
      ]),
    ).sort();
    expect(Object.keys(rootApi).sort()).toEqual(expectedRoot);

    expect(Object.keys(workspaceApi).sort()).toEqual([
      'CowFs',
      'GitWorkspace',
      'SeedCache',
      'WorkspaceError',
      'WorkspaceLease',
    ]);

    expect(Object.keys(nativeApi).sort()).toEqual([
      'CADRE_ERROR_PREFIX',
      'SUPPORTED_PLATFORM_TRIPLES',
      'detectPlatformTriple',
      'native',
      'parseCadreNativeError',
      'resolveHelperPath',
    ]);

    // Ensure retired v0.25 low-level internals are NOT leaked on @cadre-dev/framework/sandbox
    for (const removed of [
      'buildMacSeatbeltProfile',
      'buildLinuxBwrapArgs',
      'buildLinuxLoopbackBootstrap',
      'serializeWindowsLauncherConfig',
      'trackProcess',
      'killAllTrackedProcesses',
    ]) {
      expect(removed in sandboxApi).toBe(false);
    }
  });
});
