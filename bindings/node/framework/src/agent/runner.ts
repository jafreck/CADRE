import { randomUUID } from 'node:crypto';
import {
  native,
  type NativeAgentRunner,
  type NativeAgentStream,
  type NativeCancelToken,
} from '@cadre-dev/native';
import { getNativeSandbox, type Sandbox } from '../sandbox/sandbox.js';
import { serializeAgentRequest } from './adapters.js';
import { getNativeCostEstimator, type CostEstimator } from './cost.js';
import { AgentError, rethrowAgentError } from './errors.js';
import {
  FileAgentLogSink,
  getNativeFileAgentLogSink,
  type AgentLogHandle,
  type AgentLogSink,
} from './log-sink.js';
import {
  getNativeRateLimitGate,
  RateLimitGate,
  wrapNativeRateLimitGate,
} from './rate-limit-gate.js';
import {
  normalizeAgentEvent,
  normalizeAgentResponse,
  type AgentAdapter,
  type AgentEvent,
  type AgentRequest,
  type AgentResponse,
  type LoggerLike,
  type PhysicalExecContext,
  type PhysicalExecMiddleware,
  type PreparedLaunch,
} from './types.js';

export interface AgentRunnerOptions {
  /** Map of named adapters available to this runner. */
  readonly adapters: Readonly<Record<string, AgentAdapter>>;
  /** Default adapter name when `request.adapter` is omitted (defaults to sole adapter if only one). */
  readonly defaultAdapter?: string;
  /** Immutable `Sandbox` used to execute every agent subprocess via `Sandbox::spawn()`. */
  readonly sandbox: Sandbox;
  /**
   * Rate-limit / transport-storm backoff coordination:
   * - `'per-adapter'` (default): creates an independent `RateLimitGate` per adapter
   * - `RateLimitGate`: shared gate across all adapters
   * - `Record<string, RateLimitGate>`: explicit per-adapter gates
   * - `'none'`: disable rate-limit gating
   */
  readonly rateLimitGate?:
    | 'per-adapter'
    | 'none'
    | RateLimitGate
    | Readonly<Record<string, RateLimitGate>>;
  /** Minimum delay (ms) between consecutive launches (serialized across concurrent callers). */
  readonly invocationDelayMs?: number;
  /** Optional live log sink consuming normalized `AgentEvent`s. */
  readonly logSink?: AgentLogSink;
  /** Optional cost estimator used to populate `response.costUsd` when an adapter omits provider cost. */
  readonly costEstimator?: CostEstimator;
  /**
   * Optional around-middleware wrapping every physical agent launch.
   * Composed cleanly in JS using Rust `prepareLaunch()` metadata — zero async Rust->JS callbacks.
   */
  readonly wrapExec?: PhysicalExecMiddleware;
  /** Optional logger. */
  readonly logger?: LoggerLike;
}

/**
 * Streaming invocation handle returned by [`AgentRunner.stream`].
 *
 * Implements `AsyncIterable<AgentEvent>`, exposes cooperative `cancel(reason?)`,
 * and resolves the terminal [`AgentResponse`] via `.result`.
 */
export class AgentRunStream implements AsyncIterable<AgentEvent> {
  readonly #stream: NativeAgentStream;
  readonly #onEvent?: (event: AgentEvent) => void;
  readonly #customLogHandle?: Promise<AgentLogHandle>;
  readonly #cleanupSignal: () => void;
  readonly #onResponse?: (response: AgentResponse) => void;
  #resultPromise: Promise<AgentResponse> | null = null;
  #iterated = false;

  /** @internal */
  constructor(
    stream: NativeAgentStream,
    opts: {
      onEvent?: (event: AgentEvent) => void;
      customLogHandle?: Promise<AgentLogHandle>;
      cleanupSignal: () => void;
      onResponse?: (response: AgentResponse) => void;
    },
  ) {
    this.#stream = stream;
    this.#onEvent = opts.onEvent;
    this.#customLogHandle = opts.customLogHandle;
    this.#cleanupSignal = opts.cleanupSignal;
    this.#onResponse = opts.onResponse;
  }

  /** Trigger cooperative cancellation (sends ACP `session/cancel` before SIGTERM). */
  cancel(reason?: string): void {
    this.#stream.cancel(reason ?? null);
  }

  /** Terminal [`AgentResponse`] promise (resolves once the invocation finishes). */
  get result(): Promise<AgentResponse> {
    if (!this.#resultPromise) {
      this.#resultPromise = this.#consumeResult();
    }
    return this.#resultPromise;
  }

