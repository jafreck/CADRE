/**
 * Migration-agnostic live and historical agent log streaming utilities.
 *
 * Persists live stdout/stderr chunks to `<logDir>/<safeId>.log`, tracks
 * running-to-completed invocation metadata in `<logDir>/<safeId>.meta.json`
 * via atomic writes, and formats Copilot JSONL, Claude JSON envelopes,
 * DeepSeek Harness JSONL, `[stderr]` lines, and plain-text agent output streams.
 */

import { appendFile, open, readdir } from 'node:fs/promises';
import { basename, join } from 'node:path';
import { atomicWriteJSON, ensureDir, exists, readJSON } from '../../util/fs.js';
import { isRecord } from '../../internal/guards.js';
import type { AgentOutputEventFormatter } from '../backend/contract.js';
import { getAgentBackendDescriptor, listAgentBackendDescriptors } from '../backend/factory.js';
import { createAgentOutputFormatContext, formatAgentOutputEvent } from '../backend/log-formatter.js';

export type AgentLogStatus = 'running' | 'ok' | 'failed' | 'cancelled';

export interface AgentLogMetadata {
  readonly id: string;
  readonly generation?: number;
  readonly stage: string;
  readonly role: string;
  readonly backend?: string;
  readonly taskId?: string;
  readonly unitId?: string;
  readonly model: string;
  readonly attempt: number;
  readonly status: AgentLogStatus;
  readonly startedAt: string;
  readonly completedAt?: string;
  readonly durationMs?: number;
  readonly inputTokens?: number;
  readonly cachedTokens?: number;
  readonly outputTokens?: number;
  readonly costUsd?: number;
  readonly error?: string;
  readonly logFile: string;
}

export interface AgentLogStreamStartInput {
  readonly logDir: string;
  readonly invocationId: string;
  readonly meta: Omit<AgentLogMetadata, 'id' | 'status' | 'logFile'>;
}

export interface AgentLogStreamCompleteInput {
  readonly status: Exclude<AgentLogStatus, 'running'>;
  readonly completedAt?: string;
  readonly durationMs?: number;
  readonly inputTokens?: number;
  readonly cachedTokens?: number;
  readonly outputTokens?: number;
  readonly costUsd?: number;
  readonly error?: string;
  readonly fallbackStdout?: string;
  readonly fallbackStderr?: string;
}

export interface AgentLogMetaEntry {
  readonly meta: AgentLogMetadata;
  readonly logPath: string;
}

export interface AgentLogTailResult {
  readonly raw: string;
  readonly formatted: string;
  readonly truncated: boolean;
}

export const DEFAULT_AGENT_LOG_TAIL_CHARS = 64_000;

const VALID_STATUSES: ReadonlySet<string> = new Set<AgentLogStatus>([
  'running',
  'ok',
  'failed',
  'cancelled',
]);

function sanitizeInvocationId(invocationId: string): string {
  const sanitized = invocationId.replace(/[^A-Za-z0-9._-]+/g, '_').replace(/^\.+/, '');
  return sanitized.length > 0 ? sanitized : 'invocation';
}

function prefixStderrChunk(
  chunk: string,
  atLineStart: boolean,
): { readonly text: string; readonly nextAtLineStart: boolean } {
  let text = '';
  let lineStart = atLineStart;
  let i = 0;

  while (i < chunk.length) {
    if (lineStart) {
      text += '[stderr] ';
      lineStart = false;
    }
    const nl = chunk.indexOf('\n', i);
    if (nl === -1) {
      text += chunk.slice(i);
      break;
    }
    text += chunk.slice(i, nl + 1);
    lineStart = true;
    i = nl + 1;
  }

  return { text, nextAtLineStart: lineStart };
}

/**
 * Serialized, best-effort writer for live agent `.log` chunks and atomic
 * `.meta.json` lifecycle metadata.
 *
 * All filesystem operations are serialized through a single internal promise
 * chain and swallow I/O errors so logging issues never disrupt agent runs.
 */
