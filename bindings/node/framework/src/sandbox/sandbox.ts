import { StringDecoder } from 'node:string_decoder';
import {
  native,
  resolveHelperPath as resolveNativeHelperPath,
  type NativeCancelToken,
  type NativeExecRequest,
  type NativeNetworkPolicy,
  type NativeSandbox,
  type NativeSandboxOptions,
  type NativeSandboxOverrides,
  type NativeSpawnRequest,
} from '@cadre-dev/native';
import {
  ConfinedChild,
  formatCancelReasonForNative,
  normalizeExecResult,
  type CancelReasonState,
  type ConfinementCheckResult,
  type ExecRequest,
  type ExecResult,
  type NetworkPolicy,
  type OutputStream,
  type SandboxCapabilities,
  type SandboxMechanism,
  type SandboxMode,
  type SpawnRequest,
} from './child.js';
import { DockerSandboxDriver, toNativeDockerOptions, type DockerSandboxDriverOptions } from './docker.js';
import { SandboxError, toSandboxError } from './errors.js';
import { toNativeFsPolicy, type FsPolicyInput } from './policy.js';
import { toNativePreset, type ToolchainPreset } from './presets.js';
import { getNativeProcessGroup, type ProcessGroup } from './process-group.js';

const NATIVE_SANDBOX_MAP = new WeakMap<Sandbox, NativeSandbox>();

/** @internal Extract the underlying `NativeSandbox` handle for internal framework modules. */
export function getNativeSandbox(sandbox: Sandbox): NativeSandbox {
  const handle = NATIVE_SANDBOX_MAP.get(sandbox);
  if (!handle) {
    throw new SandboxError('SANDBOX_PROCESS_FAILED', 'Invalid Sandbox instance');
  }
  return handle;
}

/** Configuration for constructing an immutable [`Sandbox`]. */
export interface SandboxOptions {
  /** Confinement mode (`"auto"` selects the native OS driver; `"disabled"` executes unconfined). */
  readonly mode?: SandboxMode;
  /** Optional custom driver (e.g. [`DockerSandboxDriver`]). Overrides `mode`. */
  readonly driver?: DockerSandboxDriver;
  /** Shorthand Docker driver options (equivalent to `driver: new DockerSandboxDriver(docker)`). */
  readonly docker?: DockerSandboxDriverOptions;
  /** Unified filesystem policy enforced on every invocation. */
  readonly fsPolicy?: FsPolicyInput;
  /** Base directory for per-invocation scratch `HOME`/`TMPDIR`/`XDG_*`. */
  readonly scratchBaseDir: string;
  /** Loopback TCP ports permitted under `NetworkPolicy` mode `"online"`. */
  readonly allowedLoopbackPorts?: readonly number[];
  /** Additional read-only roots granted to confined processes. */
  readonly extraReadRoots?: readonly string[];
  /** Additional `PATH` entries prepended for confined commands. */
  readonly extraPath?: readonly string[];
  /** Opt-in composable toolchain presets (never applied implicitly). */
  readonly presets?: readonly ToolchainPreset[];
  /** Explicit path to `cadre-helper` (defaults to bundled sibling helper discovery). */
  readonly helperPath?: string;
  /** Optional scoped [`ProcessGroup`] tracking all spawned children. */
  readonly processGroup?: ProcessGroup;
}

/** Incremental overrides applied by [`Sandbox.derive`] without mutating the parent `Sandbox`. */
export interface SandboxOverrides {
  readonly fsPolicy?: FsPolicyInput;
  readonly allowedLoopbackPorts?: readonly number[];
  readonly extraReadRoots?: readonly string[];
  readonly extraPath?: readonly string[];
  readonly presets?: readonly ToolchainPreset[];
  readonly helperPath?: string;
  readonly processGroup?: ProcessGroup;
}

