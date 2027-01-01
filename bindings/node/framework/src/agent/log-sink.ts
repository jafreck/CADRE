import { native, type NativeFileAgentLogSink } from '@cadre-dev/native';
import { rethrowAgentError } from './errors.js';
import type { AgentEvent, AgentRequest, AgentResponse, AgentRunStatus } from './types.js';

export interface AgentLogHandle {
  onEvent(event: AgentEvent): void | Promise<void>;
  flush?(): Promise<void>;
  finish(response?: AgentResponse, error?: unknown): Promise<void>;
}

export interface AgentLogSink {
  start(invocationId: string, adapter: string, request: AgentRequest): Promise<AgentLogHandle>;
}

export interface AgentLogMetadata {
  readonly id: string;
  readonly adapter: string;
  readonly model?: string;
  readonly status: 'running' | AgentRunStatus;
  readonly startedAt: string;
  readonly completedAt?: string;
  readonly durationMs?: number;
  readonly inputTokens?: number;
  readonly outputTokens?: number;
  readonly cachedTokens?: number;
  readonly costUsd?: number;
  readonly error?: string;
  readonly tags?: Readonly<Record<string, string>>;
  readonly logFile: string;
  readonly jsonlFile: string;
}

/** Format one normalized `AgentEvent` into a human-readable log line (or `null` if non-display). */
export function formatAgentEvent(event: AgentEvent): string | null {
  try {
    return native.formatAgentEventNative(event as unknown as Record<string, unknown>);
  } catch (err) {
    rethrowAgentError(err);
  }
}

const NATIVE_LOG_SINK_MAP = new WeakMap<FileAgentLogSink, NativeFileAgentLogSink>();

/** @internal Extract underlying `NativeFileAgentLogSink` for `AgentRunner`. */
export function getNativeFileAgentLogSink(
  sink?: AgentLogSink,
): NativeFileAgentLogSink | undefined {
  return sink instanceof FileAgentLogSink ? NATIVE_LOG_SINK_MAP.get(sink) : undefined;
}

/**
 * Async buffered JSONL + formatted text file log sink backed by Rust `cadre-agent::FileAgentLogSink`.
 *
 * Writes `<id>.jsonl`, `<id>.log`, and atomic `<id>.meta.json` lifecycle summaries.
 */
export class FileAgentLogSink implements AgentLogSink {
  readonly #native: NativeFileAgentLogSink;

  constructor(logDir: string) {
    this.#native = new native.NativeFileAgentLogSink(logDir);
    NATIVE_LOG_SINK_MAP.set(this, this.#native);
  }

  get logDir(): string {
    return this.#native.logDir;
  }

  async start(
    invocationId: string,
    adapter: string,
    request: AgentRequest,
  ): Promise<AgentLogHandle> {
    const handle = await this.#native.start(
      invocationId,
      adapter,
      request.model ?? null,
      request.tags ? { ...request.tags } : null,
    );
    let pending: Promise<void> = Promise.resolve();
    return {
      onEvent(event: AgentEvent): void {
        pending = pending
          .then(() => handle.onEvent(event as unknown as Record<string, unknown>))
          .catch(() => undefined);
      },
      async flush(): Promise<void> {
        await pending;
        await handle.flush();
      },
      async finish(response?: AgentResponse, error?: unknown): Promise<void> {
        await pending;
        const errText =
          error === undefined
            ? null
            : error instanceof Error
              ? error.message
              : String(error);
        await handle.close(
          response ? (response as unknown as Record<string, unknown>) : null,
          errText,
        );
      },
    };
  }
}
