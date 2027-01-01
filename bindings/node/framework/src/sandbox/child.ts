import type { NativeConfinedChild, NativeExecResult } from '@cadre-dev/native';
import { toSandboxError } from './errors.js';

/** Active OS or container confinement mechanism. */
export type SandboxMechanism = 'seatbelt' | 'bwrap' | 'appcontainer' | 'docker' | 'direct';

/** High-level sandbox operating mode. */
export type SandboxMode = 'auto' | 'disabled';

/** Independent monotonic timeout axis. */
export type TimeoutAxis = 'inactivity' | 'progress' | 'total';

/** Feature flags advertised by a sandbox driver. */
export interface SandboxCapabilities {
  readonly loopback: boolean;
  readonly forwardHostPorts: boolean;
  readonly loopbackListeners: boolean;
}

/** Result returned by `Sandbox.verify()` and `Sandbox.checkHealth()`. */
export interface ConfinementCheckResult {
  readonly ok: boolean;
  readonly confined: boolean;
  readonly platform: string;
  readonly mechanism: SandboxMechanism;
  readonly capabilities: SandboxCapabilities;
  readonly reason?: string;
}

/** Named loopback TCP listener pre-bound by the host and handed off into confinement. */
export interface LoopbackListener {
  readonly name: string;
  readonly host?: string;
}

/** Orthogonal v0.25.0+ network policy enforced for a confined invocation. */
export type NetworkPolicy =
  | { readonly mode: 'none'; readonly listeners?: readonly LoopbackListener[] }
  | { readonly mode: 'loopback'; readonly forwardHostPorts?: readonly number[] }
  | {
      readonly mode: 'online';
      readonly allowedLoopbackPorts?: readonly number[];
      readonly allowLocalLoopback?: boolean;
      readonly listeners?: readonly LoopbackListener[];
    };

/** Three-axis monotonic timeout configuration (milliseconds). */
export interface TimeoutPolicy {
  readonly totalMs?: number;
  readonly inactivityMs?: number;
  readonly progressMs?: number;
}

/** Relative-path file seeded with mode `0o600` into per-invocation scratch `HOME`. */
export interface ScratchFile {
  readonly relativePath: string;
  readonly content: string;
}

/** Output stream identifier. */
export type OutputStream = 'stdout' | 'stderr';

/** Completed execution outcome returned by `Sandbox.exec()` and `ConfinedChild.wait()`. */
export interface ExecResult {
  readonly exitCode: number;
  readonly stdout: string;
  readonly stderr: string;
  readonly durationMs: number;
  readonly timedOut: boolean;
  readonly timeoutAxis?: TimeoutAxis;
  readonly cancelled: boolean;
  /**
   * Preserves the exact arbitrary JS `AbortSignal.reason` (or `child.cancel(reason)` value)
   * when `cancelled` is `true`.
   */
  readonly cancelReason?: unknown;
  readonly signal?: string;
}

/** Request describing a confined subprocess to spawn via `Sandbox.spawn()`. */
export interface SpawnRequest {
  readonly command: string;
  readonly args?: readonly string[];
  /** `true` uses the platform default shell; a string specifies an explicit shell binary. */
  readonly shell?: boolean | string;
  readonly cwd: string;
  readonly network?: NetworkPolicy;
  /** Explicit writable directory roots (`undefined` defaults to `[cwd]`; `[]` is read-only). */
  readonly writableRoots?: readonly string[];
  /** Additional per-invocation read-only directory roots. */
  readonly readableRoots?: readonly string[];
  /** Unix directory strictly below a writable root allowed for `AF_UNIX` sockets. */
  readonly unixSocketDir?: string;
  /** Environment overrides (`null` or `undefined` unsets a variable). */
  readonly env?: Readonly<Record<string, string | null | undefined>>;
  /** Files seeded with mode `0o600` inside the per-invocation scratch `HOME`. */
  readonly scratchFiles?: readonly ScratchFile[];
  /** Optional 3-axis monotonic timeout policy. */
  readonly timeout?: TimeoutPolicy;
  /** Grace period between `SIGTERM` and `SIGKILL` during teardown (default: 1500ms). */
  readonly killGraceMs?: number;
  /** Optional cooperative `AbortSignal` whose `.reason` is preserved verbatim in `cancelReason`. */
  readonly signal?: AbortSignal;
}

/** Request describing a one-shot buffered execution via `Sandbox.exec()`. */
export interface ExecRequest extends SpawnRequest {
  /** Optional bytes or UTF-8 string written to child stdin before closing stdin. */
  readonly stdin?: string | Uint8Array | Buffer;
  /** Maximum bytes retained per stream (`stdout` and `stderr` independently). */
  readonly maxBuffer?: number;
  /** Optional JS-side streaming callback invoked as decoded UTF-8 chunks arrive. */
  readonly onOutput?: (chunk: string, stream: OutputStream) => void;
  /** Optional JS-side predicate classifying chunks as meaningful progress (resets `progressMs`). */
  readonly isProgress?: (chunk: string, stream: OutputStream) => boolean;
}

export interface CancelReasonState {
  recorded: boolean;
  hasValue: boolean;
  value: unknown;
}

export function formatCancelReasonForNative(reason: unknown): string | undefined {
  if (reason === undefined) return undefined;
  if (reason instanceof Error) return reason.message || reason.name;
  if (typeof reason === 'string') return reason;
  try {
    return String(reason);
  } catch {
    return 'cancelled';
  }
}

