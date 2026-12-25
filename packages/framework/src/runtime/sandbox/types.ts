/**
 * Generic OS-confinement and subprocess execution contracts for `SandboxService`.
 *
 * @module runtime/sandbox/types
 */

import { z } from 'zod';
import type { MonotonicTimeoutAxis } from '../process/three-axis-timeout.js';

export const SandboxProfileSchema = z.enum(['online-agent', 'offline-verify']);

export type SandboxProfile = z.infer<typeof SandboxProfileSchema>;

export type TimeoutAxis = MonotonicTimeoutAxis;

export interface SandboxExecRequest {
  /** Executable path/name or shell command string when `shell` is true. */
  readonly command: string;
  /** Arguments passed directly to the executable (ignored when `shell` is true). */
  readonly args?: readonly string[];
  /**
   * Controls shell execution inside confinement:
   * - `false` / omitted: execute `command` directly with `args` (no shell).
   * - `true`: execute `command` via the platform default shell (`/bin/sh` or `ComSpec`/`cmd.exe`).
   * - non-empty string: execute `command` via the specified shell executable.
   */
  readonly shell?: boolean | string;
  /** Working directory for the spawned process. */
  readonly cwd: string;
  /** Confinement profile (`online-agent` vs `offline-verify`). */
  readonly profile: SandboxProfile;
  /** Additional environment variables merged with the confined baseline. */
  readonly env?: Readonly<Record<string, string | undefined>>;
  /**
   * Explicit writable directory roots allowed inside confinement (defaults to `[cwd]`).
   * Pass `[]` for read-only invocations with zero writable workspace paths.
   */
  readonly writableRoots?: readonly string[];
  /** Explicit read-only directory roots allowed inside confinement. */
  readonly readableRoots?: readonly string[];
  /** Unix directory below a writable root granted for Unix-domain socket bind and connect. */
  readonly unixSocketDir?: string;
  /** Loopback listeners opened by Cadre (or inside the isolated namespace) and inherited by this process. */
  readonly loopbackListeners?: readonly SandboxLoopbackListener[];
  /**
   * Allow binding and connecting to ephemeral localhost TCP ports under `online-agent`
   * (e.g. an agent CLI's embedded local language server). Rejected under `offline-verify`.
   */
  readonly allowLocalLoopback?: boolean;
  /**
   * Optional files to seed into the per-invocation scratch `HOME` directory
   * (relative paths under scratch `HOME`, written with mode `0o600` before spawn).
   * Only applied when OS confinement is enabled.
   */
  readonly scratchHomeFiles?: Readonly<Record<string, string>>;
  /** Optional standard input written to the subprocess. */
  readonly stdin?: string;
  /** Total budget timeout in milliseconds before terminating the subprocess. */
  readonly timeoutMs?: number;
  /** Monotonic inactivity timeout (ms) that resets whenever stdout/stderr emits output. */
  readonly inactivityTimeoutMs?: number;
  /** Monotonic progress timeout (ms) that resets on meaningful progress events. */
  readonly progressTimeoutMs?: number;
  /** Optional predicate identifying stdout/stderr chunks that count as meaningful progress. */
  readonly isProgressChunk?: (chunk: string, stream: 'stdout' | 'stderr') => boolean;
  /** Optional streaming callback invoked as stdout/stderr chunks arrive from the subprocess. */
  readonly onOutputChunk?: (chunk: string, stream: 'stdout' | 'stderr') => void;
  /** Optional explicit total budget timeout (ms) superseding `timeoutMs`. */
  readonly totalTimeoutMs?: number;
  /** Optional abort signal for cooperative cancellation. */
  readonly signal?: AbortSignal;
}

export interface SandboxLoopbackListener {
  readonly name: string;
  readonly host?: '127.0.0.1';
}

export interface SandboxExecResult {
  readonly exitCode: number;
  readonly stdout: string;
  readonly stderr: string;
  readonly durationMs: number;
  readonly timedOut: boolean;
  readonly timeoutAxis?: TimeoutAxis;
  readonly cancelled?: boolean;
  readonly signal?: string;
}

export interface SandboxExecutor {
  /** Whether OS-level confinement is actively enforced by this executor. */
  readonly confined: boolean;
  exec(request: SandboxExecRequest): Promise<SandboxExecResult>;
}

/**
 * Consumer-agnostic host filesystem roots protected from confined subprocess writes.
 *
 * - `deniedWriteRoots`: Strictly non-writable roots. No `writableRoots` entry may
 *   overlap (equal, contain, or reside inside) any of these roots. Not automatically
 *   granted read access.
 * - `readOnlyRoots`: Strictly read-only roots. Automatically granted read access to
 *   confined processes and strictly non-writable (no `writableRoots` entry may
 *   overlap them).
 * - `defaultDenyParentRoots`: Parent container directories (e.g. a shared state or
 *   worktree root) write-denied by default before specific child `writableRoots`
 *   grants are applied, protecting sibling files/directories while permitting child
 *   subdirectories to be granted writable. Granting the root itself or any ancestor
 *   in `writableRoots` is rejected with `SandboxPolicyError`.
 * - `namedRoots`: Optional labeled strictly non-writable roots (same enforcement as
 *   `deniedWriteRoots`, with the label surfaced in `SandboxPolicyError` diagnostics).
 */
export interface SandboxProtectedRoots {
  /** Strictly non-writable roots (no overlap with `writableRoots`; not auto-readable). */
  readonly deniedWriteRoots?: readonly string[];
  /** Strictly read-only roots (auto-readable; no overlap with `writableRoots`). */
  readonly readOnlyRoots?: readonly string[];
  /** Parent container roots write-denied by default while permitting child `writableRoots`. */
  readonly defaultDenyParentRoots?: readonly string[];
  /** Optional labeled strictly non-writable roots for clearer policy violation errors. */
  readonly namedRoots?: Readonly<Record<string, string | undefined>>;
}

export interface SandboxServiceOptions {
  /** Whether OS-level confinement is enabled (default: `true`). */
  readonly confinementEnabled?: boolean;
  /** Host roots protected from subprocess writes. */
  readonly protectedRoots?: SandboxProtectedRoots;
  /** Base directory for private per-invocation scratch dirs (`HOME`, `TMPDIR`). */
  readonly scratchBaseDir: string;
  /** Loopback TCP ports permitted under `online-agent` (e.g. local HTTP MCP servers). */
  readonly allowedLoopbackPorts?: readonly number[];
  /** Additional read-only directories granted to confined processes. */
  readonly extraReadRoots?: readonly string[];
  /** Additional PATH entries prepended for confined processes (supports leading `~`). */
  readonly extraPath?: readonly string[];
  /** Additional provider credential env var names forwarded ONLY under `online-agent`. */
  readonly extraAuthEnvKeys?: readonly string[];
}

export type ConfinementMechanism = 'sandbox-exec' | 'bwrap' | 'appcontainer' | 'disabled';

export interface ConfinementCheckResult {
  readonly ok: boolean;
  readonly confined: boolean;
  readonly platform: NodeJS.Platform;
  readonly mechanism: ConfinementMechanism;
  readonly reason?: string;
}

export interface MacSeatbeltProfileInput {
  readonly profile: SandboxProfile;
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
  readonly profile: SandboxProfile;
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
