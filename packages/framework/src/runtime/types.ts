import type { MonotonicTimeoutAxis } from './process/three-axis-timeout.js';

export interface MountSpec {
  path: string;
  readOnly: boolean;
}

export interface UlimitSpec {
  type: string;
  soft: number;
  hard: number;
}

export interface ResourceLimits {
  cpuShares?: number;
  memoryMb?: number;
  pidsLimit?: number;
  ulimits?: UlimitSpec[];
  timeoutMs?: number;
}

export interface SecretBinding {
  name: string;
  value: string;
}

export type NetworkMode = 'none' | 'allowlist' | 'full';

export interface IsolationPolicy {
  mounts?: MountSpec[];
  networkMode?: NetworkMode;
  envAllowlist?: string[];
  secrets?: SecretBinding[];
  resources?: ResourceLimits;
}

export interface IsolationCapabilities {
  mounts: boolean;
  networkModes: NetworkMode[];
  envAllowlist: boolean;
  secrets: boolean;
  resources: boolean;
}

export interface ExecOptions {
  env?: Readonly<Record<string, string | undefined>>;
  cwd?: string;
  shell?: boolean;
  stdin?: string;
  timeoutMs?: number;
  inactivityTimeoutMs?: number;
  progressTimeoutMs?: number;
  isProgressChunk?: (chunk: string, stream: 'stdout' | 'stderr') => boolean;
  onData?: (chunk: string, stream: 'stdout' | 'stderr') => void;
  signal?: AbortSignal;
}

export interface ExecResult {
  exitCode: number;
  stdout: string;
  stderr: string;
  timedOut?: boolean;
  timeoutAxis?: MonotonicTimeoutAxis;
  cancelled?: boolean;
  durationMs?: number;
  signal?: string;
}

/**
 * Unified subprocess execution request accepted by {@link CommandExecutor}
 * across host, OS-sandbox, and container isolation sessions.
 */
export interface CommandExecRequest {
  readonly command: string;
  readonly args?: readonly string[];
  readonly shell?: boolean;
  readonly cwd?: string;
  readonly env?: Readonly<Record<string, string | undefined>>;
  readonly writableRoots?: readonly string[];
  readonly readableRoots?: readonly string[];
  readonly stdin?: string;
  readonly timeoutMs?: number;
  readonly inactivityTimeoutMs?: number;
  readonly progressTimeoutMs?: number;
  readonly isProgressChunk?: (chunk: string, stream: 'stdout' | 'stderr') => boolean;
  readonly onData?: (chunk: string, stream: 'stdout' | 'stderr') => void;
  readonly signal?: AbortSignal;
}

/** Unified subprocess execution result returned by {@link CommandExecutor}. */
export interface CommandExecResult {
  readonly exitCode: number | null;
  readonly stdout: string;
  readonly stderr: string;
  readonly durationMs: number;
  readonly timedOut: boolean;
  readonly timeoutAxis?: MonotonicTimeoutAxis;
  readonly cancelled?: boolean;
  readonly signal?: string;
}

/**
 * Composable command execution contract implemented by host, OS sandbox,
 * and container isolation sessions, and consumed by agent backends and
 * command diagnostics (`verifyCommand`, `captureBaseline`).
 */
export interface CommandExecutor {
  /** Whether OS or container confinement is actively enforced by this executor. */
  readonly confined: boolean;
  /**
   * Whether `request.writableRoots` / `request.readableRoots` refer to host filesystem
   * paths honored by this executor (true for OS sandboxes, false for isolated containers).
   */
  readonly supportsWritableRoots?: boolean;
  run(request: CommandExecRequest): Promise<CommandExecResult>;
}

export interface IsolationSession extends AsyncDisposable {
  readonly sessionId: string;
  readonly confined?: boolean;
  readonly supportsWritableRoots?: boolean;
  exec(command: string, args: string[], options?: ExecOptions): Promise<ExecResult>;
  run?(request: CommandExecRequest): Promise<CommandExecResult>;
  destroy(): Promise<void>;
  [Symbol.asyncDispose](): Promise<void>;
}

/** Adapt any {@link IsolationSession} into a {@link CommandExecutor}. */
export function sessionToCommandExecutor(session: IsolationSession): CommandExecutor {
  if (typeof session.run === 'function') {
    return {
      confined: session.confined ?? false,
      ...(session.supportsWritableRoots !== undefined
        ? { supportsWritableRoots: session.supportsWritableRoots }
        : {}),
      run: (request) => session.run!(request),
    };
  }
  return {
    confined: session.confined ?? false,
    ...(session.supportsWritableRoots !== undefined
      ? { supportsWritableRoots: session.supportsWritableRoots }
      : {}),
    async run(request: CommandExecRequest): Promise<CommandExecResult> {
      const startedAt = Date.now();
      const result = await session.exec(request.command, [...(request.args ?? [])], {
        cwd: request.cwd,
        env: request.env,
        shell: request.shell,
        stdin: request.stdin,
        timeoutMs: request.timeoutMs,
        inactivityTimeoutMs: request.inactivityTimeoutMs,
        progressTimeoutMs: request.progressTimeoutMs,
        isProgressChunk: request.isProgressChunk,
        onData: request.onData,
        signal: request.signal,
      });
      return {
        exitCode: result.exitCode,
        stdout: result.stdout,
        stderr: result.stderr,
        durationMs: result.durationMs ?? Math.max(0, Date.now() - startedAt),
        timedOut: result.timedOut ?? false,
        ...(result.timeoutAxis !== undefined ? { timeoutAxis: result.timeoutAxis } : {}),
        ...(result.cancelled !== undefined ? { cancelled: result.cancelled } : {}),
        ...(result.signal !== undefined ? { signal: result.signal } : {}),
      };
    },
  };
}

export interface IsolationProvider {
  name: string;
  capabilities(): IsolationCapabilities;
  /** Optional provider-level readiness probe for startup/selection checks. */
  healthCheck?(): Promise<IsolationProviderHealthCheckResult>;
  createSession(policy: IsolationPolicy): Promise<IsolationSession>;
}

export interface IsolationProviderHealthCheckResult {
  healthy: boolean;
  message?: string;
  details?: Record<string, unknown>;
}
