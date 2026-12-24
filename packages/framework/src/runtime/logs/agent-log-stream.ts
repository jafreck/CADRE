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

export type AgentLogStatus = 'running' | 'ok' | 'failed' | 'cancelled';

export interface AgentLogMetadata {
  readonly id: string;
  readonly generation?: number;
  readonly stage: string;
  readonly role: string;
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

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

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
      ...(m.taskId !== undefined ? { taskId: m.taskId } : {}),
      ...(m.unitId !== undefined ? { unitId: m.unitId } : {}),
      model: m.model,
      attempt: m.attempt,
      startedAt: m.startedAt,
    };
  }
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

function extractErrorMessage(value: unknown): string | undefined {
  if (typeof value === 'string' && value.length > 0) return value;
  if (isRecord(value) && typeof value['message'] === 'string' && value['message'].length > 0) {
    return value['message'];
  }
  return undefined;
}

type FormatSegment =
  | { readonly kind: 'line'; readonly text: string }
  | { kind: 'message'; messageId?: string; deltaText: string; finalText?: string };

/**
 * Convert raw agent output (Copilot JSONL, Claude JSON envelopes, `[stderr]`
 * lines, malformed JSON lines, or plain text) into clean, human-readable lines
 * for live and historical inspection.
 *
 * Performs `messageId`-aware deduplication so canonical `assistant.message`
 * events supersede earlier `assistant.message_delta` chunks without repeating
 * text.
 */