export class AgentLogStreamWriter {
  readonly logFilename: string;
  readonly logPath: string;
  readonly metaPath: string;

  private readonly logDir: string;
  private readonly invocationId: string;
  private readonly initialMeta: Omit<AgentLogMetadata, 'id' | 'status' | 'logFile'>;
  private logChain: Promise<void> = Promise.resolve();
  private streamedChunkCount = 0;
  private dirEnsured = false;
  private lastStream?: 'stdout' | 'stderr';
  private atLineStart = true;

  constructor(input: AgentLogStreamStartInput) {
    this.logDir = input.logDir;
    this.invocationId = input.invocationId;
    this.initialMeta = input.meta;

    const safeId = sanitizeInvocationId(input.invocationId);
    this.logFilename = `${safeId}.log`;
    this.logPath = join(input.logDir, this.logFilename);
    this.metaPath = join(input.logDir, `${safeId}.meta.json`);
  }

  /**
   * Create `logDir` and atomically write `<safeId>.meta.json` with `status: 'running'`.
   * Best-effort: never rejects.
   */
  start(): Promise<void> {
    const runningMeta: AgentLogMetadata = {
      ...this.buildBaseMeta(),
      status: 'running',
      logFile: this.logFilename,
    };

    this.logChain = this.logChain
      .then(async () => {
        await ensureDir(this.logDir);
        this.dirEnsured = true;
        await atomicWriteJSON(this.metaPath, runningMeta);
      })
      .catch(() => undefined);

    return this.logChain;
  }

  /**
   * Enqueue a live stdout or stderr chunk onto the serialized append chain.
   * Stderr lines are prefixed with `[stderr] `. Empty chunks are ignored.
   */
  append(chunk: string, stream: 'stdout' | 'stderr'): void {
    if (!chunk) return;
    this.streamedChunkCount += 1;

    const needsSeparator =
      this.lastStream !== undefined && this.lastStream !== stream && !this.atLineStart;

    let text: string;
    if (stream === 'stderr') {
      const prefixed = prefixStderrChunk(chunk, needsSeparator || this.atLineStart);
      text = needsSeparator ? `\n${prefixed.text}` : prefixed.text;
    } else {
      text = needsSeparator ? `\n${chunk}` : chunk;
    }
    this.lastStream = stream;
    this.atLineStart = text.endsWith('\n');

    this.logChain = this.logChain
      .then(async () => {
        if (!this.dirEnsured) {
          await ensureDir(this.logDir);
          this.dirEnsured = true;
        }
        await appendFile(this.logPath, text, 'utf-8');
      })
      .catch(() => undefined);
  }

  /**
   * Number of non-empty chunks appended so far.
   */
  getChunkCount(): number {
    return this.streamedChunkCount;
  }

  /**
   * Wait for all previously queued log operations to settle.
   */
  flush(): Promise<void> {
    return this.logChain;
  }

