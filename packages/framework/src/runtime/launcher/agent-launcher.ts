import { resolve, join } from 'node:path';
import { stat } from 'node:fs/promises';
import { randomUUID } from 'node:crypto';
import type { AgentInvocation, AgentResult } from '../context/types.js';
import type {
  BackendRuntimeConfig,
  LoggerLike,
  AgentBackend,
  AgentInvocationOptions,
  BackendFactory,
} from '../backend/contract.js';
import { createAgentBackend, getAgentBackendDescriptor } from '../backend/factory.js';
import { createJsonlProgressTracker } from '../backend/progress-tracker.js';
import type { RateLimitGate } from './rate-limit-gate.js';
import type { SandboxExecutor } from '../sandbox/types.js';
import type { CommandExecutor } from '../types.js';
import { AgentLogStreamWriter, type AgentLogStatus } from '../logs/agent-log-stream.js';
import { abortableSleep } from '../../internal/async.js';

/** Metadata describing a single agent (for validateAgentFiles). */
export interface AgentDefinitionLike {
  name: string;
}

/** Optional dependency-injection and runtime controls for AgentLauncher. */
export interface AgentLauncherOptions<TAgent extends string = string> {
  /** Pre-constructed AgentBackend instance to use for this launcher. */
  backend?: AgentBackend<TAgent>;
  /** Scoped BackendFactory invoked for this launcher without touching global factories. */
  backendFactory?: BackendFactory;
  /** Optional shared rate-limit / transport-storm backoff gate across concurrent launches. */
  rateLimitGate?: RateLimitGate;
  /** Minimum delay in ms enforced between consecutive agent launches (serialized across concurrent callers). */
  invocationDelayMs?: number;
  /** Clock function for invocation pacing (injectable for deterministic testing). */
  now?: () => number;
  /** Sleep function for invocation pacing (injectable for deterministic testing). */
  sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
  /** Optional hook invoked after every launch completes (e.g. to persist agent logs). */
  onLog?: (invocation: AgentInvocation<TAgent>, result: AgentResult<TAgent>) => Promise<void> | void;
  /** Optional default unified command executor forwarded to backend invocations when not overridden per-call. */
  executor?: CommandExecutor;
  /** Optional default OS-confinement executor forwarded to backend invocations when not overridden per-call. */
  sandbox?: SandboxExecutor;
  /** Optional directory for automatic live agent log streaming (`<id>.log` + `<id>.meta.json`). */
  agentLogDir?: string;
}

function defaultPacingSleep(ms: number, signal?: AbortSignal): Promise<void> {
  return abortableSleep(ms, signal, 'AgentLauncher pacing aborted');
}

function configuredLogModel(config: BackendRuntimeConfig, backend: AgentBackend): string | undefined {
  if (backend.getDefaultModel) {
    return backend.getDefaultModel();
  }
  const descriptor = backend.descriptor ?? getAgentBackendDescriptor(backend.name);
  if (descriptor?.resolveConfiguredModel) {
    return descriptor.resolveConfiguredModel(config);
  }
  return config.agent.model;
}

async function statOrNull(filePath: string): Promise<{ size: number } | null> {
  try {
    return await stat(filePath);
  } catch {
    return null;
  }
}

/**
 * Spawns agent invocations as headless child processes via the configured backend.
 */
export class AgentLauncher<TAgent extends string = string> {
  private readonly backend: AgentBackend<TAgent> | AgentBackend;
  private readonly rateLimitGate?: RateLimitGate;
  private readonly invocationDelayMs: number;
  private readonly now: () => number;
  private readonly sleep: (ms: number, signal?: AbortSignal) => Promise<void>;
  private readonly onLog?: (invocation: AgentInvocation<TAgent>, result: AgentResult<TAgent>) => Promise<void> | void;
  private readonly executor?: CommandExecutor;
  private readonly sandbox?: SandboxExecutor;
  private readonly agentLogDir?: string;
  private nextLaunchAllowedAt = 0;
  private pacingQueue: Promise<void> = Promise.resolve();