function toNativeNetwork(network?: NetworkPolicy): NativeNetworkPolicy | undefined {
  if (!network) return undefined;
  if (network.mode === 'none') {
    return {
      mode: 'none',
      ...(network.listeners
        ? {
            listeners: network.listeners.map((l) => ({
              name: l.name,
              ...(l.host !== undefined ? { host: l.host } : {}),
            })),
          }
        : {}),
    };
  }
  if (network.mode === 'loopback') {
    return {
      mode: 'loopback',
      ...(network.forwardHostPorts ? { forwardHostPorts: [...network.forwardHostPorts] } : {}),
    };
  }
  return {
    mode: 'online',
    ...(network.allowedLoopbackPorts
      ? { allowedLoopbackPorts: [...network.allowedLoopbackPorts] }
      : {}),
    ...(network.allowLocalLoopback !== undefined
      ? { allowLocalLoopback: network.allowLocalLoopback }
      : {}),
    ...(network.listeners
      ? {
          listeners: network.listeners.map((l) => ({
            name: l.name,
            ...(l.host !== undefined ? { host: l.host } : {}),
          })),
        }
      : {}),
  };
}

function toNativeSpawnRequest(req: SpawnRequest): NativeSpawnRequest {
  const shellBool = req.shell === true;
  const shellPath = typeof req.shell === 'string' ? req.shell : undefined;

  let env: Record<string, string | null | undefined> | undefined;
  if (req.env) {
    env = {};
    for (const [k, v] of Object.entries(req.env)) {
      env[k] = v ?? null;
    }
  }

  return {
    command: req.command,
    ...(req.args !== undefined ? { args: [...req.args] } : {}),
    ...(shellBool ? { shell: true } : {}),
    ...(shellPath !== undefined ? { shellPath } : {}),
    cwd: req.cwd,
    ...(req.network ? { network: toNativeNetwork(req.network) } : {}),
    ...(req.writableRoots !== undefined ? { writableRoots: [...req.writableRoots] } : {}),
    ...(req.readableRoots !== undefined ? { readableRoots: [...req.readableRoots] } : {}),
    ...(req.unixSocketDir !== undefined ? { unixSocketDir: req.unixSocketDir } : {}),
    ...(env !== undefined ? { env } : {}),
    ...(req.scratchFiles !== undefined
      ? {
          scratchFiles: req.scratchFiles.map((f) => ({
            relativePath: f.relativePath,
            content: f.content,
          })),
        }
      : {}),
    ...(req.timeout !== undefined ? { timeout: { ...req.timeout } } : {}),
    ...(req.killGraceMs !== undefined ? { killGraceMs: req.killGraceMs } : {}),
  };
}

function tryDefaultHelperPath(explicit?: string): string | undefined {
  if (explicit !== undefined && explicit.trim().length > 0) {
    return explicit;
  }
  try {
    return resolveNativeHelperPath();
  } catch {
    // Defer helper-missing error until an operation that requires cadre-helper runs.
    return undefined;
  }
}

function bridgeAbortSignal(signal?: AbortSignal): {
  token: NativeCancelToken | null;
  cancelState: CancelReasonState;
  cleanup: () => void;
} {
  const cancelState: CancelReasonState = {
    recorded: false,
    hasValue: false,
    value: undefined,
  };
  if (!signal) {
    return { token: null, cancelState, cleanup: () => {} };
  }
  const token = new native.NativeCancelToken();
  const onAbort = () => {
    if (!cancelState.recorded) {
      cancelState.recorded = true;
      if (signal.reason !== undefined) {
        cancelState.hasValue = true;
        cancelState.value = signal.reason;
      }
    }
    token.cancel(formatCancelReasonForNative(signal.reason) ?? null);
  };
  if (signal.aborted) {
    onAbort();
    return { token, cancelState, cleanup: () => {} };
  }
  signal.addEventListener('abort', onAbort, { once: true });
  return {
    token,
    cancelState,
    cleanup: () => {
      signal.removeEventListener('abort', onAbort);
    },
  };
}

class TailByteBuffer {
  readonly #limit: number | undefined;
  #chunks: Buffer[] = [];
  #totalBytes = 0;

  constructor(limit?: number) {
    this.#limit = limit;
  }