export function formatAgentOutputStream(raw: string): string {
  if (!raw.trim()) return '';

  const lines = raw.split(/\r?\n/);
  const segments: FormatSegment[] = [];
  const messageSegmentsById = new Map<string, Extract<FormatSegment, { kind: 'message' }>>();
  const toolCallNameById = new Map<string, string>();
  let dshTextSeen = false;

  for (const line of lines) {
    const trimmed = line.trim();
    if (!trimmed) continue;

    if (!trimmed.startsWith('{')) {
      segments.push({ kind: 'line', text: line });
      continue;
    }

    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      segments.push({ kind: 'line', text: line });
      continue;
    }

    if (!isRecord(parsed)) {
      segments.push({ kind: 'line', text: line });
      continue;
    }

    const eventName = typeof parsed['event'] === 'string' ? parsed['event'] : '';
    if (eventName === 'init') continue;
    if (eventName === 'step_update') {
      const update = isRecord(parsed['step_update']) ? parsed['step_update'] : undefined;
      if (!update) continue;
      const stepType = typeof update['step_type'] === 'string' ? update['step_type'] : '';
      const state = typeof update['state'] === 'string' ? update['state'].trim().toUpperCase() : '';
      if (stepType === 'agent_response') {
        const delta = typeof update['text_delta'] === 'string' ? update['text_delta'] : '';
        if (delta) {
          const last = segments.at(-1);
          if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
            last.deltaText += delta;
          } else {
            segments.push({ kind: 'message', deltaText: delta });
          }
        }
      } else if (stepType === 'tool') {
        const toolInfo = isRecord(update['tool_info']) ? update['tool_info'] : undefined;
        const toolName =
          typeof update['tool_name'] === 'string' && update['tool_name'].length > 0
            ? update['tool_name']
            : toolInfo && typeof toolInfo['name'] === 'string' && toolInfo['name'].length > 0
              ? toolInfo['name']
              : 'tool';
        if (state === 'ACTIVE') {
          const detail = summarizeToolArgs(toolInfo?.['parameters']);
          segments.push({
            kind: 'line',
            text: `[tool → ${toolName}]${detail ? ` ${detail}` : ''}`,
          });
        } else if (state === 'DONE' || state === 'ERROR' || state === 'FAILED') {
          const ok = state === 'DONE';
          const errMsg = !ok ? extractErrorMessage(toolInfo?.['output']) : undefined;
          segments.push({
            kind: 'line',
            text: `[tool ${ok ? '✓' : '✕'} ${toolName}]${errMsg ? `: ${errMsg}` : ''}`,
          });
        }
      }
      continue;
    }
    if (eventName === 'result') {
      const res = isRecord(parsed['result']) ? parsed['result'] : parsed;
      const status = typeof res['status'] === 'string' ? res['status'].trim().toLowerCase() : '';
      const ok = !status || ['success', 'ok', 'completed', 'complete'].includes(status);
      if (!ok) {
        const errMsg = extractErrorMessage(res['error']) ?? `status: ${res['status']}`;
        segments.push({ kind: 'line', text: `[error] ${errMsg}` });
      }
      continue;
    }

    const type = typeof parsed['type'] === 'string' ? parsed['type'] : '';
    const data = isRecord(parsed['data']) ? parsed['data'] : parsed;

    if (type === 'assistant.message_delta') {
      const delta =
        typeof data['deltaContent'] === 'string'
          ? data['deltaContent']
          : typeof data['content'] === 'string'
            ? data['content']
            : '';
      if (!delta) continue;

      const messageId =
        typeof data['messageId'] === 'string'
          ? data['messageId']
          : typeof parsed['messageId'] === 'string'
            ? parsed['messageId']
            : undefined;

      if (messageId) {
        let seg = messageSegmentsById.get(messageId);
        if (!seg) {
          seg = { kind: 'message', messageId, deltaText: '' };
          messageSegmentsById.set(messageId, seg);
          segments.push(seg);
        }
        seg.deltaText += delta;
      } else {
        const last = segments.at(-1);
        if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
          last.deltaText += delta;
        } else {
          segments.push({ kind: 'message', deltaText: delta });
        }
      }
      continue;
    }

    if (type === 'assistant.message') {
      const content = typeof data['content'] === 'string' ? data['content'] : '';
      if (!content) continue;

      const messageId =
        typeof data['messageId'] === 'string'
          ? data['messageId']
          : typeof parsed['messageId'] === 'string'
            ? parsed['messageId']
            : undefined;

      if (messageId) {
        const existing = messageSegmentsById.get(messageId);
        if (existing) {
          existing.finalText = content;
        } else {
          const last = segments.at(-1);
          if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
            last.messageId = messageId;
            last.finalText = content;
            messageSegmentsById.set(messageId, last);
          } else {
            const seg: Extract<FormatSegment, { kind: 'message' }> = {
              kind: 'message',
              messageId,
              deltaText: '',
              finalText: content,
            };
            messageSegmentsById.set(messageId, seg);
            segments.push(seg);
          }
        }
      } else {
        const last = segments.at(-1);
        if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
          last.finalText = content;
        } else {
          segments.push({ kind: 'message', deltaText: '', finalText: content });
        }
      }
      continue;
    }

    if (type === 'tool.execution_start') {
      const toolName =
        typeof data['toolName'] === 'string' && data['toolName'].length > 0
          ? data['toolName']
          : 'tool';
      const toolCallId =
        typeof data['toolCallId'] === 'string' && data['toolCallId'].length > 0
          ? data['toolCallId']
          : undefined;
      if (toolCallId) {
        toolCallNameById.set(toolCallId, toolName);
      }
      const detail = summarizeToolArgs(data['arguments']);
      segments.push({
        kind: 'line',
        text: `[tool → ${toolName}]${detail ? ` ${detail}` : ''}`,
      });
      continue;
    }

    if (type === 'tool.execution_complete') {
      const toolCallId =
        typeof data['toolCallId'] === 'string' && data['toolCallId'].length > 0
          ? data['toolCallId']
          : undefined;
      const toolName =
        (typeof data['toolName'] === 'string' && data['toolName'].length > 0
          ? data['toolName']
          : undefined) ??
        (toolCallId ? toolCallNameById.get(toolCallId) : undefined) ??
        'tool';
      const ok = data['success'] !== false;
      const errMsg = !ok ? extractErrorMessage(data['error']) : undefined;
      segments.push({
        kind: 'line',
        text: `[tool ${ok ? '✓' : '✕'} ${toolName}]${errMsg ? `: ${errMsg}` : ''}`,
      });
      continue;
    }

    if (type === 'session.error' || type === 'error') {
      const msg =
        extractErrorMessage(data['message']) ??
        extractErrorMessage(parsed['message']) ??
        extractErrorMessage(data['error']) ??
        extractErrorMessage(parsed['error']) ??
        trimmed;
      segments.push({ kind: 'line', text: `[error] ${msg}` });
      continue;
    }

    if (type === 'result') {
      const resultText =
        typeof parsed['result'] === 'string'
          ? parsed['result']
          : typeof data['result'] === 'string'
            ? data['result']
            : '';
      if (resultText.trim()) {
        segments.push({ kind: 'line', text: resultText });
      } else if (parsed['is_error'] === true) {
        const errMsg = extractErrorMessage(parsed['error']) ?? extractErrorMessage(data['error']);
        if (errMsg) {
          segments.push({ kind: 'line', text: `[error] ${errMsg}` });
        }
      }
      continue;
    }

    if (type === 'text') {
      const text = typeof parsed['text'] === 'string' ? parsed['text'] : '';
      if (text.trim()) {
        dshTextSeen = true;
        segments.push({ kind: 'line', text });
      }
      continue;
    }

    if (type === 'thinking') {
      const text = typeof parsed['text'] === 'string' ? parsed['text'] : '';
      if (text.trim()) segments.push({ kind: 'line', text: `[thinking] ${text}` });
      continue;
    }

    if (type === 'tool_call') {
      const toolName =
        typeof parsed['tool'] === 'string' && parsed['tool'].length > 0 ? parsed['tool'] : 'tool';
      const callId =
        typeof parsed['callId'] === 'string' && parsed['callId'].length > 0
          ? parsed['callId']
          : undefined;
      if (callId) toolCallNameById.set(callId, toolName);
      const detail = summarizeToolArgs(parsed['input']);
      segments.push({
        kind: 'line',
        text: `[tool → ${toolName}]${detail ? ` ${detail}` : ''}`,
      });
      continue;
    }

    if (type === 'tool_result') {
      const callId =
        typeof parsed['callId'] === 'string' && parsed['callId'].length > 0
          ? parsed['callId']
          : undefined;
      const toolName = (callId ? toolCallNameById.get(callId) : undefined) ?? 'tool';
      const ok = parsed['status'] !== 'error';
      const errMsg = !ok
        ? extractErrorMessage(parsed['error']) ?? extractErrorMessage(parsed['result'])
        : undefined;
      segments.push({
        kind: 'line',
        text: `[tool ${ok ? '✓' : '✕'} ${toolName}]${errMsg ? `: ${errMsg}` : ''}`,
      });
      continue;
    }

    if (type === 'final') {
      const text = typeof parsed['text'] === 'string' ? parsed['text'] : '';
      if (text.trim() && !dshTextSeen) segments.push({ kind: 'line', text });
      const reason = isRecord(parsed['reason']) ? parsed['reason'] : undefined;
      if (reason && reason['kind'] !== 'completed') {
        const errMsg = extractErrorMessage(reason['error']);
        segments.push({
          kind: 'line',
          text: `[error] ${errMsg ?? (typeof reason['kind'] === 'string' ? reason['kind'] : 'DSH turn failed')}`,
        });
      }
      continue;
    }

    if (type === 'session' || type === 'status') continue;

    if (typeof parsed['result'] === 'string' && parsed['result'].trim()) {
      segments.push({ kind: 'line', text: parsed['result'] });
    }
  }

  const out: string[] = [];
  for (const seg of segments) {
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