  async #consumeResult(): Promise<AgentResponse> {
    try {
      const raw = await this.#stream.result();
      const response = normalizeAgentResponse(raw);
      this.#onResponse?.(response);
      if (this.#customLogHandle) {
        const handle = await this.#customLogHandle;
        await handle.finish(response);
      }
      return response;
    } catch (err) {
      if (this.#customLogHandle) {
        const handle = await this.#customLogHandle.catch(() => undefined);
        await handle?.finish(undefined, err);
      }
      rethrowAgentError(err);
    } finally {
      this.#cleanupSignal();
    }
  }

  async *[Symbol.asyncIterator](): AsyncIterator<AgentEvent> {
    if (this.#iterated) {
      throw new AgentError('AGENT_PROTOCOL_ERROR', 'AgentRunStream can only be iterated once');
    }
    this.#iterated = true;
    const logHandle = this.#customLogHandle ? await this.#customLogHandle : undefined;
    let streamEnded = false;
    try {
      while (true) {
        let raw: Record<string, unknown> | null;
        try {
          raw = await this.#stream.nextEvent();
        } catch (err) {
          rethrowAgentError(err);
        }
        if (raw === null) {
          streamEnded = true;
          break;
        }
        const event = normalizeAgentEvent(raw);
        if (logHandle) {
          await logHandle.onEvent(event);
        }
        this.#onEvent?.(event);
        yield event;
      }
    } finally {
      if (!streamEnded) {
        this.#stream.cancel('Agent stream aborted');
      }
      // Ensure result promise & signal cleanup finish even if consumer breaks early.
      void this.result.catch(() => undefined);
    }
  }
}

function wireAbortSignal(signal?: AbortSignal): {
  readonly token: NativeCancelToken | null;
  readonly cleanup: () => void;
} {
  if (!signal) {
    return { token: null, cleanup: () => undefined };
  }
  const token = new native.NativeCancelToken();
  const forward = () => {
    const reason =
      typeof signal.reason === 'string'
        ? signal.reason
        : signal.reason instanceof Error
          ? signal.reason.message
          : 'Agent invocation cancelled';
    token.cancel(reason);
  };
  if (signal.aborted) {
    forward();
    return { token, cleanup: () => undefined };
  }
  signal.addEventListener('abort', forward, { once: true });
  return {
    token,
    cleanup: () => signal.removeEventListener('abort', forward),
  };
}

/**
 * Multi-adapter ACP-first agent runner backed by Rust `cadre-agent::AgentRunner`
 * over `cadre-sandbox::Sandbox::spawn()`.
 */
export class AgentRunner {
  readonly #native: NativeAgentRunner;
  readonly #adapters: Map<string, AgentAdapter>;
  readonly #defaultAdapterName?: string;
  readonly #explicitGates = new Map<string, RateLimitGate>();
  readonly #sharedGate?: RateLimitGate;
  readonly #customLogSink?: AgentLogSink;
  readonly #wrapExec?: PhysicalExecMiddleware;