  push(chunk: Buffer): void {
    if (this.#limit === 0 || chunk.length === 0) return;
    if (this.#limit === undefined) {
      this.#chunks.push(chunk);
      this.#totalBytes += chunk.length;
      return;
    }
    if (chunk.length >= this.#limit) {
      const slice = chunk.subarray(chunk.length - this.#limit);
      this.#chunks = [slice];
      this.#totalBytes = slice.length;
      return;
    }
    this.#chunks.push(chunk);
    this.#totalBytes += chunk.length;
    let overflow = this.#totalBytes - this.#limit;
    while (overflow > 0 && this.#chunks.length > 0) {
      const head = this.#chunks[0];
      if (head.length <= overflow) {
        overflow -= head.length;
        this.#totalBytes -= head.length;
        this.#chunks.shift();
      } else {
        this.#chunks[0] = head.subarray(overflow);
        this.#totalBytes -= overflow;
        overflow = 0;
      }
    }
  }

  toString(): string {
    if (this.#chunks.length === 0) return '';
    return Buffer.concat(this.#chunks, this.#totalBytes).toString('utf8');
  }
}

/**
 * Immutable OS/container confinement coordinator backed by `cadre-sandbox`.
 *
 * Construct via `new Sandbox(options)` and specialize lock-free via `sandbox.derive(overrides)`.
 */
export class Sandbox {
  readonly #native: NativeSandbox;

  constructor(options: SandboxOptions, _internalNative?: NativeSandbox) {
    if (_internalNative) {
      this.#native = _internalNative;
      NATIVE_SANDBOX_MAP.set(this, this.#native);
      Object.freeze(this);
      return;
    }

    const dockerOpts = options.driver
      ? options.driver.toNativeOptions()
      : options.docker
        ? toNativeDockerOptions(options.docker)
        : undefined;

    const resolvedHelper = tryDefaultHelperPath(options.helperPath);
    const nativeOpts: NativeSandboxOptions = {
      ...(options.mode !== undefined ? { mode: options.mode } : {}),
      ...(dockerOpts !== undefined ? { docker: dockerOpts } : {}),
      ...(options.fsPolicy ? { fsPolicy: toNativeFsPolicy(options.fsPolicy) } : {}),
      scratchBaseDir: options.scratchBaseDir,
      ...(options.allowedLoopbackPorts !== undefined
        ? { allowedLoopbackPorts: [...options.allowedLoopbackPorts] }
        : {}),
      ...(options.extraReadRoots !== undefined
        ? { extraReadRoots: [...options.extraReadRoots] }
        : {}),
      ...(options.extraPath !== undefined ? { extraPath: [...options.extraPath] } : {}),
      ...(options.presets !== undefined
        ? { presets: options.presets.map(toNativePreset) }
        : {}),
      ...(resolvedHelper !== undefined ? { helperPath: resolvedHelper } : {}),
    };

    try {
      this.#native = new native.NativeSandbox(
        nativeOpts,
        getNativeProcessGroup(options.processGroup),
      );
      NATIVE_SANDBOX_MAP.set(this, this.#native);
    } catch (err) {
      throw toSandboxError(err);
    }
    Object.freeze(this);
  }

  /**
   * Derive a new immutable [`Sandbox`] merging additional rules, ports, or presets
   * while sharing the underlying Rust driver lock-free.
   */
  derive(overrides: SandboxOverrides): Sandbox {
    const nativeOverrides: NativeSandboxOverrides = {
      ...(overrides.fsPolicy ? { fsPolicy: toNativeFsPolicy(overrides.fsPolicy) } : {}),
      ...(overrides.allowedLoopbackPorts !== undefined
        ? { allowedLoopbackPorts: [...overrides.allowedLoopbackPorts] }
        : {}),
      ...(overrides.extraReadRoots !== undefined
        ? { extraReadRoots: [...overrides.extraReadRoots] }
        : {}),
      ...(overrides.extraPath !== undefined ? { extraPath: [...overrides.extraPath] } : {}),
      ...(overrides.presets !== undefined
        ? { presets: overrides.presets.map(toNativePreset) }
        : {}),
      ...(overrides.helperPath !== undefined ? { helperPath: overrides.helperPath } : {}),
    };

    try {
      const derived = this.#native.derive(
        nativeOverrides,
        getNativeProcessGroup(overrides.processGroup),
      );
      return new Sandbox({ scratchBaseDir: '' }, derived);
    } catch (err) {
      throw toSandboxError(err);
    }
  }

  /** Active confinement mechanism (`"seatbelt"`, `"bwrap"`, `"appcontainer"`, `"docker"`, or `"direct"`). */
  get mechanism(): SandboxMechanism {
    return this.#native.mechanism as SandboxMechanism;
  }

  /** Whether the active driver enforces OS or container confinement. */
  get confined(): boolean {
    return this.#native.confined;
  }

  /** Capabilities advertised by the active driver. */
  get capabilities(): SandboxCapabilities {
    const caps = this.#native.capabilities;
    return Object.freeze({
      loopback: caps.loopback,
      forwardHostPorts: caps.forwardHostPorts,
      loopbackListeners: caps.loopbackListeners,
    });
  }

  /** Resolve the `cadre-helper` executable path configured for this sandbox. */
  resolveHelperPath(): string {
    try {
      return this.#native.resolveHelperPath();
    } catch (err) {
      throw toSandboxError(err);
    }
  }

  /** Behaviorally verify confinement (write-allowed, write-denied, offline network blocked). */
  async verify(): Promise<ConfinementCheckResult> {
    try {
      const raw = await this.#native.verify();
      return {
        ok: raw.ok,
        confined: raw.confined,
        platform: raw.platform,
        mechanism: raw.mechanism as SandboxMechanism,
        capabilities: Object.freeze({ ...raw.capabilities }),
        ...(raw.reason !== undefined ? { reason: raw.reason } : {}),
      };
    } catch (err) {
      throw toSandboxError(err);
    }
  }

  /** Non-throwing health check wrapping `verify()`. */
  async checkHealth(): Promise<ConfinementCheckResult> {
    const raw = await this.#native.checkHealth();
    return {
      ok: raw.ok,
      confined: raw.confined,
      platform: raw.platform,
      mechanism: raw.mechanism as SandboxMechanism,
      capabilities: Object.freeze({ ...raw.capabilities }),
      ...(raw.reason !== undefined ? { reason: raw.reason } : {}),
    };
  }

  /**
   * Spawn a live streaming [`ConfinedChild`] with pull-based `AsyncIterable<Buffer>`
   * `stdout`/`stderr`, writable `stdin`, and OS-enforced process lifetimes.
   */
  async spawn(request: SpawnRequest): Promise<ConfinedChild> {
    if (request.signal?.aborted) {
      const msg = formatCancelReasonForNative(request.signal.reason) ?? 'aborted before spawn';
      throw new SandboxError('SANDBOX_CANCELLED', `sandbox execution cancelled: ${msg}`, {
        cancelReason: request.signal.reason,
      });
    }

    const { token, cancelState, cleanup } = bridgeAbortSignal(request.signal);
    try {
      const nativeChild = await this.#native.spawn(toNativeSpawnRequest(request), token);
      return new ConfinedChild(nativeChild, {
        signal: request.signal,
        cancelState,
        cleanupSignal: cleanup,
      });
    } catch (err) {
      cleanup();
      const sbErr = toSandboxError(err);
      if (
        request.signal?.aborted
        && sbErr.code === 'SANDBOX_CANCELLED'
        && sbErr.cancelReason === undefined
        && request.signal.reason !== undefined
      ) {
        throw new SandboxError(sbErr.code, sbErr.message, {
          cause: sbErr.cause ?? err,
          cancelReason: request.signal.reason,
          ...(sbErr.meta ? { meta: sbErr.meta } : {}),
        });
      }
      throw sbErr;
    }
  }

  /**
   * Execute a confined command to completion with optional stdin payload, bounded
   * tail capture, JS streaming callbacks (`onOutput` / `isProgress`), and
   * `AbortSignal.reason` preservation on `ExecResult.cancelReason`.
   */
  async exec(request: ExecRequest): Promise<ExecResult> {
    if (request.signal?.aborted) {
      return {
        exitCode: 130,
        stdout: '',
        stderr: '',
        durationMs: 0,
        timedOut: false,
        cancelled: true,
        ...(request.signal.reason !== undefined ? { cancelReason: request.signal.reason } : {}),
      };
    }

    // Streaming JS callbacks run cleanly over `spawn()` with zero synchronous Rust->JS callbacks.
    if (request.onOutput || request.isProgress) {
      return this.#execStreaming(request);
    }

    const { token, cleanup } = bridgeAbortSignal(request.signal);
    const stdinBuf =
      request.stdin === undefined
        ? undefined
        : typeof request.stdin === 'string'
          ? Buffer.from(request.stdin, 'utf8')
          : Buffer.isBuffer(request.stdin)
            ? request.stdin
            : Buffer.from(request.stdin.buffer, request.stdin.byteOffset, request.stdin.byteLength);

    const nativeReq: NativeExecRequest = {
      spawn: toNativeSpawnRequest(request),
      ...(stdinBuf !== undefined ? { stdin: stdinBuf } : {}),
      ...(request.maxBuffer !== undefined ? { maxBuffer: request.maxBuffer } : {}),
    };

    try {
      const raw = await this.#native.exec(nativeReq, token);
      const override = request.signal?.aborted
        ? { hasValue: request.signal.reason !== undefined, value: request.signal.reason }
        : undefined;
      return normalizeExecResult(raw, override);
    } catch (err) {
      throw toSandboxError(err);
    } finally {
      cleanup();
    }
  }

  async #execStreaming(request: ExecRequest): Promise<ExecResult> {
    let child: ConfinedChild;
    try {
      child = await this.spawn(request);
    } catch (err) {
      if (
        request.signal?.aborted
        && err instanceof SandboxError
        && err.code === 'SANDBOX_CANCELLED'
      ) {
        return {
          exitCode: 130,
          stdout: '',
          stderr: '',
          durationMs: 0,
          timedOut: false,
          cancelled: true,
          ...(request.signal.reason !== undefined
            ? { cancelReason: request.signal.reason }
            : {}),
        };
      }
      throw err;
    }

    const stdoutBuf = new TailByteBuffer(request.maxBuffer);
    const stderrBuf = new TailByteBuffer(request.maxBuffer);
    let hasCallbackError = false;
    let callbackError: unknown;

    const invokeCallbacks = (text: string, kind: OutputStream): void => {
      if (hasCallbackError) return;
      try {
        if (request.isProgress?.(text, kind)) {
          child.noteProgress();
        }
        request.onOutput?.(text, kind);
      } catch (err) {
        hasCallbackError = true;
        callbackError = err;
        child.cancel('streaming callback error');
        void child.closeStdin().catch(() => {});
      }
    };

    const drain = async (
      stream: AsyncIterable<Buffer>,
      kind: OutputStream,
      tail: TailByteBuffer,
    ): Promise<void> => {
      const decoder = new StringDecoder('utf8');
      for await (const chunk of stream) {
        if (hasCallbackError) break;
        tail.push(chunk);
        const text = decoder.write(chunk);
        if (text.length > 0) {
          invokeCallbacks(text, kind);
          if (hasCallbackError) break;
        }
      }
      if (!hasCallbackError) {
        const trailing = decoder.end();
        if (trailing.length > 0) {
          invokeCallbacks(trailing, kind);
        }
      }
    };

    const stdinPromise = (async () => {
      try {
        if (request.stdin !== undefined) {
          await child.writeStdin(request.stdin);
        }
      } catch {
        // Ignore broken pipe if child exited early without reading stdin.
      } finally {
        await child.closeStdin().catch(() => {});
      }
    })();

    try {
      const waitPromise = child.wait();
      const stdoutPromise = drain(child.stdout, 'stdout', stdoutBuf).catch((err) => {
        child.cancel('stdout stream error');
        throw err;
      });
      const stderrPromise = drain(child.stderr, 'stderr', stderrBuf).catch((err) => {
        child.cancel('stderr stream error');
        throw err;
      });

      const results = await Promise.allSettled([
        waitPromise,
        stdoutPromise,
        stderrPromise,
        stdinPromise,
      ]);

      if (hasCallbackError) {
        throw callbackError;
      }

      for (const settled of results) {
        if (settled.status === 'rejected') {
          throw settled.reason;
        }
      }

      const waitResult = (results[0] as PromiseFulfilledResult<ExecResult>).value;
      return {
        ...waitResult,
        stdout: stdoutBuf.toString(),
        stderr: stderrBuf.toString(),
      };
    } finally {
      await child[Symbol.asyncDispose]();
    }
  }
}