  constructor(
    private readonly config: BackendRuntimeConfig,
    private readonly logger: LoggerLike,
    options?: AgentLauncherOptions<TAgent>,
  ) {
    if (options?.backend) {
      this.backend = options.backend;
    } else if (options?.backendFactory) {
      this.backend = options.backendFactory(config, logger);
    } else {
      this.backend = createAgentBackend(config, logger);
    }
    this.rateLimitGate = options?.rateLimitGate;
    this.invocationDelayMs = options?.invocationDelayMs ?? 0;
    this.now = options?.now ?? (() => Date.now());
    this.sleep = options?.sleep ?? defaultPacingSleep;
    this.onLog = options?.onLog;
    this.executor = options?.executor;
    this.sandbox = options?.sandbox;
    this.agentLogDir = options?.agentLogDir;
  }

  /** Return the shared RateLimitGate bound to this launcher, if configured. */
  getRateLimitGate(): RateLimitGate | undefined {
    return this.rateLimitGate;
  }

  private async awaitLaunchGate(signal?: AbortSignal): Promise<number> {
    let waitedMs = 0;
    if (this.rateLimitGate) {
      waitedMs += await this.rateLimitGate.waitIfPaused(signal);
    }
    if (this.invocationDelayMs > 0) {
      const waitForSlot = async (): Promise<number> => {
        if (signal?.aborted) {
          throw signal.reason ?? new Error('AgentLauncher pacing aborted');
        }
        const now = this.now();
        const waitMs = Math.max(0, this.nextLaunchAllowedAt - now);
        if (waitMs > 0) {
          await this.sleep(waitMs, signal);
        }
        this.nextLaunchAllowedAt = this.now() + this.invocationDelayMs;
        return waitMs;
      };
      const slotPromise = this.pacingQueue.then(waitForSlot, waitForSlot);
      this.pacingQueue = slotPromise.then(() => undefined, () => undefined);
      waitedMs += await slotPromise;
      // Re-check shared pause gate in case another worker tripped it while we waited for pacing
      if (this.rateLimitGate) {
        waitedMs += await this.rateLimitGate.waitIfPaused(signal);
      }
    }
    return waitedMs;
  }

  /**
   * Validate that all agent instruction files exist and are non-empty.
   * Returns an array of error strings for any missing or empty files.
   * Source files in agentDir always use plain `{name}.md`.
   */
  static async validateAgentFiles(agentDir: string, agentDefinitions: readonly AgentDefinitionLike[]): Promise<string[]> {
    const resolvedDir = resolve(agentDir);
    const issues: string[] = [];
    for (const agent of agentDefinitions) {
      // agentDir always stores plain {name}.md source files.
      const filePath = join(resolvedDir, `${agent.name}.md`);
      const fileStat = await statOrNull(filePath);
      if (fileStat === null) {
        issues.push(`  ❌ Missing: ${filePath}`);
      } else if (fileStat.size === 0) {
        issues.push(`  ❌ Empty:   ${filePath}`);
      }
    }
    return issues;
  }

  /**
   * Validate that the backend is ready (e.g., CLI available).
   */
  async init(): Promise<void> {
    await this.backend.init();
  }

