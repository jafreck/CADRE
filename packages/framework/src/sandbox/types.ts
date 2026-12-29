/**
 * Cross-platform OS confinement and subprocess execution contracts.
 *
 * @module sandbox/types
 */

export type TimeoutAxis = 'inactivity' | 'progress' | 'total';

export interface TimeoutPolicy {
  /** Hard total budget timeout (ms) across the entire process lifetime. */
  readonly totalMs?: number;
  /** Monotonic inactivity timeout (ms) resetting on any stdout/stderr output. */
  readonly inactivityMs?: number;
  /** Monotonic progress timeout (ms) resetting on meaningful progress chunks. */
  readonly progressMs?: number;
  /** Predicate identifying stdout/stderr chunks that count as meaningful progress. */
  readonly isProgress?: (chunk: string, stream: 'stdout' | 'stderr') => boolean;
}

export interface LoopbackListener {
  readonly name: string;
  readonly host?: '127.0.0.1';
}

export type NetworkPolicy =
  | {
      readonly mode: 'none';
      readonly listeners?: readonly LoopbackListener[];
    }
  | {
      readonly mode: 'loopback';
      /**
       * Specific host `127.0.0.1` TCP ports bridged into the confined loopback
       * environment (e.g., host-managed service endpoints) while all external
       * network traffic remains blocked.
       *
       * Platform semantics:
       * - Linux (`BwrapDriver`): bridges only these declared ports into the
       *   isolated network namespace (`127.0.0.1`, unprivileged ports `>= 1024`
       *   under `--cap-drop ALL`); unforwarded host loopback ports remain unreachable.
       * - macOS (`SeatbeltDriver`): Seatbelt lacks network namespaces, so
       *   `mode: 'loopback'` permits all `localhost:*` traffic (`forwardHostPorts`
       *   is not an enforcement boundary on macOS).
       * - Windows (`AppContainerDriver`) and `DockerSandboxDriver`: rejected with
       *   `SandboxUnavailableError`.
       */
      readonly forwardHostPorts?: readonly number[];
    }
  | {
      readonly mode: 'online';
      readonly allowedLoopbackPorts?: readonly number[];
      readonly allowLocalLoopback?: boolean;
      readonly listeners?: readonly LoopbackListener[];
    };

export type SandboxMechanism = 'seatbelt' | 'bwrap' | 'appcontainer' | 'docker' | 'direct';

export interface SandboxOutputControls {
  /** Reset the monotonic progress timeout axis (when `timeout.progressMs` is configured). */
  noteProgress(): void;
}

export interface SandboxExecRequest {
  /** Executable path/name or shell command string when `shell` is truthy. */
  readonly command: string;
  /** Arguments passed directly to the executable (ignored when `shell` is truthy). */
  readonly args?: readonly string[];
  /**
   * Controls shell execution:
   * - `false` / omitted: execute `command` directly with `args` (no shell).
   * - `true`: execute `command` via the platform default shell (`/bin/sh` or `cmd.exe`).
   * - non-empty string: execute `command` via the specified shell executable.
   */
  readonly shell?: boolean | string;
  /** Working directory for the spawned process. */
  readonly cwd: string;
  /** Orthogonal network policy (`none`, `loopback`, or `online`). */
  readonly network: NetworkPolicy;
  /**
   * Explicit writable directory roots allowed inside confinement (defaults to `[cwd]`).
   * Pass `[]` for strictly read-only invocations.
   */
  readonly writableRoots?: readonly string[];
  /** Explicit read-only directory roots allowed inside confinement. */
  readonly readableRoots?: readonly string[];
  /** Unix directory below a writable root granted for AF_UNIX socket bind/connect. */
  readonly unixSocketDir?: string;
  /** Additional environment variables merged onto the confined baseline (`undefined` unsets). */
  readonly env?: Readonly<Record<string, string | undefined>>;
  /**
   * Relative-path files seeded into the per-invocation scratch `HOME` directory
   * (mode `0o600`, confined mode only).
   */
  readonly scratchFiles?: Readonly<Record<string, string>>;
  /** Optional standard input written to the subprocess. */
  readonly stdin?: string;
  /** Monotonic 3-axis timeout policy. */
  readonly timeout?: TimeoutPolicy;
  /** Streaming callback invoked as stdout/stderr chunks arrive. */
  readonly onOutput?: (chunk: string, stream: 'stdout' | 'stderr', controls?: SandboxOutputControls) => void;
  /** Maximum bytes buffered in memory per stream (stdout/stderr). */
  readonly maxBuffer?: number;
  /** Optional abort signal for cooperative cancellation. */
  readonly signal?: AbortSignal;
}

export interface SandboxExecResult {
  readonly exitCode: number;
  readonly stdout: string;
  readonly stderr: string;
  readonly durationMs: number;
  readonly timedOut: boolean;
  readonly timeoutAxis?: TimeoutAxis;
  readonly cancelled: boolean;
  /** Optional abort reason from `request.signal.reason` when `cancelled` is `true`. */
  readonly cancelReason?: unknown;
  readonly signal?: string;
}

export interface SandboxCapabilities {
  /** Whether `network: { mode: 'loopback' }` is supported by the active driver. */
  readonly loopback: boolean;
  /**
   * Whether `network: { mode: 'loopback', forwardHostPorts: [...] }` is
   * accepted by the active driver (macOS `SeatbeltDriver` permits all
   * `localhost:*` in loopback mode rather than filtering per port).
   */
  readonly forwardHostPorts: boolean;
  /** Whether `network.listeners` loopback FD handoff is supported by the active driver. */
  readonly loopbackListeners: boolean;
}