  /**
   * Flush pending log appends (writing optional fallback output if zero chunks
   * were streamed) and atomically update `<safeId>.meta.json` with final fields.
   * Best-effort: never rejects.
   */
  async complete(finalFields: AgentLogStreamCompleteInput): Promise<void> {
    if (this.streamedChunkCount === 0) {
      if (finalFields.fallbackStdout) {
        this.append(finalFields.fallbackStdout, 'stdout');
      }
      if (finalFields.fallbackStderr) {
        this.append(finalFields.fallbackStderr, 'stderr');
      }
    }

    const completedAt = finalFields.completedAt ?? this.initialMeta.completedAt;
    const durationMs = finalFields.durationMs ?? this.initialMeta.durationMs;
    const inputTokens = finalFields.inputTokens ?? this.initialMeta.inputTokens;
    const cachedTokens = finalFields.cachedTokens ?? this.initialMeta.cachedTokens;
    const outputTokens = finalFields.outputTokens ?? this.initialMeta.outputTokens;
    const costUsd = finalFields.costUsd ?? this.initialMeta.costUsd;
    const error = finalFields.error ?? this.initialMeta.error;

    const finalMeta: AgentLogMetadata = {
      ...this.buildBaseMeta(),
      status: finalFields.status,
      ...(completedAt !== undefined ? { completedAt } : {}),
      ...(durationMs !== undefined ? { durationMs } : {}),
      ...(inputTokens !== undefined ? { inputTokens } : {}),
      ...(cachedTokens !== undefined ? { cachedTokens } : {}),
      ...(outputTokens !== undefined ? { outputTokens } : {}),
      ...(costUsd !== undefined ? { costUsd } : {}),
      ...(error !== undefined ? { error } : {}),
      logFile: this.logFilename,
    };

    this.logChain = this.logChain
      .then(async () => {
        if (!this.dirEnsured) {
          await ensureDir(this.logDir);
          this.dirEnsured = true;
        }
        await atomicWriteJSON(this.metaPath, finalMeta);
      })
      .catch(() => undefined);

    await this.logChain;
  }

  private buildBaseMeta(): Omit<AgentLogMetadata, 'status' | 'logFile'> {
    const m = this.initialMeta;
    return {
      id: this.invocationId,
      ...(m.generation !== undefined ? { generation: m.generation } : {}),
      stage: m.stage,
      role: m.role,
      ...(m.backend !== undefined ? { backend: m.backend } : {}),
      ...(m.taskId !== undefined ? { taskId: m.taskId } : {}),
      ...(m.unitId !== undefined ? { unitId: m.unitId } : {}),
      model: m.model,
      attempt: m.attempt,
      startedAt: m.startedAt,
    };
  }
}

/**
 * Convert raw agent output (structured backend JSON/JSONL streams, `[stderr]`
 * lines, malformed JSON lines, or plain text) into clean, human-readable lines
 * for live and historical inspection.
 *
 * Delegates backend-specific event schemas to each registered backend's
 * `descriptor.formatOutputEvent` formatter.
 */
export function formatAgentOutputStream(raw: string, backendName?: string): string {
  if (!raw.trim()) return '';

  const formatters: AgentOutputEventFormatter[] = [];
  const trimmedBackend = backendName?.trim();
  const preferred = trimmedBackend ? getAgentBackendDescriptor(trimmedBackend) : undefined;
  if (preferred?.formatOutputEvent) {
    formatters.push(preferred.formatOutputEvent);
  }
  for (const descriptor of listAgentBackendDescriptors()) {
    if (descriptor.formatOutputEvent && descriptor.formatOutputEvent !== preferred?.formatOutputEvent) {
      formatters.push(descriptor.formatOutputEvent);
    }
  }

  const context = createAgentOutputFormatContext();
  for (const line of raw.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed) continue;

    if (!trimmed.startsWith('{')) {
      context.segments.push({ kind: 'line', text: line });
      continue;
    }

    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      context.segments.push({ kind: 'line', text: line });
      continue;
    }

    if (!isRecord(parsed)) {
      context.segments.push({ kind: 'line', text: line });
      continue;
    }

    formatAgentOutputEvent(parsed, trimmed, context, formatters);
  }

  const out: string[] = [];
  for (const seg of context.segments) {
    if (seg.kind === 'line') {
      out.push(seg.text);
    } else {
      const text = seg.finalText ?? seg.deltaText;
      if (text.trim()) {
        out.push(text);
      }
    }
  }

  return out.join('\n');
}

function isAgentLogMetadata(value: unknown): value is AgentLogMetadata {
  if (!isRecord(value)) return false;
  return (
    typeof value['id'] === 'string' &&
    value['id'].length > 0 &&
    typeof value['stage'] === 'string' &&
    typeof value['role'] === 'string' &&
    typeof value['model'] === 'string' &&
    typeof value['attempt'] === 'number' &&
    typeof value['status'] === 'string' &&
    VALID_STATUSES.has(value['status']) &&
    typeof value['startedAt'] === 'string' &&
    typeof value['logFile'] === 'string' &&
    value['logFile'].length > 0
  );
}