export function normalizeExecResult(
  raw: NativeExecResult,
  overrideCancelReason?: { readonly hasValue: boolean; readonly value: unknown },
): ExecResult {
  const cancelReason = raw.cancelled
    ? overrideCancelReason?.hasValue
      ? overrideCancelReason.value
      : raw.cancelReason
    : undefined;
  return {
    exitCode: raw.exitCode,
    stdout: raw.stdout,
    stderr: raw.stderr,
    durationMs: raw.durationMs,
    timedOut: raw.timedOut,
    ...(raw.timeoutAxis !== undefined ? { timeoutAxis: raw.timeoutAxis as TimeoutAxis } : {}),
    cancelled: raw.cancelled,
    ...(cancelReason !== undefined ? { cancelReason } : {}),
    ...(raw.signal !== undefined ? { signal: raw.signal } : {}),
  };
}

/**
 * Live handle to a confined child process returned by `Sandbox.spawn()`.
 *
 * Exposes `stdout` and `stderr` as pull-based `AsyncIterable<Buffer>` streams
 * with zero synchronous Rust->JS callbacks, plus `AsyncDisposable` cleanup.
 */
export class ConfinedChild implements AsyncDisposable {
  readonly #native: NativeConfinedChild;
  readonly #cleanupSignal?: () => void;
  readonly #signal?: AbortSignal;
  readonly #cancelState: CancelReasonState;
  #settled = false;
  #waitPromise: Promise<ExecResult> | null = null;

  /** Pull-based async stream of raw `stdout` chunks. */
  readonly stdout: AsyncIterable<Buffer>;
  /** Pull-based async stream of raw `stderr` chunks. */
  readonly stderr: AsyncIterable<Buffer>;

  constructor(
    nativeChild: NativeConfinedChild,
    options?: {
      readonly signal?: AbortSignal;
      readonly cancelState?: CancelReasonState;
      readonly cleanupSignal?: () => void;
    },
  ) {
    this.#native = nativeChild;
    this.#signal = options?.signal;
    this.#cancelState = options?.cancelState ?? {
      recorded: false,
      hasValue: false,
      value: undefined,
    };
    this.#cleanupSignal = options?.cleanupSignal;

    this.stdout = {
      [Symbol.asyncIterator]: () => this.#createStreamIterator(() => this.#native.readStdoutChunk()),
    };
    this.stderr = {
      [Symbol.asyncIterator]: () => this.#createStreamIterator(() => this.#native.readStderrChunk()),
    };
  }

  #createStreamIterator(
    readChunk: () => Promise<Buffer | null>,
  ): AsyncIterator<Buffer, undefined> {
    return {
      async next(): Promise<IteratorResult<Buffer, undefined>> {
        try {
          const chunk = await readChunk();
          if (chunk === null) {
            return { value: undefined, done: true };
          }
          return { value: chunk, done: false };
        } catch (err) {
          throw toSandboxError(err);
        }
      },
    };
  }

  /** OS process identifier of the child, if available. */
  get pid(): number | null {
    return this.#native.pid;
  }

  /** Write raw bytes or a UTF-8 string to the child's `stdin` pipe. */
  async writeStdin(chunk: string | Uint8Array | Buffer, encoding: BufferEncoding = 'utf8'): Promise<void> {
    const buf =
      typeof chunk === 'string'
        ? Buffer.from(chunk, encoding)
        : Buffer.isBuffer(chunk)
          ? chunk
          : Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength);
    try {
      await this.#native.writeStdin(buf);
    } catch (err) {
      throw toSandboxError(err);
    }
  }

  /** Close the child's `stdin` pipe so the child receives EOF (idempotent). */
  async closeStdin(): Promise<void> {
    try {
      await this.#native.closeStdin();
    } catch (err) {
      throw toSandboxError(err);
    }
  }

  /** Reset the monotonic `progressMs` timeout axis. */
  noteProgress(): void {
    this.#native.noteProgress();
  }

  /** Reset the monotonic `inactivityMs` timeout axis. */
  noteActivity(): void {
    this.#native.noteActivity();
  }

  /**
   * Cooperatively cancel the running child process.
   * Any arbitrary JS `reason` value is preserved on `ExecResult.cancelReason`
   * using first-writer-wins semantics across `child.cancel()` and `AbortSignal`.
   */
  cancel(reason?: unknown): void {
    if (!this.#cancelState.recorded) {
      this.#cancelState.recorded = true;
      if (reason !== undefined) {
        this.#cancelState.hasValue = true;
        this.#cancelState.value = reason;
      }
    }
    this.#native.cancel(formatCancelReasonForNative(reason) ?? null);
  }

  /** Wait for the child to exit and return its [`ExecResult`]. */
  wait(): Promise<ExecResult> {
    if (!this.#waitPromise) {
      this.#waitPromise = this.#waitInternal();
    }
    return this.#waitPromise;
  }

  async #waitInternal(): Promise<ExecResult> {
    try {
      const raw = await this.#native.wait();
      this.#settled = true;
      if (!this.#cancelState.recorded && this.#signal?.aborted) {
        this.#cancelState.recorded = true;
        if (this.#signal.reason !== undefined) {
          this.#cancelState.hasValue = true;
          this.#cancelState.value = this.#signal.reason;
        }
      }
      const override = this.#cancelState.recorded ? this.#cancelState : undefined;
      return normalizeExecResult(raw, override);
    } catch (err) {
      this.#settled = true;
      throw toSandboxError(err);
    } finally {
      this.#cleanupSignal?.();
    }
  }

  async [Symbol.asyncDispose](): Promise<void> {
    if (!this.#settled) {
      this.cancel('confined child disposed');
    }
    await this.closeStdin().catch(() => {});
    await this.wait().catch(() => {});
  }
}