export interface SandboxProtectedRoots {
  /** Strictly non-writable roots (no overlap with `writableRoots`; not auto-readable). */
  readonly deniedWriteRoots?: readonly string[];
  /** Strictly read-only roots (auto-readable; no overlap with `writableRoots`). */
  readonly readOnlyRoots?: readonly string[];
  /** Parent container roots write-denied by default while permitting specific child `writableRoots`. */
  readonly defaultDenyParentRoots?: readonly string[];
  /** Optional labeled strictly non-writable roots for clearer policy error diagnostics. */
  readonly namedRoots?: Readonly<Record<string, string | undefined>>;
}

export interface SandboxOptions {
  /** Confinement mode (`auto` selects platform OS driver; `disabled` uses `DirectDriver`). Defaults to `'auto'`. */
  readonly mode?: 'auto' | 'disabled';
  /** Custom driver overriding built-in platform selection (e.g., `DockerSandboxDriver`). */
  readonly driver?: SandboxDriver;
  /** Host filesystem roots protected from subprocess writes. */
  readonly protectedRoots?: SandboxProtectedRoots;
  /** Base directory for per-invocation scratch dirs (`HOME`, `TMPDIR`, etc.). */
  readonly scratchBaseDir: string;
  /** Loopback TCP ports permitted under `network.mode === 'online'` (e.g. local HTTP MCP servers). */
  readonly allowedLoopbackPorts?: readonly number[];
  /** Additional read-only directories granted to confined processes. */
  readonly extraReadRoots?: readonly string[];
  /** Additional PATH entries prepended for processes (supports leading `~`). */
  readonly extraPath?: readonly string[];
  /** Whether to auto-configure macOS CLT/Xcode SDK and offline Cargo cache reads (default: `true`). */
  readonly configureToolchain?: boolean;
}

export interface ConfinementCheckResult {
  readonly ok: boolean;
  readonly confined: boolean;
  readonly platform: NodeJS.Platform;
  readonly mechanism: SandboxMechanism;
  readonly capabilities?: SandboxCapabilities;
  readonly reason?: string;
}

export interface SandboxExecutor {
  readonly confined: boolean;
  readonly mechanism: SandboxMechanism;
  readonly capabilities?: SandboxCapabilities;
  verify(): Promise<ConfinementCheckResult>;
  checkHealth(): Promise<ConfinementCheckResult>;
  exec(request: SandboxExecRequest): Promise<SandboxExecResult>;
}

/** Fully validated, resolved execution context handed to a `SandboxDriver`. */
export interface PreparedSandboxExec {
  readonly request: SandboxExecRequest;
  readonly cwd: string;
  readonly targetCommand: string;
  readonly targetArgs: readonly string[];
  readonly readRoots: readonly string[];
  /** Explicit user/sandbox read-only roots (resolved `readableRoots`, `extraReadRoots`, and `protectedRoots.readOnlyRoots`). */
  readonly explicitReadRoots: readonly string[];
  readonly writableDirs: readonly string[];
  readonly requestedWritable: readonly string[];
  readonly readOnlyPaths: readonly string[];
  readonly strictDenyWriteRoots: readonly string[];
  readonly defaultDenyParentRoots: readonly string[];
  readonly env: NodeJS.ProcessEnv;
  readonly extraPath: readonly string[];
  readonly invocationDir: string;
  readonly scratchDir: string;
  readonly homeDir: string;
  readonly allowedLoopbackPorts: readonly number[];
  readonly allowLocalLoopback: boolean;
  readonly forwardHostPorts?: readonly number[];
  readonly unixSocketDir?: string;
  readonly listeners: readonly LoopbackListener[];
}

export interface SandboxDriver {
  readonly mechanism: SandboxMechanism;
  readonly confined: boolean;
  /** Network and loopback capabilities supported by this driver. */
  readonly capabilities?: SandboxCapabilities;
  /** Optional Node.js command/path used inside `Sandbox.verify()` probes (defaults to host `process.execPath`). */
  readonly nodeExecutable?: string;
  checkAvailable(): Promise<void>;
  exec(prepared: PreparedSandboxExec): Promise<SandboxExecResult>;
}

export interface MacSeatbeltProfileInput {
  readonly network: NetworkPolicy;
  readonly readRoots: readonly string[];
  readonly writableDirs: readonly string[];
  readonly strictDenyWriteRoots: readonly string[];
  readonly defaultDenyParentRoots: readonly string[];
  readonly readOnlyPaths: readonly string[];
  readonly allowedLoopbackPorts: readonly number[];
  readonly allowLocalLoopback?: boolean;
  readonly unixSocketDir?: string;
  readonly loopbackListenerPorts?: readonly number[];
}

export interface LinuxBwrapArgsInput {
  readonly online: boolean;
  readonly cwd: string;
  readonly readRoots: readonly string[];
  readonly writableDirs: readonly string[];
  readonly readOnlyPaths: readonly string[];
}

export class SandboxUnavailableError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'SandboxUnavailableError';
  }
}

export class SandboxPolicyError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'SandboxPolicyError';
  }
}
