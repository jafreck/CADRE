/**
 * Multi-adapter agent runner coordinating sandboxing, pacing, rate-limit gates,
 * unified `AgentEvent` streaming, progress timeouts, and live logging.
 *
 * @module agent/runner
 */

import { randomUUID } from 'node:crypto';
import { abortableSleep } from '../internal/async.js';
import type { SandboxExecRequest, SandboxExecResult, SandboxExecutor } from '../sandbox/types.js';
import type { CostEstimator } from './cost.js';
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
  type McpServerSpec,
  type PhysicalExecEndEvent,
  type PhysicalExecStartEvent,
  type PreparedCliInvocation,
} from './types.js';

const NOOP_LOGGER: LoggerLike = {
  debug: () => undefined,
  info: () => undefined,
  warn: () => undefined,
  error: () => undefined,
};

function extractMcpLoopbackPorts(
  mcpServers: Readonly<Record<string, McpServerSpec>> | undefined,
): number[] {
  if (!mcpServers) return [];
  const ports = new Set<number>();
  for (const spec of Object.values(mcpServers)) {
    if (spec.transport !== 'http') continue;
    try {
      const url = new URL(spec.url);
      const host = url.hostname.toLowerCase();
      if (host !== '127.0.0.1' && host !== 'localhost' && host !== '::1' && host !== '[::1]') {
        continue;
      }
      const port = url.port
        ? Number(url.port)
        : url.protocol === 'https:'
          ? 443
          : url.protocol === 'http:'
            ? 80
            : 0;
      if (Number.isInteger(port) && port > 0 && port <= 65535) {
        ports.add(port);
      }
    } catch {
      // Ignore malformed URLs; adapter/CLI will report them.
    }
  }
  return [...ports];
}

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
  /** Optional cost estimator used to populate `response.costUsd` when an adapter omits provider cost. */
  readonly costEstimator?: CostEstimator;
  /**
   * Optional lifecycle hook invoked before every physical `sandbox.exec()` call
   * (including adapter-internal fallback retries). Throwing aborts the launch.
   */
  readonly onExecStart?: (event: PhysicalExecStartEvent) => void | Promise<void>;
  /**
   * Optional lifecycle hook invoked after every physical `sandbox.exec()` call settles.
   */
  readonly onExecEnd?: (event: PhysicalExecEndEvent) => void | Promise<void>;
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
  private readonly costEstimator?: CostEstimator;
  private readonly onExecStart?: (event: PhysicalExecStartEvent) => void | Promise<void>;
  private readonly onExecEnd?: (event: PhysicalExecEndEvent) => void | Promise<void>;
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
    this.costEstimator = options.costEstimator;
    this.onExecStart = options.onExecStart;
    this.onExecEnd = options.onExecEnd;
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
    const waitStartedAt = this.now();

    let queueDelayMs = 0;
    try {
      queueDelayMs = await this.awaitLaunchGate(gate, request.signal);
    } catch (err) {
      if (request.signal?.aborted) {
        const elapsed = Math.max(0, Math.round(this.now() - waitStartedAt));
        return {
          ok: false,
          status: 'cancelled',
          adapter: adapter.name,
          ...(request.model ? { model: request.model } : adapter.defaultModel ? { model: adapter.defaultModel } : {}),
          text: '',
          exitCode: 130,
          durationMs: 0,
          ...(elapsed > 0 ? { queueDelayMs: elapsed } : {}),
          usage: null,
          toolCalls: [],
          error: { message: 'Agent invocation cancelled', kind: 'unknown' },
          stderr: '',
        };
      }
      throw err;
    }

    const invocationId = request.invocationId?.trim() || `${adapterKey ?? adapter.name}-${randomUUID().slice(0, 8)}`;
    const logHandle: AgentLogHandle | undefined = this.logSink
      ? await this.logSink.start(invocationId, adapter.name, request)
      : undefined;

    const emitEvent = (event: AgentEvent): void => {
      logHandle?.onEvent(event);
      request.onEvent?.(event);
    };

    const mcpLoopbackPorts = extractMcpLoopbackPorts(request.mcpServers);
    let physicalAttempt = 0;

    const runtime: AdapterExecutionContext = {
      confined: this.sandbox.confined,
      logger: this.logger,
      exec: async (
        prepared: PreparedCliInvocation,
        parser: AgentStreamParser,
      ): Promise<{ readonly exec: SandboxExecResult; readonly response: AgentResponse }> => {
        physicalAttempt += 1;
        const startEvent: PhysicalExecStartEvent = {
          invocationId,
          adapter: adapter.name,
          attempt: physicalAttempt,
          request,
          command: prepared.command,
          args: prepared.args,
        };
        await this.onExecStart?.(startEvent);
        await request.onExecStart?.(startEvent);

        const timeout = prepared.timeout ?? request.timeout;
        const customProgress = timeout?.isProgress;
        let sawStdoutChunk = false;
        let sawStderrChunk = false;

        const mergedReadableRoots = [
          ...new Set([
            ...(request.filesystem?.readableRoots ?? []),
            ...(request.filesystem?.sandboxReadableRoots ?? []),
            ...(prepared.readableRoots ?? []),
          ]),
        ];

        const execReq: SandboxExecRequest = {
          command: prepared.command,
          args: prepared.args,
          cwd: request.cwd,
          network: {
            mode: 'online',
            ...(prepared.allowLocalLoopback
              ? { allowLocalLoopback: true }
              : mcpLoopbackPorts.length > 0
                ? { allowedLoopbackPorts: mcpLoopbackPorts }
                : {}),
          },
          ...(prepared.stdin !== undefined ? { stdin: prepared.stdin } : {}),
          ...(prepared.env !== undefined ? { env: prepared.env } : {}),
          ...(prepared.writableRoots !== undefined
            ? { writableRoots: prepared.writableRoots }
            : request.filesystem?.writableRoots !== undefined
              ? { writableRoots: request.filesystem.writableRoots }
              : {}),
          ...(mergedReadableRoots.length > 0 ? { readableRoots: mergedReadableRoots } : {}),
          ...(prepared.scratchFiles !== undefined ? { scratchFiles: prepared.scratchFiles } : {}),
          ...(timeout !== undefined
            ? {
                timeout: {
                  ...(timeout.totalMs !== undefined ? { totalMs: timeout.totalMs } : {}),
                  ...(timeout.inactivityMs !== undefined ? { inactivityMs: timeout.inactivityMs } : {}),
                  ...(timeout.progressMs !== undefined ? { progressMs: timeout.progressMs } : {}),
                },
              }
            : {}),
          onOutput: (chunk, stream, controls) => {
            if (chunk.length > 0) {
              if (stream === 'stdout') sawStdoutChunk = true;
              else sawStderrChunk = true;
            }
            const events = parser.feed(chunk, stream);
            let hasProgress = false;
            for (const event of events) {
              if (isProgressAgentEvent(event)) hasProgress = true;
              emitEvent(event);
            }
            const progressed = customProgress ? customProgress(chunk, stream) : hasProgress;
            if (progressed) controls?.noteProgress();
          },
          ...(request.signal !== undefined ? { signal: request.signal } : {}),
        };

        let execResult: SandboxExecResult;
        try {
          execResult = await this.sandbox.exec(execReq);
        } catch (err) {
          const endErrEvent: PhysicalExecEndEvent = { ...startEvent, error: err };
          await this.onExecEnd?.(endErrEvent);
          await request.onExecEnd?.(endErrEvent);
          throw err;
        }

        // Fallback feed for SandboxExecutor implementations that return buffered stdout/stderr
        // without invoking the streaming onOutput callback.
        if (!sawStdoutChunk && execResult.stdout.length > 0) {
          for (const event of parser.feed(execResult.stdout, 'stdout')) {
            emitEvent(event);
          }
        }
        if (!sawStderrChunk && execResult.stderr.length > 0) {
          for (const event of parser.feed(execResult.stderr, 'stderr')) {
            emitEvent(event);
          }
        }

        const parsed = await parser.finalize(execResult);
        const cancelled = execResult.cancelled || request.signal?.aborted === true;
        const status: AgentRunStatus = cancelled
          ? 'cancelled'
          : execResult.timedOut
            ? 'timed-out'
            : parsed.ok
              ? 'completed'
              : 'failed';
        const ok = status === 'completed';

        const costUsd = parsed.costUsd !== undefined
          ? parsed.costUsd
          : (this.costEstimator && parsed.usage ? this.costEstimator.estimateUsage(parsed.usage).totalCost : undefined);

        const resolvedModel = parsed.observedModel ?? parsed.model ?? request.model ?? adapter.defaultModel;

        const response: AgentResponse = {
          ok,
          status,
          adapter: adapter.name,
          ...(resolvedModel ? { model: resolvedModel } : {}),
          ...(parsed.observedModel ? { observedModel: parsed.observedModel } : {}),
          text: parsed.text,
          exitCode: execResult.exitCode,
          durationMs: execResult.durationMs,
          ...(queueDelayMs > 0 ? { queueDelayMs } : {}),
          ...(execResult.timeoutAxis !== undefined ? { timeoutAxis: execResult.timeoutAxis } : {}),
          usage: parsed.usage,
          ...(costUsd !== undefined ? { costUsd } : {}),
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

        const endEvent: PhysicalExecEndEvent = { ...startEvent, exec: execResult, response };
        await this.onExecEnd?.(endEvent);
        await request.onExecEnd?.(endEvent);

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
    if (signal?.aborted) throw signal.reason ?? new Error('AgentRunner pacing aborted');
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
