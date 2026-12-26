/**
 * Multi-adapter agent runner coordinating sandboxing, pacing, rate-limit gates,
 * unified `AgentEvent` streaming, progress timeouts, and live logging.
 *
 * @module agent/runner
 */

import { randomUUID } from 'node:crypto';
import { abortableSleep } from '../internal/async.js';
import type { SandboxExecRequest, SandboxExecResult, SandboxExecutor } from '../sandbox/types.js';
import type { AgentLogHandle, AgentLogSink } from './log-sink.js';
import { RateLimitGate } from './rate-limit-gate.js';
import {
  isProgressAgentEvent,
  type AdapterExecutionContext,
  type AgentAdapter,
  type AgentEvent,
  type AgentRequest,
  type AgentResponse,
  type AgentRunStatus,
  type AgentStreamParser,
  type LoggerLike,
  type PreparedCliInvocation,
} from './types.js';

const NOOP_LOGGER: LoggerLike = {
  debug: () => undefined,
  info: () => undefined,
  warn: () => undefined,
  error: () => undefined,
};

export interface AgentRunnerOptions {
  /** Map of named adapters available to this runner. */
  readonly adapters: Readonly<Record<string, AgentAdapter>>;
  /** Default adapter name when `request.adapter` is omitted (defaults to sole adapter if only one). */
  readonly defaultAdapter?: string;
  /** Sandbox executor used to run every agent subprocess. */
  readonly sandbox: SandboxExecutor;
  /**
   * Rate-limit / transport-storm backoff coordination:
   * - `'per-adapter'` (default): creates an independent `RateLimitGate` per adapter
   * - `RateLimitGate`: shared gate across all adapters
   * - `Record<string, RateLimitGate>`: explicit per-adapter gates
   * - `'none'`: disable rate-limit gating
   */
  readonly rateLimitGate?: 'per-adapter' | 'none' | RateLimitGate | Readonly<Record<string, RateLimitGate>>;
  /** Minimum delay (ms) between consecutive launches (serialized across concurrent callers). */
  readonly invocationDelayMs?: number;
  /** Optional live log sink consuming normalized `AgentEvent`s. */
  readonly logSink?: AgentLogSink;
  /** Optional logger. */
  readonly logger?: LoggerLike;
  /** Injectable clock for deterministic tests. */
  readonly now?: () => number;
  /** Injectable sleep for deterministic tests. */
  readonly sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
}

export class AgentRunner {
  private readonly adapters: Map<string, AgentAdapter>;
  private readonly defaultAdapterName?: string;
  private readonly sandbox: SandboxExecutor;
  private readonly gates = new Map<string, RateLimitGate>();
  private readonly sharedGate?: RateLimitGate;
  private readonly invocationDelayMs: number;
  private readonly logSink?: AgentLogSink;
  private readonly logger: LoggerLike;
  private readonly now: () => number;
  private readonly sleep: (ms: number, signal?: AbortSignal) => Promise<void>;
  private nextLaunchAllowedAt = 0;
  private pacingQueue: Promise<void> = Promise.resolve();

  constructor(options: AgentRunnerOptions) {
    this.adapters = new Map(Object.entries(options.adapters));
    if (this.adapters.size === 0) {
      throw new Error('AgentRunner requires at least one adapter');
    }
    if (options.defaultAdapter !== undefined) {
      if (!this.adapters.has(options.defaultAdapter)) {
        throw new Error(`Unknown defaultAdapter "${options.defaultAdapter}"`);
      }
      this.defaultAdapterName = options.defaultAdapter;
    } else if (this.adapters.size === 1) {
      this.defaultAdapterName = this.adapters.keys().next().value;
    }
    this.sandbox = options.sandbox;
    this.invocationDelayMs = options.invocationDelayMs ?? 0;
    this.logSink = options.logSink;
    this.logger = options.logger ?? NOOP_LOGGER;
    this.now = options.now ?? (() => Date.now());
    this.sleep = options.sleep ?? ((ms, signal) => abortableSleep(ms, signal, 'AgentRunner pacing aborted'));

    const gateOpt = options.rateLimitGate ?? 'per-adapter';
    if (gateOpt instanceof RateLimitGate) {
      this.sharedGate = gateOpt;
    } else if (gateOpt === 'per-adapter') {
      for (const name of this.adapters.keys()) {
        this.gates.set(name, new RateLimitGate({ logger: this.logger, now: this.now, sleep: this.sleep }));
      }
    } else if (gateOpt !== 'none') {
      for (const [name, gate] of Object.entries(gateOpt)) {
        this.gates.set(name, gate);
      }
    }
  }

