/**
 * Generic agent log formatting and file-backed live log sink driven by
 * the unified `AgentEvent` stream.
 *
 * @module agent/log-sink
 */

import { randomUUID } from 'node:crypto';
import { appendFile, mkdir, rename, unlink, writeFile } from 'node:fs/promises';
import { dirname, join } from 'node:path';
import { isRecord } from '../internal/guards.js';
import type { AgentEvent, AgentRequest, AgentResponse, AgentRunStatus } from './types.js';

export interface AgentLogHandle {
  onEvent(event: AgentEvent): void;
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
}

function summarizeToolArgs(args: unknown): string {
  if (!isRecord(args)) return '';
  for (const key of ['path', 'file_path', 'filePath', 'command', 'pattern', 'description', 'query', 'url']) {
    const val = args[key];
    if (typeof val === 'string' && val.length > 0) {
      const normalized = val.replace(/\s+/g, ' ').trim();
      if (normalized.length > 0) {
        return normalized.length > 100 ? `${normalized.slice(0, 99)}…` : normalized;
      }
    }
  }
  return '';
}

/** Format one normalized `AgentEvent` into a human-readable log line (or `null` if non-display). */
export function formatAgentEvent(event: AgentEvent): string | null {
  switch (event.type) {
    case 'text':
      return event.text || null;
    case 'thinking':
      return event.text.trim() ? `[thinking] ${event.text}\n` : null;
    case 'tool_start': {
      const detail = summarizeToolArgs(event.args);
      return `[tool → ${event.name}]${detail ? ` ${detail}` : ''}\n`;
    }
    case 'tool_end':
      return `[tool ${event.ok ? '✓' : '✕'} ${event.name}]${event.error ? `: ${event.error}` : ''}\n`;
    case 'error':
      return `[error] ${event.message}\n`;
    case 'raw':
      return event.stream === 'stderr' ? `[stderr] ${event.text}` : event.text;
    case 'usage':
      return null;
  }
}

function sanitizeId(id: string): string {
  const safe = id.replace(/[^A-Za-z0-9._-]+/g, '_').replace(/^\.+/, '');
  return safe.length > 0 ? safe : 'invocation';
}

async function atomicWriteJson(filePath: string, data: unknown): Promise<void> {
  await mkdir(dirname(filePath), { recursive: true });
  const tmp = join(dirname(filePath), `.tmp-${randomUUID()}`);
  try {
    await writeFile(tmp, `${JSON.stringify(data, null, 2)}\n`, 'utf-8');
    await rename(tmp, filePath);
  } catch (err) {
    await unlink(tmp).catch(() => undefined);
    throw err;
  }
}

/**
 * Best-effort file log sink writing `<id>.log` (formatted live `AgentEvent`s)
 * and atomic `<id>.meta.json` lifecycle summaries. Never throws on I/O failures.
 */
export class FileAgentLogSink implements AgentLogSink {
  constructor(private readonly logDir: string) {}

  async start(invocationId: string, adapter: string, request: AgentRequest): Promise<AgentLogHandle> {
    const safeId = sanitizeId(invocationId);
    const logFile = `${safeId}.log`;
    const logPath = join(this.logDir, logFile);
    const metaPath = join(this.logDir, `${safeId}.meta.json`);
    const startedAt = new Date().toISOString();
    const baseMeta = {
      id: invocationId,
      adapter,
      ...(request.model ? { model: request.model } : {}),
      startedAt,
      ...(request.tags ? { tags: request.tags } : {}),
      logFile,
    };

    let chain: Promise<void> = mkdir(this.logDir, { recursive: true })
      .then(() => Promise.all([
        writeFile(logPath, '', { encoding: 'utf-8', flag: 'a' }),
        atomicWriteJson(metaPath, { ...baseMeta, status: 'running' } satisfies AgentLogMetadata),
      ]))
      .then(() => undefined)
      .catch(() => undefined);

    await chain;

    return {
      onEvent: (event: AgentEvent): void => {
        const line = formatAgentEvent(event);
        if (!line) return;
        chain = chain
          .then(() => appendFile(logPath, line, 'utf-8'))
          .catch(() => undefined);
      },
      finish: async (response?: AgentResponse, error?: unknown): Promise<void> => {
        const meta: AgentLogMetadata = {
          ...baseMeta,
          ...(response?.model ? { model: response.model } : {}),
          status: response ? response.status : 'failed',
          completedAt: new Date().toISOString(),
          ...(response ? { durationMs: response.durationMs } : {}),
          ...(response?.usage
            ? {
                inputTokens: response.usage.input,
                outputTokens: response.usage.output,
                ...(response.usage.cachedInput !== undefined ? { cachedTokens: response.usage.cachedInput } : {}),
              }
            : {}),
          ...(response?.costUsd !== undefined ? { costUsd: response.costUsd } : {}),
          ...(response?.error
            ? { error: response.error.message }
            : error !== undefined
              ? { error: error instanceof Error ? error.message : String(error) }
              : {}),
        };
        chain = chain
          .then(() => atomicWriteJson(metaPath, meta))
          .catch(() => undefined);
        await chain;
      },
    };
  }
}