  constructor(options: AgentRunnerOptions) {
    this.#adapters = new Map(Object.entries(options.adapters));
    if (this.#adapters.size === 0) {
      throw new AgentError('AGENT_INVALID_CONFIG', 'AgentRunner requires at least one adapter');
    }

    if (options.defaultAdapter !== undefined) {
      if (!this.#adapters.has(options.defaultAdapter)) {
        throw new AgentError(
          'AGENT_INVALID_CONFIG',
          `Unknown defaultAdapter "${options.defaultAdapter}"`,
        );
      }
      this.#defaultAdapterName = options.defaultAdapter;
    } else if (this.#adapters.size === 1) {
      this.#defaultAdapterName = this.#adapters.keys().next().value;
    }

    const gateOpt = options.rateLimitGate ?? 'per-adapter';
    let rustGatePolicy: 'per-adapter' | 'none' = 'per-adapter';
    let nativeSharedGate: ReturnType<typeof getNativeRateLimitGate>;

    if (gateOpt instanceof RateLimitGate) {
      this.#sharedGate = gateOpt;
      nativeSharedGate = getNativeRateLimitGate(gateOpt);
    } else if (gateOpt === 'none') {
      rustGatePolicy = 'none';
    } else if (gateOpt !== 'per-adapter') {
      rustGatePolicy = 'none';
      for (const [k, g] of Object.entries(gateOpt)) {
        this.#explicitGates.set(k, g);
      }
    }

    const nativeLogSink = getNativeFileAgentLogSink(options.logSink);
    if (options.logSink && !(options.logSink instanceof FileAgentLogSink)) {
      this.#customLogSink = options.logSink;
    }
    this.#wrapExec = options.wrapExec;

    const adapterSpecs = [...this.#adapters.entries()].map(([name, adapter]) => ({
      name,
      kind: adapter.kind,
      options: adapter.options,
    }));

    const wireConfig: Record<string, unknown> = {
      adapters: adapterSpecs,
      ...(this.#defaultAdapterName !== undefined
        ? { defaultAdapter: this.#defaultAdapterName }
        : {}),
      rateLimitPolicy: rustGatePolicy,
      ...(options.invocationDelayMs !== undefined
        ? { invocationDelayMs: options.invocationDelayMs }
        : {}),
    };

    try {
      this.#native = new native.NativeAgentRunner(
        wireConfig,
        getNativeSandbox(options.sandbox),
        nativeSharedGate ?? null,
        nativeLogSink ?? null,
        getNativeCostEstimator(options.costEstimator) ?? null,
      );
    } catch (err) {
      rethrowAgentError(err);
    }
  }

  listAdapters(): string[] {
    return this.#native.listAdapters();
  }

  getAdapter(name?: string): AgentAdapter {
    const resolved = name ?? this.#defaultAdapterName;
    if (!resolved) {
      throw new AgentError(
        'AGENT_INVALID_CONFIG',
        `Multiple adapters registered (${this.listAdapters().join(', ')}); specify request.adapter or defaultAdapter`,
      );
    }
    const adapter = this.#adapters.get(resolved);
    if (!adapter) {
      throw new AgentError(
        'AGENT_INVALID_CONFIG',
        `Unknown agent adapter "${resolved}". Registered: ${this.listAdapters().join(', ')}`,
      );
    }
    return adapter;
  }

  getRateLimitGate(adapterName?: string): RateLimitGate | undefined {
    if (this.#sharedGate) return this.#sharedGate;
    const key = adapterName ?? this.#defaultAdapterName;
    if (!key) return undefined;
    if (this.#explicitGates.has(key)) {
      return this.#explicitGates.get(key);
    }
    const nativeGate = this.#native.rateLimitGate(key);
    return nativeGate ? wrapNativeRateLimitGate(nativeGate) : undefined;
  }

  async init(adapterName?: string): Promise<void> {
    if (adapterName !== undefined) {
      await this.getAdapter(adapterName).init?.();
      return;
    }
    for (const adapter of this.#adapters.values()) {
      await adapter.init?.();
    }
  }

  /** Inspect launch command, args, loopback ports, and confinement inputs without spawning. */
  async prepareLaunch(request: AgentRequest): Promise<PreparedLaunch> {
    try {
      const res = await this.#native.prepareLaunch(serializeAgentRequest(request));
      return res as unknown as PreparedLaunch;
    } catch (err) {
      rethrowAgentError(err);
    }
  }

  /** Launch `request` and return an [`AgentRunStream`] (`AsyncIterable<AgentEvent>` + `.result`). */
  stream(request: AgentRequest): AgentRunStream {
    const adapterKey = request.adapter ?? this.#defaultAdapterName;
    const adapter = this.getAdapter(adapterKey);
    const invocationId =
      request.invocationId?.trim() || `${adapterKey ?? adapter.name}-${randomUUID().slice(0, 8)}`;
    const explicitGate = adapterKey ? this.#explicitGates.get(adapterKey) : undefined;

    const { token, cleanup } = wireAbortSignal(request.signal);
    const customLogHandle = this.#customLogSink
      ? this.#customLogSink.start(invocationId, adapter.name, request)
      : undefined;

    const wireReq = serializeAgentRequest({ ...request, invocationId });
    let nativeStream: NativeAgentStream;
    try {
      nativeStream = this.#native.stream(wireReq, token);
    } catch (err) {
      cleanup();
      rethrowAgentError(err);
    }

    return new AgentRunStream(nativeStream, {
      onEvent: request.onEvent,
      customLogHandle,
      cleanupSignal: cleanup,
      onResponse: explicitGate
        ? (resp) => {
            if (resp.ok) explicitGate.recordSuccess();
            else if (resp.error?.kind === 'rate-limit') {
              explicitGate.recordRateLimit(resp.error.retryAfterMs);
            } else if (resp.error?.kind === 'transport') {
              explicitGate.recordTransportFailure(resp.error.retryAfterMs);
            }
          }
        : undefined,
    });
  }

  /** Execute `request` to completion, supporting `onEvent`, `AbortSignal`, explicit gates, and `wrapExec`. */
  async run(request: AgentRequest): Promise<AgentResponse> {
    const adapterKey = request.adapter ?? this.#defaultAdapterName;
    const adapter = this.getAdapter(adapterKey);
    const explicitGate = adapterKey ? this.#explicitGates.get(adapterKey) : undefined;
    const invocationId =
      request.invocationId?.trim() || `${adapterKey ?? adapter.name}-${randomUUID().slice(0, 8)}`;

    if (explicitGate) {
      await explicitGate.waitIfPaused(request.signal);
    }

    const executePhysical = async (): Promise<AgentResponse> => {
      const stream = this.stream({ ...request, invocationId });
      for await (const _ev of stream) {
        // Events are dispatched to `request.onEvent` and custom `logSink` inside `AgentRunStream`.
      }
      return await stream.result;
    };

    if (!this.#wrapExec) {
      return executePhysical();
    }

    const prepared = await this.prepareLaunch({ ...request, invocationId });
    const ctx: PhysicalExecContext = {
      invocationId,
      adapter: adapter.name,
      attempt: 1,
      request,
      command: prepared.command,
      args: prepared.args,
      prepared,
    };
    return this.#wrapExec(ctx, executePhysical);
  }
}