  /**
   * Launch an agent in the context of a specific worktree.
   */
  async launchAgent(
    invocation: AgentInvocation<TAgent>,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult<TAgent>> {
    const queueDelayMs = await this.awaitLaunchGate(options?.signal);

    const invokeStartMs = this.now();
    let logWriter: AgentLogStreamWriter | undefined;
    if (this.agentLogDir) {
      const invocationId =
        options?.logInvocationId ??
        `${invocation.agent}-${invocation.workItemId}${invocation.sessionId ? `-${invocation.sessionId}` : ''}-${randomUUID().slice(0, 8)}`;
      const metaOverrides = options?.logMeta;
      const effectiveModel = invocation.modelOverride
        ?? configuredLogModel(this.config, this.backend)
        ?? 'unknown';
      logWriter = new AgentLogStreamWriter({
        logDir: this.agentLogDir,
        invocationId,
        meta: {
          stage: metaOverrides?.stage ?? `phase-${invocation.phase}`,
          role: metaOverrides?.role ?? invocation.agent,
          backend: metaOverrides?.backend ?? this.backend.name,
          model: metaOverrides?.model ?? effectiveModel,
          attempt: metaOverrides?.attempt ?? 1,
          startedAt: metaOverrides?.startedAt ?? new Date(invokeStartMs).toISOString(),
          ...(metaOverrides?.generation !== undefined ? { generation: metaOverrides.generation } : {}),
          ...(metaOverrides?.taskId !== undefined
            ? { taskId: metaOverrides.taskId }
            : invocation.workItemId
              ? { taskId: invocation.workItemId }
              : {}),
          ...(metaOverrides?.unitId !== undefined ? { unitId: metaOverrides.unitId } : {}),
        },
      });
      await logWriter.start();
    }

    const effectiveExecutor = options?.executor ?? (options?.sandbox ? undefined : this.executor);
    const effectiveSandbox = options?.sandbox ?? this.sandbox;
    const callerOnData = options?.onData;
    const wrappedOnData = logWriter
      ? (chunk: string, stream: 'stdout' | 'stderr'): void => {
          logWriter.append(chunk, stream);
          callerOnData?.(chunk, stream);
        }
      : callerOnData;

    const isProgressEvent = options?.progressTimeoutMs !== undefined && options.isProgressChunk === undefined
      ? (this.backend.descriptor?.isProgressEvent ?? getAgentBackendDescriptor(this.backend.name)?.isProgressEvent)
      : undefined;
    const defaultIsProgressChunk = isProgressEvent ? createJsonlProgressTracker(isProgressEvent) : undefined;

    const effectiveOptions: AgentInvocationOptions | undefined =
      options !== undefined
      || effectiveExecutor !== undefined
      || effectiveSandbox !== undefined
      || wrappedOnData !== undefined
      || defaultIsProgressChunk !== undefined
        ? {
            ...options,
            ...(effectiveExecutor !== undefined ? { executor: effectiveExecutor } : {}),
            ...(effectiveSandbox !== undefined ? { sandbox: effectiveSandbox } : {}),
            ...(wrappedOnData !== undefined ? { onData: wrappedOnData } : {}),
            ...(defaultIsProgressChunk !== undefined ? { isProgressChunk: defaultIsProgressChunk } : {}),
          }
        : undefined;

    let rawResult: AgentResult<TAgent>;
    try {
      const invokeBackend = this.backend as AgentBackend<TAgent>;
      rawResult = effectiveOptions !== undefined
        ? await invokeBackend.invoke(invocation, worktreePath, effectiveOptions)
        : await invokeBackend.invoke(invocation, worktreePath);
    } catch (err) {
      if (logWriter) {
        const aborted = options?.signal?.aborted === true;
        await logWriter.complete({
          status: aborted ? 'cancelled' : 'failed',
          completedAt: new Date(this.now()).toISOString(),
          durationMs: Math.max(0, this.now() - invokeStartMs),
          error: err instanceof Error ? err.message : String(err),
        });
      }
      throw err;
    }

    if (logWriter) {
      const status: Exclude<AgentLogStatus, 'running'> = rawResult.success
        ? 'ok'
        : rawResult.cancelled
          ? 'cancelled'
          : 'failed';
      const usageDetail = rawResult.tokenUsage ?? undefined;
      const hasSplitUsage =
        usageDetail !== undefined
        && !(usageDetail.input === 0 && usageDetail.output === 0 && usageDetail.status === 'estimated');
      await logWriter.complete({
        status,
        completedAt: new Date(this.now()).toISOString(),
        durationMs: rawResult.duration,
        ...(hasSplitUsage
          ? {
              inputTokens: usageDetail.input,
              outputTokens: usageDetail.output,
              ...(usageDetail.cachedInput !== undefined ? { cachedTokens: usageDetail.cachedInput } : {}),
            }
          : {}),
        ...(rawResult.error !== undefined ? { error: rawResult.error } : {}),
        fallbackStdout: rawResult.rawStdout ?? rawResult.stdout,
        fallbackStderr: rawResult.stderr,
      });
    }

    const result: AgentResult<TAgent> = queueDelayMs > 0
      ? { ...rawResult, queueDelayMs }
      : rawResult;

    if (this.rateLimitGate) {
      if (result.success) {
        this.rateLimitGate.recordSuccess();
      } else if (result.failureKind === 'rate-limit') {
        this.rateLimitGate.recordRateLimit(result.retryAfterMs);
      } else if (result.failureKind === 'transport') {
        this.rateLimitGate.recordTransportFailure(result.retryAfterMs);
      }
    }

    if (this.onLog) {
      await this.onLog(invocation, result);
    }

    return result;
  }
}