/**
 * Load all valid `.meta.json` files from `logDir`, ignoring corrupt or partial
 * entries. Results are sorted chronologically by `startedAt`, then by `id`.
 */
export async function readAgentLogMetaFiles(
  logDir: string,
): Promise<readonly AgentLogMetaEntry[]> {
  if (!(await exists(logDir))) return [];

  let names: string[];
  try {
    names = await readdir(logDir);
  } catch {
    return [];
  }

  const results: AgentLogMetaEntry[] = [];
  for (const name of names) {
    if (!name.endsWith('.meta.json')) continue;
    try {
      const parsed = await readJSON<unknown>(join(logDir, name));
      if (!isAgentLogMetadata(parsed)) continue;
      results.push({
        meta: parsed,
        logPath: join(logDir, basename(parsed.logFile)),
      });
    } catch {
      // Ignore unreadable or partially written metadata files
    }
  }

  results.sort(
    (a, b) =>
      a.meta.startedAt.localeCompare(b.meta.startedAt) ||
      a.meta.id.localeCompare(b.meta.id),
  );
  return results;
}

/**
 * Read the trailing characters of an agent log file and return both the raw
 * tail and its formatted representation.
 *
 * Returns an empty result if the log file does not exist or cannot be read.
 */
export async function readAgentLogTail(
  logPath: string,
  maxChars: number = DEFAULT_AGENT_LOG_TAIL_CHARS,
): Promise<AgentLogTailResult> {
  const limit = Number.isFinite(maxChars)
    ? Math.max(0, Math.floor(maxChars))
    : DEFAULT_AGENT_LOG_TAIL_CHARS;

  let handle: Awaited<ReturnType<typeof open>> | undefined;
  try {
    handle = await open(logPath, 'r');
    const fileStat = await handle.stat();
    const fileSize = fileStat.size;

    if (fileSize === 0) {
      return { raw: '', formatted: '', truncated: false };
    }

    if (limit === 0) {
      return { raw: '', formatted: '', truncated: true };
    }

    // At most 4 UTF-8 bytes per character; read only the tail window from disk.
    const maxBytes = limit * 4;
    const readOffset = fileSize > maxBytes ? fileSize - maxBytes : 0;
    const bytesToRead = fileSize - readOffset;
    const buf = Buffer.allocUnsafe(bytesToRead);

    let totalRead = 0;
    while (totalRead < bytesToRead) {
      const { bytesRead } = await handle.read(buf, totalRead, bytesToRead - totalRead, readOffset + totalRead);
      if (bytesRead === 0) break;
      totalRead += bytesRead;
    }

    let startIdx = 0;
    if (readOffset > 0) {
      // Skip up to 3 leading UTF-8 continuation bytes (10xxxxxx) if we started mid-codepoint.
      while (startIdx < totalRead && startIdx < 3 && (buf[startIdx]! & 0xc0) === 0x80) {
        startIdx += 1;
      }
    }

    const decoded = buf.subarray(startIdx, totalRead).toString('utf-8');
    const slicedFromEnd = decoded.length > limit;
    let raw = slicedFromEnd ? decoded.slice(-limit) : decoded;
    if (raw.length > 0 && raw.charCodeAt(0) >= 0xdc00 && raw.charCodeAt(0) <= 0xdfff) {
      raw = raw.slice(1);
    }
    const truncated = readOffset > 0 || slicedFromEnd;

    return {
      raw,
      formatted: formatAgentOutputStream(raw),
      truncated,
    };
  } catch {
    return { raw: '', formatted: '', truncated: false };
  } finally {
    await handle?.close().catch(() => undefined);
  }
}
