import { execFileSync } from 'node:child_process';
import { accessSync, constants, existsSync, readFileSync, statSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
const currentDir = dirname(fileURLToPath(import.meta.url));
const packageRoot = resolve(currentDir, '..');

/** Prefix used by `crates/cadre-node` to encode structured errors across N-API. */
export const CADRE_ERROR_PREFIX = 'CADRE_ERROR:';

/** Supported platform/arch/libc triples for `@cadre-dev/native`. */
export const SUPPORTED_PLATFORM_TRIPLES = [
  'darwin-arm64',
  'darwin-x64',
  'linux-x64-gnu',
  'linux-arm64-gnu',
  'linux-x64-musl',
  'linux-arm64-musl',
  'win32-x64-msvc',
  'win32-arm64-msvc',
] as const;

export type PlatformTriple = (typeof SUPPORTED_PLATFORM_TRIPLES)[number];

/** Decoded structured error payload emitted by Rust across N-API. */
export interface StructuredNativeErrorPayload {
  readonly domain: string;
  readonly code: string;
  readonly message: string;
  readonly meta?: Record<string, unknown>;
}

/**
 * Parse a `CADRE_ERROR:<json>` error payload encoded by `crates/cadre-node`.
 * Returns `null` if the error does not carry a structured CADRE payload.
 */
export function parseCadreNativeError(error: unknown): StructuredNativeErrorPayload | null {
  const raw =
    error instanceof Error
      ? error.message
      : typeof error === 'string'
        ? error
        : null;
  if (!raw) return null;

  const idx = raw.indexOf(CADRE_ERROR_PREFIX);
  if (idx === -1) return null;

  const jsonStr = raw.slice(idx + CADRE_ERROR_PREFIX.length).trim();
  try {
    const parsed = JSON.parse(jsonStr) as Record<string, unknown>;
    if (
      typeof parsed.domain === 'string'
      && typeof parsed.code === 'string'
      && typeof parsed.message === 'string'
    ) {
      return {
        domain: parsed.domain,
        code: parsed.code,
        message: parsed.message,
        ...(parsed.meta && typeof parsed.meta === 'object'
          ? { meta: parsed.meta as Record<string, unknown> }
          : {}),
      };
    }
  } catch {
    // Fall through to null.
  }
  return null;
}

// ============================================================================
// Native addon TypeScript contract (mirrors `crates/cadre-node`)
// ============================================================================

export interface NativeInfo {
  version: string;
  sandboxVersion: string;
  workspaceVersion: string;
  agentVersion: string;
  graphVersion: string;
  dockerEnabled: boolean;
}

export interface NativeCancelToken {
  cancel(reason?: string | null): void;
  readonly isCancelled: boolean;
}

export interface NativeCancelTokenConstructor {
  new (): NativeCancelToken;
}

export interface NativeFsRule {
  kind: 'readOnly' | 'readWrite' | 'denyWrite' | 'defaultDenyParent' | string;
  path: string;
  label?: string;
}

export interface NativeFsPolicy {
  rules: NativeFsRule[];
}

export interface NativeToolchainPreset {
  name: string;
  extraReadRoots: string[];
  extraPath: string[];
  env: Record<string, string>;
  cargoOfflineRegistry: boolean;
}

export interface NativeLoopbackListener {
  name: string;
  host?: string;
}

export interface NativeNetworkPolicy {
  mode: 'none' | 'loopback' | 'online' | string;
  listeners?: NativeLoopbackListener[];
  forwardHostPorts?: number[];
  allowedLoopbackPorts?: number[];
  allowLocalLoopback?: boolean;
}

export interface NativeTimeoutPolicy {
  totalMs?: number;
  inactivityMs?: number;
  progressMs?: number;
}

export interface NativeDockerUlimit {
  type: string;
  soft: number;
  hard: number;
}

export interface NativeDockerResourceLimits {
  cpuShares?: number;
  memoryMb?: number;
  pidsLimit?: number;
  ulimits?: NativeDockerUlimit[];
}

export interface NativeDockerDriverOptions {
  image: string;
  dockerCommand?: string;
  resources?: NativeDockerResourceLimits;
  extraRunArgs?: string[];
  probeRuntime?: string;
}

export interface NativeSandboxOptions {
  mode?: 'auto' | 'disabled' | string;
  docker?: NativeDockerDriverOptions;
  fsPolicy?: NativeFsPolicy;
  scratchBaseDir: string;
  allowedLoopbackPorts?: number[];
  extraReadRoots?: string[];
  extraPath?: string[];
  presets?: NativeToolchainPreset[];
  helperPath?: string;
}

export interface NativeSandboxOverrides {
  fsPolicy?: NativeFsPolicy;
  allowedLoopbackPorts?: number[];
  extraReadRoots?: string[];
  extraPath?: string[];
  presets?: NativeToolchainPreset[];
  helperPath?: string;
}

export interface NativeScratchFile {
  relativePath: string;
  content: string;
}

export interface NativeSpawnRequest {
  command: string;
  args?: string[];
  shell?: boolean;
  shellPath?: string;
  cwd: string;
  network?: NativeNetworkPolicy;
  writableRoots?: string[];
  readableRoots?: string[];
  unixSocketDir?: string;
  env?: Record<string, string | null | undefined>;
  scratchFiles?: NativeScratchFile[];
  timeout?: NativeTimeoutPolicy;
  killGraceMs?: number;
}

export interface NativeExecRequest {
  spawn: NativeSpawnRequest;
  stdin?: Buffer;
  maxBuffer?: number;
}

export interface NativeSandboxCapabilities {
  loopback: boolean;
  forwardHostPorts: boolean;
  loopbackListeners: boolean;
}

export interface NativeConfinementCheckResult {
  ok: boolean;
  confined: boolean;
  platform: string;
  mechanism: string;
  capabilities: NativeSandboxCapabilities;
  reason?: string;
}

export interface NativeExecResult {
  exitCode: number;
  stdout: string;
  stderr: string;
  durationMs: number;
  timedOut: boolean;
  timeoutAxis?: string;
  cancelled: boolean;
  cancelReason?: string;
  signal?: string;
}

export interface NativeProcessGroup {
  trackPid(pid: number): void;
  untrackPid(pid: number): boolean;
  readonly trackedCount: number;
  killAll(reason?: string | null): void;
}

export interface NativeProcessGroupConstructor {
  new (): NativeProcessGroup;
}

export interface NativeConfinedChild {
  readonly pid: number | null;
  writeStdin(chunk: Buffer): Promise<void>;
  closeStdin(): Promise<void>;
  readStdoutChunk(): Promise<Buffer | null>;
  readStderrChunk(): Promise<Buffer | null>;
  noteProgress(): void;
  noteActivity(): void;
  cancel(reason?: string | null): void;
  wait(): Promise<NativeExecResult>;
}

export interface NativeSandbox {
  derive(
    overrides: NativeSandboxOverrides,
    processGroup?: NativeProcessGroup | null,
  ): NativeSandbox;
  readonly mechanism: string;
  readonly confined: boolean;
  readonly capabilities: NativeSandboxCapabilities;
  resolveHelperPath(): string;
  verify(): Promise<NativeConfinementCheckResult>;
  checkHealth(): Promise<NativeConfinementCheckResult>;
  spawn(
    request: NativeSpawnRequest,
    cancelToken?: NativeCancelToken | null,
  ): Promise<NativeConfinedChild>;
  exec(
    request: NativeExecRequest,
    cancelToken?: NativeCancelToken | null,
  ): Promise<NativeExecResult>;
}

export interface NativeSandboxConstructor {
  new (
    options: NativeSandboxOptions,
    processGroup?: NativeProcessGroup | null,
  ): NativeSandbox;
}

export interface NativeCloneOptions {
  reflinkMode?: 'auto' | 'always' | string;
  timeoutMs?: number;
  noTimeout?: boolean;
}

export interface NativeCloneOutcome {
  usedCow: boolean;
}

export interface NativeCacheKeyInput {
  toolchainVersion: string;
  lockfileHashes: Record<string, string>;
  buildProfile: string;
}

export interface NativeSeedPromoteOptions {
  stripPaths?: string[];
  skipSanitize?: boolean;
  cloneOptions?: NativeCloneOptions;
  lockTimeoutMs?: number;
}

export interface NativeSeedApplyOptions {
  stripPaths?: string[];
  skipValidation?: boolean;
  cloneOptions?: NativeCloneOptions;
  lockTimeoutMs?: number;
}

export interface NativeCommitAuthor {
  name: string;
  email: string;
}

export interface NativeSeedSpec {
  namespace: string;
  key: string;
  envVar?: string;
  stripPaths?: string[];
}

export interface NativeCheckoutMode {
  mode: 'detached' | 'branch' | 'isolatedCommit' | string;
  commit?: string;
  leaseId?: string;
  name?: string;
  baseRef?: string;
  resume?: boolean;
  worktreePath?: string;
  seed?: NativeSeedSpec;
}

export interface NativeGitWorkspaceConfig {
  repoRoot: string;
  stateDir: string;
  worktreesRoot?: string;
  runId?: string;
  checkoutStrategy?: 'auto' | 'cow-seed' | 'git-worktree' | string;
  buildSeedCacheRoot?: string;
  defaultAuthor?: NativeCommitAuthor;
  gitTimeout?: NativeTimeoutPolicy;
  cowTimeoutMs?: number;
}

export interface NativePruneOrphansOptions {
  includeBranches?: boolean;
  maxAgeMs?: number;
}

export interface NativeDisposeOptions {
  removeSeeds?: boolean;
}

export interface NativeCowFsStatic {
  cloneDir(
    src: string,
    dest: string,
    options?: NativeCloneOptions | null,
    cancelToken?: NativeCancelToken | null,
  ): Promise<NativeCloneOutcome>;
  cloneFile(
    src: string,
    dest: string,
    options?: NativeCloneOptions | null,
    cancelToken?: NativeCancelToken | null,
  ): Promise<NativeCloneOutcome>;
  makeTreeRemovable(root: string): Promise<void>;
  hashLockfiles(worktreeDir: string, lockfiles: string[]): Promise<Record<string, string>>;
  computeCacheSeedKey(input: NativeCacheKeyInput): string;
}

export interface NativeSeedCache {
  readonly rootDir: string;
  readonly locksDir: string;
  getSeedPath(namespace: string, key: string): string;
  hasSeed(namespace: string, key: string): Promise<boolean>;
  promoteSeed(
    namespace: string,
    key: string,
    sourceDir: string,
    options?: NativeSeedPromoteOptions | null,
    cancelToken?: NativeCancelToken | null,
  ): Promise<boolean>;
  applySeed(
    namespace: string,
    key: string,
    destDir: string,
    options?: NativeSeedApplyOptions | null,
    cancelToken?: NativeCancelToken | null,
  ): Promise<boolean>;
}

export interface NativeSeedCacheConstructor {
  new (rootDir: string, locksDir?: string | null): NativeSeedCache;
  hasDisallowedSeedEntries(root: string): Promise<boolean>;
  sanitizeClonedSeedTree(root: string): Promise<void>;
}

export interface NativeWorkspaceLease {
  readonly leaseId: string;
  readonly path: string;
  readonly leaseRoot: string;
  readonly mode: NativeCheckoutMode;
  readonly baseCommit: string;
  readonly usedCowCheckout: boolean;
  readonly cacheDir: string | null;
  readonly env: Record<string, string>;
  readonly isReleased: boolean;
  validate(): Promise<void>;
  commitChanges(
    message: string,
    author?: NativeCommitAuthor | null,
    excludePaths?: string[] | null,
  ): Promise<string | null>;
  persist(): string;
  release(): Promise<void>;
}

export interface NativeGitWorkspace {
  readonly repoRoot: string;
  readonly stateDir: string;
  readonly worktreesRoot: string;
  readonly runId: string;
  readonly strategy: string;
  checkout(mode: NativeCheckoutMode): Promise<NativeWorkspaceLease>;
  removeWorktree(worktreePath: string): Promise<void>;
  pruneOrphans(options?: NativePruneOrphansOptions | null): Promise<string[]>;
  dispose(options?: NativeDisposeOptions | null): Promise<void>;
}

export interface NativeGitWorkspaceConstructor {
  new (
    config: NativeGitWorkspaceConfig,
    cancelToken?: NativeCancelToken | null,
  ): NativeGitWorkspace;
}

export interface NativeDagNode {
  id: string;
  dependsOn?: string[];
  weight?: number;
}

export interface NativeDagPlanOptions {
  nodes: NativeDagNode[];
  label?: string;
  completed?: string[];
}

export interface NativeDagNodeMetrics {
  weight: number;
  criticalPathTail: number;
  remainingSerialSteps: number;
  downstreamIds: string[];
  downstreamCount: number;
}

export interface NativeDagPlan {
  topologicalOrder: string[];
  readyOrder: string[];
  nodes: Record<string, NativeDagNodeMetrics>;
  maxDependencyDepth: number;
  maxConcurrentNodes: number;
  effectiveParallelWidth: number;
  serializationRatio: number;
}

export interface NativeLanePoolConfig {
  defaultConcurrency?: number;
  lanes?: Record<string, number>;
}

export interface NativeLaneStats {
  capacity?: number | null;
  activeSlots: number;
  queued: number;
}

export interface NativeExactDecimalWire {
  coefficient: string;
  places: number;
}

export interface NativeSlotPriority {
  criticalPathTail: number;
  remainingSerialSteps: number;
  downstreamCount: number;
  weight: number;
  declarationOrder: number;
  exactTail?: NativeExactDecimalWire;
  exactWeight?: NativeExactDecimalWire;
}

export interface NativeSlotRequest {
  lane: string;
  slots: number;
  priority: NativeSlotPriority;
  tag?: string;
}

export interface NativeSlotLease {
  waiterId: number;
  leaseId: number;
  lane: string;
  slots: number;
  tag?: string;
}

export type NativeSlotRequestOutcome =
  | { status: 'granted'; lease: NativeSlotLease }
  | { status: 'queued'; waiterId: number };

export interface NativeBatchSubmitResult {
  waiterIds: number[];
  granted: NativeSlotLease[];
}

export interface NativeCancelWaiterResult {
  cancelled: boolean;
  granted: NativeSlotLease[];
}

export interface NativeLanePool {
  laneNames(): string[];
  laneCapacity(lane: string): number | null;
  availableSlots(lane: string): number | null;
  laneStats(lane: string): NativeLaneStats;
  requestSlot(request: NativeSlotRequest): NativeSlotRequestOutcome;
  submitBatch(requests: NativeSlotRequest[]): NativeBatchSubmitResult;
  releaseSlot(leaseId: number): NativeSlotLease[];
  releaseAndSubmit(leaseId: number, requests: NativeSlotRequest[]): NativeBatchSubmitResult;
  cancelWaiter(waiterId: number): NativeCancelWaiterResult;
  updateWaiterPriority(waiterId: number, priority: NativeSlotPriority): NativeSlotLease[];
}

export interface NativeLanePoolConstructor {
  new (config?: NativeLanePoolConfig | null): NativeLanePool;
}

export interface NativeRunEngine {
  step(event: Record<string, unknown>): Array<Record<string, unknown>>;
  snapshot(): Record<string, unknown>;
  readonly isFinished: boolean;
  statusAt(executionPath: string): string | null;
  statuses(): Record<string, string>;
  resolveLexicalPath(scopePath: string[], targetId: string): string | null;
}

export interface NativeRunEngineConstructor {
  new (definition: Record<string, unknown>, options?: Record<string, unknown> | null): NativeRunEngine;
  fromCheckpoint(
    definition: Record<string, unknown>,
    snapshot: Record<string, unknown>,
    options?: Record<string, unknown> | null,
  ): NativeRunEngine;
}

export type NativeRetryDecision =
  | { decision: 'retryAfter'; delayMs: number; attempt: number; infra: boolean }
  | { decision: 'exhausted' };

export interface NativeRateLimitGate {
  waitIfPaused(cancelToken?: NativeCancelToken | null): Promise<number>;
  recordRateLimit(retryAfterMs?: number | null): number;
  recordTransportFailure(retryAfterMs?: number | null): number;
  recordSuccess(): void;
  isPaused(): boolean;
  remainingPauseMs(): number;
  state(): Record<string, unknown>;
  reset(): void;
}

export interface NativeRateLimitGateConstructor {
  new (options?: Record<string, unknown> | null): NativeRateLimitGate;
}

export interface NativeCostEstimator {
  estimate(
    inputTokens: number,
    outputTokens: number,
    model?: string | null,
    cachedInputTokens?: number | null,
    cacheWriteTokens?: number | null,
  ): Record<string, unknown>;
  estimateUsage(usage: Record<string, unknown>): Record<string, unknown>;
}

export interface NativeCostEstimatorConstructor {
  new (config?: Record<string, unknown> | null): NativeCostEstimator;
  formatUsd(cost: number): string;
}

export interface NativeFileAgentLogHandle {
  onEvent(event: Record<string, unknown>): Promise<void>;
  flush(): Promise<void>;
  close(response?: Record<string, unknown> | null, error?: string | null): Promise<void>;
}

export interface NativeFileAgentLogSink {
  readonly logDir: string;
  start(
    invocationId: string,
    adapter: string,
    model?: string | null,
    tags?: Record<string, string> | null,
  ): Promise<NativeFileAgentLogHandle>;
}

export interface NativeFileAgentLogSinkConstructor {
  new (logDir: string): NativeFileAgentLogSink;
}

export interface NativeAgentStream {
  nextEvent(): Promise<Record<string, unknown> | null>;
  cancel(reason?: string | null): void;
  result(): Promise<Record<string, unknown>>;
}

export interface NativeAgentRunner {
  listAdapters(): string[];
  rateLimitGate(adapterName?: string | null): NativeRateLimitGate | null;
  prepareLaunch(request: Record<string, unknown>): Promise<Record<string, unknown>>;
  stream(
    request: Record<string, unknown>,
    cancelToken?: NativeCancelToken | null,
  ): NativeAgentStream;
  run(
    request: Record<string, unknown>,
    cancelToken?: NativeCancelToken | null,
  ): Promise<Record<string, unknown>>;
}

export interface NativeAgentRunnerConstructor {
  new (
    config: Record<string, unknown>,
    sandbox: NativeSandbox,
    sharedGate?: NativeRateLimitGate | null,
    logSink?: NativeFileAgentLogSink | null,
    costEstimator?: NativeCostEstimator | null,
    explicitGates?: Record<string, NativeRateLimitGate> | null,
  ): NativeAgentRunner;
}

export interface CadreNativeBindings {
  nativeInfo(): NativeInfo;
  NativeCancelToken: NativeCancelTokenConstructor;
  NativeProcessGroup: NativeProcessGroupConstructor;
  NativeSandbox: NativeSandboxConstructor;
  toolchainPresetMacosSdk(): NativeToolchainPreset;
  toolchainPresetRustCargoOffline(): NativeToolchainPreset;
  toolchainPresetNode(): NativeToolchainPreset;
  toolchainPresetCombine(presets: NativeToolchainPreset[]): NativeToolchainPreset;
  resolveSandboxHelperPath(explicit?: string | null): string;
  validateDockerDriverOptions(options: NativeDockerDriverOptions): void;
  NativeCowFs: NativeCowFsStatic;
  NativeSeedCache: NativeSeedCacheConstructor;
  NativeGitWorkspace: NativeGitWorkspaceConstructor;
  planDag(options: NativeDagPlanOptions): NativeDagPlan;
  isValidGraphSegment(segment: string): boolean;
  validateGraphCheckpoint(definition: Record<string, unknown>, snapshot: Record<string, unknown>): void;
  invalidateGraphCheckpoint(
    snapshot: Record<string, unknown>,
    segmentsToInvalidate: string[],
    metadataKeysToInvalidate?: string[] | null,
    forceResetStatus?: boolean | null,
    updatedAt?: string | null,
  ): Record<string, unknown>;
  evaluateRetryDecision(
    policy: Record<string, unknown>,
    logicalAttemptsCompleted: number,
    infraRetriesUsed: number,
    isTransient: boolean,
    shouldRetryLogical: boolean,
    retryAfterMs?: number | null,
  ): NativeRetryDecision;
  NativeLanePool: NativeLanePoolConstructor;
  NativeRunEngine: NativeRunEngineConstructor;
  NativeRateLimitGate: NativeRateLimitGateConstructor;
  NativeCostEstimator: NativeCostEstimatorConstructor;
  NativeFileAgentLogSink: NativeFileAgentLogSinkConstructor;
  NativeAgentRunner: NativeAgentRunnerConstructor;
  prepareAgentLaunch(
    adapterSpec: Record<string, unknown>,
    request: Record<string, unknown>,
    confined: boolean,
  ): Promise<Record<string, unknown>>;
  parseClaudeStreamJsonLine(
    line: string,
    fallbackModel?: string | null,
  ): Array<Record<string, unknown>>;
  parseClaudeJsonEnvelope(
    stdout: string,
    fallbackModel?: string | null,
  ): Record<string, unknown> | null;
  classifyAgentError(
    stderr: string,
    details?: unknown,
    extraText?: string | null,
  ): Record<string, unknown>;
  parseRetryAfterMs(text: string, nowMs?: number | null): number | null;
  extractMcpLoopbackPortsNative(mcpServers: Record<string, unknown>): number[];
  formatAgentEventNative(event: Record<string, unknown>): string | null;
  defaultModelPricingNative(): Record<string, { input: number; output: number }>;
}

// ============================================================================
// Platform detection & native addon / cadre-helper resolution
// ============================================================================

function isMuslLinux(): boolean {
  if (process.platform !== 'linux') return false;
  try {
    const report = process.report?.getReport?.();
    if (report && typeof report === 'object' && 'header' in report) {
      const header = (report as { header?: { glibcVersionRuntime?: string } }).header;
      if (header && 'glibcVersionRuntime' in header) {
        return !header.glibcVersionRuntime;
      }
    }
  } catch {
    // Fall through to filesystem/ldd heuristics.
  }
  if (existsSync('/etc/alpine-release')) {
    return true;
  }
  try {
    const out = execFileSync('ldd', ['--version'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return out.toLowerCase().includes('musl');
  } catch (err: unknown) {
    const maybeErr = err as { stdout?: string; stderr?: string };
    const combined = `${maybeErr?.stdout ?? ''}\n${maybeErr?.stderr ?? ''}`.toLowerCase();
    if (combined.includes('musl')) return true;
  }
  try {
    return readFileSync('/usr/bin/ldd', 'utf8').includes('musl');
  } catch {
    return false;
  }
}

/** Detect the active `@cadre-dev/native-<triple>` platform identifier. */
export function detectPlatformTriple(
  platform: NodeJS.Platform = process.platform,
  arch: string = process.arch,
): PlatformTriple {
  if (platform === 'darwin') {
    if (arch === 'arm64') return 'darwin-arm64';
    if (arch === 'x64') return 'darwin-x64';
  } else if (platform === 'linux') {
    const libc = isMuslLinux() ? 'musl' : 'gnu';
    if (arch === 'x64') return `linux-x64-${libc}`;
    if (arch === 'arm64') return `linux-arm64-${libc}`;
  } else if (platform === 'win32') {
    if (arch === 'x64') return 'win32-x64-msvc';
    if (arch === 'arm64') return 'win32-arm64-msvc';
  }
  throw new Error(`Unsupported platform/architecture for @cadre-dev/native: ${platform}/${arch}`);
}

function helperBinaryName(platform: NodeJS.Platform = process.platform): string {
  return platform === 'win32' ? 'cadre-helper.exe' : 'cadre-helper';
}

function isExecutableFile(filePath: string): boolean {
  try {
    if (!statSync(filePath).isFile()) {
      return false;
    }
    accessSync(filePath, process.platform === 'win32' ? constants.F_OK : constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

let cachedNative: CadreNativeBindings | null = null;
let cachedAddonDir: string | null = null;

function loadNativeInternal(): { bindings: CadreNativeBindings; addonDir: string } {
  if (cachedNative && cachedAddonDir) {
    return { bindings: cachedNative, addonDir: cachedAddonDir };
  }

  const triple = detectPlatformTriple();
  const pkgName = `@cadre-dev/native-${triple}`;
  const loadErrors: string[] = [];

  // 1. Installed optional-dependency platform package (`@cadre-dev/native-<triple>`).
  try {
    const resolvedPkgJson = require.resolve(`${pkgName}/package.json`);
    const bindings = require(pkgName) as CadreNativeBindings;
    cachedNative = bindings;
    cachedAddonDir = dirname(resolvedPkgJson);
    return { bindings, addonDir: cachedAddonDir };
  } catch (err: unknown) {
    loadErrors.push(`${pkgName}: ${err instanceof Error ? err.message : String(err)}`);
  }

  // 2. Local staged binary (`bindings/node/native/native/cadre.<triple>.node`).
  const localStageDir = join(packageRoot, 'native');
  const localAddonPath = join(localStageDir, `cadre.${triple}.node`);
  if (existsSync(localAddonPath)) {
    const bindings = require(localAddonPath) as CadreNativeBindings;
    cachedNative = bindings;
    cachedAddonDir = localStageDir;
    return { bindings, addonDir: localStageDir };
  }
  loadErrors.push(`${localAddonPath}: file not found`);

  throw new Error(
    `Failed to load CADRE native bindings for ${triple}. `
      + `Install ${pkgName} or build locally with \`npm run build:native\`. `
      + `Details: ${loadErrors.join('; ')}`,
  );
}

/** Loaded native bindings for the current host platform. */
export const native: CadreNativeBindings = loadNativeInternal().bindings;

/**
 * Resolve the path to the `cadre-helper` binary following CADRE's discovery order:
 * 1. Explicit `explicitPath` argument (if provided)
 * 2. `CADRE_HELPER_PATH` environment variable
 * 3. Sibling `cadre-helper(.exe)` packaged alongside `@cadre-dev/native-<triple>`
 * 4. Local staged sibling `bindings/node/native/native/cadre-helper(.exe)`
 * 5. `PATH` lookup via Rust `cadre-sandbox::resolve_helper_path()`
 */
export function resolveHelperPath(explicitPath?: string): string {
  const binName = helperBinaryName();

  if (explicitPath && explicitPath.trim().length > 0) {
    const resolved = resolve(explicitPath);
    if (isExecutableFile(resolved)) {
      return resolved;
    }
    return native.resolveSandboxHelperPath(resolved);
  }

  const envPath = process.env.CADRE_HELPER_PATH?.trim();
  if (envPath) {
    const resolved = resolve(envPath);
    if (isExecutableFile(resolved)) {
      return resolved;
    }
    return native.resolveSandboxHelperPath(resolved);
  }

  const { addonDir } = loadNativeInternal();
  const siblingCandidates = [
    join(addonDir, binName),
    join(addonDir, 'native', binName),
    join(packageRoot, 'native', binName),
  ];

  for (const candidate of siblingCandidates) {
    if (isExecutableFile(candidate)) {
      return candidate;
    }
  }

  return native.resolveSandboxHelperPath(undefined);
}