  listAdapters(): string[] {
    return [...this.adapters.keys()].sort();
  }

  getAdapter(name?: string): AgentAdapter {
    const resolved = name ?? this.defaultAdapterName;
    if (!resolved) {
      throw new Error(
        `Multiple adapters registered (${this.listAdapters().join(', ')}); specify request.adapter or defaultAdapter`,
      );
    }
    const adapter = this.adapters.get(resolved);
    if (!adapter) {
      throw new Error(
        `Unknown agent adapter "${resolved}". Registered: ${this.listAdapters().join(', ')}`,
      );
    }
    return adapter;
  }

  getRateLimitGate(adapterName?: string): RateLimitGate | undefined {
    if (this.sharedGate) return this.sharedGate;
    const key = adapterName ?? this.defaultAdapterName;
    return key ? this.gates.get(key) : undefined;
  }

  async init(adapterName?: string): Promise<void> {
    if (adapterName !== undefined) {
      await this.getAdapter(adapterName).init?.();
      return;
    }
    for (const adapter of this.adapters.values()) {
      await adapter.init?.();
    }
  }

  async run(request: AgentRequest): Promise<AgentResponse> {
    const adapterKey = request.adapter ?? this.defaultAdapterName;
    const adapter = this.getAdapter(adapterKey);
    const gate = this.getRateLimitGate(adapterKey);
    const queueDelayMs = await this.awaitLaunchGate(gate, request.signal);

    const invocationId = `${adapterKey ?? adapter.name}-${randomUUID().slice(0, 8)}`;
    const logHandle: AgentLogHandle | undefined = this.logSink
      ? await this.logSink.start(invocationId, adapter.name, request)
      : undefined;

    const emitEvent = (event: AgentEvent): void => {
      logHandle?.onEvent(event);
      request.onEvent?.(event);
    };

    const runtime: AdapterExecutionContext = {
      confined: this.sandbox.confined,
      logger: this.logger,
      exec: async (
        prepared: PreparedCliInvocation,
        parser: AgentStreamParser,
      ): Promise<{ readonly exec: SandboxExecResult; readonly response: AgentResponse }> => {
        const timeout = prepared.timeout ?? request.timeout;
        const customProgress = timeout?.isProgress;
        let handledByProgressHook = false;

        const processChunk = (chunk: string, stream: 'stdout' | 'stderr'): boolean => {
          const events = parser.feed(chunk, stream);
          let hasProgress = false;
          for (const event of events) {
            if (isProgressAgentEvent(event)) hasProgress = true;
            emitEvent(event);
          }
          return customProgress ? customProgress(chunk, stream) : hasProgress;
        };

        const execReq: SandboxExecRequest = {
          command: prepared.command,
          args: prepared.args,
          cwd: request.cwd,
          network: {
            mode: 'online',
            ...(prepared.allowLocalLoopback ? { allowLocalLoopback: true } : {}),
          },
          ...(prepared.stdin !== undefined ? { stdin: prepared.stdin } : {}),
          ...(prepared.env !== undefined ? { env: prepared.env } : {}),
          ...(prepared.writableRoots !== undefined
            ? { writableRoots: prepared.writableRoots }
            : request.filesystem?.writableRoots !== undefined
              ? { writableRoots: request.filesystem.writableRoots }
              : {}),
          ...(prepared.readableRoots !== undefined
            ? { readableRoots: prepared.readableRoots }
            : request.filesystem?.readableRoots !== undefined
              ? { readableRoots: request.filesystem.readableRoots }
              : {}),
          ...(prepared.scratchFiles !== undefined ? { scratchFiles: prepared.scratchFiles } : {}),
          ...(timeout !== undefined
            ? {
                timeout: {
                  ...timeout,
                  ...(timeout.progressMs !== undefined
                    ? {
                        isProgress: (chunk: string, stream: 'stdout' | 'stderr') => {
                          handledByProgressHook = true;
                          return processChunk(chunk, stream);
                        },
                      }
                    : {}),
                },
              }
            : {}),
          onOutput: (chunk, stream) => {
            if (handledByProgressHook) {
              handledByProgressHook = false;
              return;
            }
            processChunk(chunk, stream);
          },
          ...(request.signal !== undefined ? { signal: request.signal } : {}),
        };

        const execResult = await this.sandbox.exec(execReq);
        const parsed = parser.finalize(execResult);
        const cancelled = execResult.cancelled || request.signal?.aborted === true;
        const status: AgentRunStatus = cancelled
          ? 'cancelled'
          : execResult.timedOut
            ? 'timed-out'
            : parsed.ok
              ? 'completed'
              : 'failed';
        const ok = status === 'completed';

        const response: AgentResponse = {
          ok,
          status,
          adapter: adapter.name,
          ...(parsed.model ? { model: parsed.model } : request.model ? { model: request.model } : adapter.defaultModel ? { model: adapter.defaultModel } : {}),
          text: parsed.text,
          exitCode: execResult.exitCode,
          durationMs: execResult.durationMs,
          ...(queueDelayMs > 0 ? { queueDelayMs } : {}),
          ...(execResult.timeoutAxis !== undefined ? { timeoutAxis: execResult.timeoutAxis } : {}),
          usage: parsed.usage,
          ...(parsed.costUsd !== undefined ? { costUsd: parsed.costUsd } : {}),
          toolCalls: parsed.toolCalls,
          ...(!ok
            ? {
                error: cancelled
                  ? { message: 'Agent invocation cancelled', kind: 'unknown' }
                  : parsed.error ?? {
                      message: execResult.stderr.trim() || `Exit code: ${execResult.exitCode}`,
                      kind: 'unknown',
                    },
              }
            : {}),
          stderr: execResult.stderr,
          ...(parsed.rawStdout !== undefined ? { rawStdout: parsed.rawStdout } : {}),
          ...(parsed.providerMeta !== undefined ? { providerMeta: parsed.providerMeta } : {}),
        };
        return { exec: execResult, response };
      },
    };

    try {
      const response = await adapter.invoke(request, runtime);
      if (gate) {
        if (response.ok) {
          gate.recordSuccess();
        } else if (response.error?.kind === 'rate-limit') {
          gate.recordRateLimit(response.error.retryAfterMs);
        } else if (response.error?.kind === 'transport') {
          gate.recordTransportFailure(response.error.retryAfterMs);
        }
      }
      await logHandle?.finish(response);
      return response;
    } catch (err) {
      await logHandle?.finish(undefined, err);
      throw err;
    }
  }

  private async awaitLaunchGate(gate: RateLimitGate | undefined, signal?: AbortSignal): Promise<number> {
    let waitedMs = 0;
    if (gate) waitedMs += await gate.waitIfPaused(signal);
    if (this.invocationDelayMs > 0) {
      const waitForSlot = async (): Promise<number> => {
        if (signal?.aborted) throw signal.reason ?? new Error('AgentRunner pacing aborted');
        const now = this.now();
        const waitMs = Math.max(0, this.nextLaunchAllowedAt - now);
        if (waitMs > 0) await this.sleep(waitMs, signal);
        this.nextLaunchAllowedAt = this.now() + this.invocationDelayMs;
        return waitMs;
      };
      const slotPromise = this.pacingQueue.then(waitForSlot, waitForSlot);
      this.pacingQueue = slotPromise.then(() => undefined, () => undefined);
      waitedMs += await slotPromise;
      if (gate) waitedMs += await gate.waitIfPaused(signal);
    }
    return waitedMs;
  }
}
