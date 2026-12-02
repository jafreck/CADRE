import type { TokenUsageDetail } from '../context/types.js';

/** A single JSONL event emitted by `copilot --output-format json`. */
export interface CopilotJsonlEvent {
  type: string;
  data?: Record<string, unknown>;
  id?: string;
  timestamp?: string;
  [key: string]: unknown;
}

/** Normalized tool call observed in a Copilot CLI JSONL event stream. */
export interface CopilotToolCall {
  name: string;
  status: string;
  toolCallId?: string;
}

/** Structured error extracted from a Copilot CLI `error` or `session.error` event. */
export interface CopilotSessionError {
  eventType: string;
  errorType?: string;
  message?: string;
  statusCode?: number;
  data?: Record<string, unknown>;
}

/** Code change summary reported by Copilot CLI. */
export interface CopilotCodeChanges {
  linesAdded: number;
  linesRemoved: number;
  filesModified: string[];
}

/** Summary extracted from the Copilot CLI `result` event (and fallback checkpoint events). */
export interface CopilotResultSummary {
  exitCode: number;
  tokenUsage?: TokenUsageDetail;
  premiumRequests?: number;
  totalApiDurationMs?: number;
  sessionDurationMs?: number;
  codeChanges?: CopilotCodeChanges;
}

/** Full normalized parse result of Copilot CLI `--output-format json` stdout. */
export interface ParsedCopilotJsonl {
  isJsonl: boolean;
  events: CopilotJsonlEvent[];
  /** Deduplicated assistant text content (prefers canonical `assistant.message` over `assistant.message_delta` per `messageId`). */
  textContent: string;
  toolCalls: CopilotToolCall[];
  resultSummary?: CopilotResultSummary;
  errorEvents: CopilotJsonlEvent[];
  sessionErrors: CopilotSessionError[];
  tokenUsage: TokenUsageDetail | null;
  premiumRequests?: number;
  model?: string;
}

/** Parsed result of Copilot CLI `--usage-output-file <path>` JSON. */
export interface ParsedCopilotUsageFile {
  tokenUsage: TokenUsageDetail;
  premiumRequests?: number;
  totalApiDurationMs?: number;
  totalNanoAiu?: number;
  model?: string;
  codeChanges?: CopilotCodeChanges;
}

function readFiniteNumber(record: Record<string, unknown>, keys: readonly string[]): number | undefined {
  for (const key of keys) {
    const value = record[key];
    if (typeof value === 'number' && Number.isFinite(value)) {
      return value;
    }
  }
  return undefined;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function parseCodeChanges(value: unknown): CopilotCodeChanges | undefined {
  if (!isRecord(value)) return undefined;
  const linesAdded = typeof value['linesAdded'] === 'number' ? value['linesAdded'] : 0;
  const linesRemoved = typeof value['linesRemoved'] === 'number' ? value['linesRemoved'] : 0;
  const filesModified = Array.isArray(value['filesModified'])
    ? value['filesModified'].filter((f): f is string => typeof f === 'string')
    : [];
  return { linesAdded, linesRemoved, filesModified };
}

/**
 * Parse the JSON file written by `copilot --usage-output-file <path>`.
 *
 * Aggregates `inputTokens`, `outputTokens`, `cacheReadTokens`, `cacheWriteTokens`,
 * and `reasoningTokens` across all models in `modelMetrics` (falling back to
 * `tokenDetails`), producing a complete normalized `TokenUsageDetail`.
 */
export function parseCopilotUsageFile(
  jsonContent: string,
  fallbackModel?: string,
): ParsedCopilotUsageFile | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(jsonContent);
  } catch {
    return null;
  }

  if (!isRecord(parsed)) return null;

  const currentModel = typeof parsed['currentModel'] === 'string' && parsed['currentModel'].trim().length > 0
    ? parsed['currentModel'].trim()
    : undefined;

  let totalInput = 0;
  let totalOutput = 0;
  let totalCacheRead = 0;
  let totalCacheWrite = 0;
  let totalReasoning = 0;
  let hasMetrics = false;
  let firstMetricModel: string | undefined;

  const modelMetrics = parsed['modelMetrics'];
  if (isRecord(modelMetrics)) {
    for (const [modelName, entry] of Object.entries(modelMetrics)) {
      if (!isRecord(entry) || !isRecord(entry['usage'])) continue;
      const usage = entry['usage'];
      const inp = readFiniteNumber(usage, ['inputTokens', 'input_tokens', 'input']) ?? 0;
      const out = readFiniteNumber(usage, ['outputTokens', 'output_tokens', 'output']) ?? 0;
      const cacheRead = readFiniteNumber(usage, ['cacheReadTokens', 'cache_read_tokens', 'cachedInputTokens', 'cache_read_input_tokens']) ?? 0;
      const cacheWrite = readFiniteNumber(usage, ['cacheWriteTokens', 'cache_write_tokens', 'cache_creation_input_tokens']) ?? 0;
      const reasoning = readFiniteNumber(usage, ['reasoningTokens', 'reasoning_tokens']) ?? 0;
      totalInput += inp;
      totalOutput += out;
      totalCacheRead += cacheRead;
      totalCacheWrite += cacheWrite;
      totalReasoning += reasoning;
      if (!firstMetricModel) firstMetricModel = modelName;
      hasMetrics = true;
    }
  }

  // Fallback to top-level `tokenDetails` if `modelMetrics` was empty/absent
  if (!hasMetrics && isRecord(parsed['tokenDetails'])) {
    const details = parsed['tokenDetails'];
    const readBucket = (key: string): number => {
      const bucket = details[key];
      return isRecord(bucket) && typeof bucket['tokenCount'] === 'number' && Number.isFinite(bucket['tokenCount'])
        ? bucket['tokenCount']
        : 0;
    };
    const freshInput = readBucket('input');
    const cacheRead = readBucket('cache_read');
    const cacheWrite = readBucket('cache_write');
    const output = readBucket('output');
    const reasoning = readBucket('reasoning');
    if (freshInput > 0 || cacheRead > 0 || cacheWrite > 0 || output > 0) {
      totalInput = freshInput + cacheRead + cacheWrite;
      totalOutput = output;
      totalCacheRead = cacheRead;
      totalCacheWrite = cacheWrite;
      totalReasoning = reasoning;
      hasMetrics = true;
    }
  }

  if (!hasMetrics) return null;

  const resolvedModel = currentModel ?? firstMetricModel ?? fallbackModel ?? 'unknown';
  const premiumRequests = readFiniteNumber(parsed, ['totalPremiumRequestCost', 'totalPremiumRequests', 'premiumRequests']);
  const totalApiDurationMs = readFiniteNumber(parsed, ['totalApiDurationMs']);
  const totalNanoAiu = readFiniteNumber(parsed, ['totalNanoAiu']);
  const codeChanges = parseCodeChanges(parsed['codeChanges']);

  const tokenUsage: TokenUsageDetail = {
    input: totalInput,
    output: totalOutput,
    model: resolvedModel,
    ...(totalCacheRead > 0 ? { cachedInput: totalCacheRead } : {}),
    ...(totalCacheWrite > 0 ? { cacheWriteInput: totalCacheWrite } : {}),
    ...(totalReasoning > 0 ? { reasoning: totalReasoning } : {}),
    status: 'complete',
  };

  return {
    tokenUsage,
    ...(premiumRequests !== undefined ? { premiumRequests } : {}),
    ...(totalApiDurationMs !== undefined ? { totalApiDurationMs } : {}),
    ...(totalNanoAiu !== undefined ? { totalNanoAiu } : {}),
    model: resolvedModel,
    ...(codeChanges !== undefined ? { codeChanges } : {}),
  };
}

/**
 * Parse Copilot CLI JSONL output (`--output-format json`).
 *
 * Key guarantees:
 * - Message-ID-aware text reconstruction: if both `assistant.message_delta` and
 *   `assistant.message` are emitted for the same `messageId` (standard in Copilot
 *   CLI 1.0.x), the canonical `assistant.message.data.content` is used once and
 *   never duplicated with its streaming deltas.
 * - Extracts tool calls from both current Copilot CLI events
 *   (`tool.execution_start` / `tool.execution_complete`) and legacy
 *   (`assistant.tool_call` / `assistant.tool_call_result`).
 * - Extracts fallback token usage from `result.usage`, `session.usage_checkpoint`,
 *   and accumulated `assistant.message` `outputTokens` when `--usage-output-file`
 *   is unavailable.
 */
export function parseCopilotJsonl(stdout: string, fallbackModel?: string): ParsedCopilotJsonl {
  const lines = stdout.split(/\r?\n/);
  const events: CopilotJsonlEvent[] = [];
  const toolCalls: CopilotToolCall[] = [];
  const toolCallNameById = new Map<string, string>();
  const errorEvents: CopilotJsonlEvent[] = [];
  const sessionErrors: CopilotSessionError[] = [];

  // Ordered text segments so canonical `assistant.message` replaces deltas for the same `messageId`
  type TextSegment =
    | { kind: 'raw'; text: string }
    | { kind: 'message'; messageId?: string; deltaText: string; finalText?: string };
  const segments: TextSegment[] = [];
  const messageSegmentsById = new Map<string, Extract<TextSegment, { kind: 'message' }>>();

  let accumulatedOutputTokens = 0;
  let observedModel: string | undefined;
  let checkpointInput: number | undefined;
  let checkpointCacheRead: number | undefined;
  let checkpointCacheWrite: number | undefined;
  let checkpointPremiumRequests: number | undefined;
  let resultInput: number | undefined;
  let resultOutput: number | undefined;
  let resultCachedInput: number | undefined;
  let resultCacheWriteInput: number | undefined;
  let premiumRequests: number | undefined;
  let resultSummary: CopilotResultSummary | undefined;

  for (const line of lines) {
    const trimmed = line.trim();
    if (!trimmed) continue;

    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      segments.push({ kind: 'raw', text: line });
      continue;
    }

    if (!isRecord(parsed) || typeof parsed['type'] !== 'string') {
      segments.push({ kind: 'raw', text: line });
      continue;
    }

    const event = parsed as CopilotJsonlEvent;
    events.push(event);
    const data = isRecord(event.data) ? event.data : undefined;

    switch (event.type) {
      case 'session.model_change': {
        if (data && typeof data['newModel'] === 'string' && data['newModel'].trim()) {
          observedModel = data['newModel'].trim();
        }
        break;
      }
      case 'assistant.message_delta': {
        if (!data) break;
        const delta = typeof data['deltaContent'] === 'string' ? data['deltaContent'] : '';
        if (!delta) break;
        const messageId = typeof data['messageId'] === 'string' ? data['messageId'] : undefined;
        if (messageId) {
          let seg = messageSegmentsById.get(messageId);
          if (!seg) {
            seg = { kind: 'message', messageId, deltaText: '' };
            messageSegmentsById.set(messageId, seg);
            segments.push(seg);
          }
          seg.deltaText += delta;
        } else {
          // Anonymous delta — append to last anonymous message segment if any
          const last = segments.at(-1);
          if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
            last.deltaText += delta;
          } else {
            segments.push({ kind: 'message', deltaText: delta });
          }
        }
        break;
      }
      case 'assistant.message': {
        if (!data) break;
        if (typeof data['model'] === 'string' && data['model'].trim()) {
          observedModel = data['model'].trim();
        }
        const outTokens = readFiniteNumber(data, ['outputTokens', 'output_tokens']);
        if (outTokens !== undefined && outTokens > 0) {
          accumulatedOutputTokens += outTokens;
        }
        const content = typeof data['content'] === 'string' ? data['content'] : '';
        const messageId = typeof data['messageId'] === 'string' ? data['messageId'] : undefined;
        if (content.length > 0) {
          if (messageId) {
            const existing = messageSegmentsById.get(messageId);
            if (existing) {
              existing.finalText = content;
            } else {
              // If immediately preceded by anonymous deltas without a messageId, supersede them
              const last = segments.at(-1);
              if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
                last.messageId = messageId;
                last.finalText = content;
                messageSegmentsById.set(messageId, last);
              } else {
                const seg: Extract<TextSegment, { kind: 'message' }> = {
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
            // If immediately preceded by anonymous deltas whose text matches, replace them
            const last = segments.at(-1);
            if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
              last.finalText = content;
            } else {
              segments.push({ kind: 'message', deltaText: '', finalText: content });
            }
          }
        }
        break;
      }
      case 'tool.execution_start': {
        if (!data) break;
        const toolName = typeof data['toolName'] === 'string' ? data['toolName'] : undefined;
        const toolCallId = typeof data['toolCallId'] === 'string' ? data['toolCallId'] : undefined;
        if (toolName) {
          if (toolCallId) toolCallNameById.set(toolCallId, toolName);
          toolCalls.push({ name: toolName, status: 'called', ...(toolCallId ? { toolCallId } : {}) });
        }
        break;
      }
      case 'tool.execution_complete': {
        if (!data) break;
        const toolCallId = typeof data['toolCallId'] === 'string' ? data['toolCallId'] : undefined;
        const toolName = (typeof data['toolName'] === 'string' ? data['toolName'] : undefined)
          ?? (toolCallId ? toolCallNameById.get(toolCallId) : undefined);
        const status = data['success'] === false
          ? 'failed'
          : (typeof data['status'] === 'string' ? data['status'] : 'completed');
        if (toolName) {
          toolCalls.push({ name: toolName, status, ...(toolCallId ? { toolCallId } : {}) });
        }
        break;
      }
      case 'assistant.tool_call': {
        if (data && typeof data['toolName'] === 'string') {
          toolCalls.push({ name: data['toolName'], status: 'called' });
        }
        break;
      }
      case 'assistant.tool_call_result': {
        if (data && typeof data['toolName'] === 'string') {
          const status = typeof data['status'] === 'string' ? data['status'] : 'completed';
          toolCalls.push({ name: data['toolName'], status });
        }
        break;
      }
      case 'session.usage_checkpoint': {
        if (!data) break;
        const cpPrem = readFiniteNumber(data, ['totalPremiumRequests', 'totalPremiumRequestCost']);
        if (cpPrem !== undefined) checkpointPremiumRequests = cpPrem;
        const breakStates = data['promptCacheBreakState'];
        if (Array.isArray(breakStates)) {
          let sumPrompt = 0;
          let sumCacheRead = 0;
          let sumCacheWrite = 0;
          let foundAny = false;
          for (const state of breakStates) {
            if (!isRecord(state) || !isRecord(state['models'])) continue;
            for (const [mName, mVal] of Object.entries(state['models'])) {
              if (!isRecord(mVal)) continue;
              const pTokens = readFiniteNumber(mVal, ['prompt_tokens', 'promptTokens', 'input_tokens', 'inputTokens']);
              const cRead = readFiniteNumber(mVal, ['cache_read', 'cacheReadTokens']);
              const cWrite = readFiniteNumber(mVal, ['cache_write', 'cacheWriteTokens']);
              if (pTokens !== undefined) {
                sumPrompt += pTokens;
                foundAny = true;
              }
              if (cRead !== undefined) sumCacheRead += cRead;
              if (cWrite !== undefined) sumCacheWrite += cWrite;
              if (!observedModel && mName) observedModel = mName;
            }
          }
          if (foundAny) {
            checkpointInput = sumPrompt;
            checkpointCacheRead = sumCacheRead;
            checkpointCacheWrite = sumCacheWrite;
          }
        }
        break;
      }
      case 'result': {
        const usageSource =
          (isRecord(data?.['usage']) ? (data['usage'] as Record<string, unknown>) : undefined) ??
          (isRecord(event['usage']) ? (event['usage'] as Record<string, unknown>) : undefined);

        const exitCode = typeof data?.['exitCode'] === 'number'
          ? data['exitCode']
          : (typeof event['exitCode'] === 'number' ? event['exitCode'] : -1);

        let totalApiDurationMs: number | undefined;
        let sessionDurationMs: number | undefined;
        let codeChanges: CopilotCodeChanges | undefined;

        if (usageSource) {
          const prem = readFiniteNumber(usageSource, ['premiumRequests', 'premium_requests']);
          if (prem !== undefined) premiumRequests = prem;
          totalApiDurationMs = readFiniteNumber(usageSource, ['totalApiDurationMs']);
          sessionDurationMs = readFiniteNumber(usageSource, ['sessionDurationMs']);
          codeChanges = parseCodeChanges(usageSource['codeChanges']);

          const inp = readFiniteNumber(usageSource, ['input', 'inputTokens', 'input_tokens', 'promptTokens', 'prompt_tokens', 'tokensIn', 'tokens_in']);
          const out = readFiniteNumber(usageSource, ['output', 'outputTokens', 'output_tokens', 'completionTokens', 'completion_tokens', 'tokensOut', 'tokens_out']);
          const cached = readFiniteNumber(usageSource, ['cachedInput', 'cachedInputTokens', 'cached_input_tokens', 'cacheReadTokens', 'cache_read_input_tokens', 'tokensCached', 'tokens_cached']);
          const cacheWrite = readFiniteNumber(usageSource, ['cacheWriteInput', 'cacheWriteTokens', 'cache_write_tokens', 'cache_creation_input_tokens']);
          if (inp !== undefined) resultInput = inp;
          if (out !== undefined) resultOutput = out;
          if (cached !== undefined) resultCachedInput = cached;
          if (cacheWrite !== undefined) resultCacheWriteInput = cacheWrite;
        }

        resultSummary = {
          exitCode,
          ...(premiumRequests !== undefined ? { premiumRequests } : {}),
          ...(totalApiDurationMs !== undefined ? { totalApiDurationMs } : {}),
          ...(sessionDurationMs !== undefined ? { sessionDurationMs } : {}),
          ...(codeChanges !== undefined ? { codeChanges } : {}),
        };
        break;
      }
      case 'error':
      case 'session.error': {
        errorEvents.push(event);
        const errData = data ?? (event as Record<string, unknown>);
        const errorType =
          typeof errData['errorType'] === 'string'
            ? errData['errorType']
            : typeof errData['error_type'] === 'string'
              ? errData['error_type']
              : typeof errData['code'] === 'string'
                ? errData['code']
                : undefined;
        const message =
          typeof errData['message'] === 'string'
            ? errData['message']
            : typeof errData['error'] === 'string'
              ? errData['error']
              : undefined;
        const statusCode = readFiniteNumber(errData, ['statusCode', 'status_code', 'status']);
        sessionErrors.push({
          eventType: event.type,
          ...(errorType !== undefined ? { errorType } : {}),
          ...(message !== undefined ? { message } : {}),
          ...(statusCode !== undefined ? { statusCode } : {}),
          data: errData,
        });
        break;
      }
    }
  }

  if (events.length === 0) {
    return {
      isJsonl: false,
      events: [],
      textContent: stdout,
      toolCalls: [],
      errorEvents: [],
      sessionErrors: [],
      tokenUsage: null,
    };
  }

  const resolvedModel = observedModel ?? fallbackModel ?? 'unknown';
  const resolvedPremiumRequests = premiumRequests ?? checkpointPremiumRequests;

  let tokenUsage: TokenUsageDetail | null = null;
  if (resultInput !== undefined || resultOutput !== undefined) {
    tokenUsage = {
      input: resultInput ?? 0,
      output: resultOutput ?? accumulatedOutputTokens,
      model: resolvedModel,
      ...(resultCachedInput !== undefined ? { cachedInput: resultCachedInput } : {}),
      ...(resultCacheWriteInput !== undefined ? { cacheWriteInput: resultCacheWriteInput } : {}),
      status: 'complete',
    };
  } else if (checkpointInput !== undefined || accumulatedOutputTokens > 0) {
    // Note: session.usage_checkpoint only reports the final model call's prompt_tokens;
    // multi-turn runs need --usage-output-file for complete cumulative input totals.
    tokenUsage = {
      input: checkpointInput ?? 0,
      output: accumulatedOutputTokens,
      model: resolvedModel,
      ...(checkpointCacheRead !== undefined && checkpointCacheRead > 0 ? { cachedInput: checkpointCacheRead } : {}),
      ...(checkpointCacheWrite !== undefined && checkpointCacheWrite > 0 ? { cacheWriteInput: checkpointCacheWrite } : {}),
      status: 'partial',
    };
  }

  if (resultSummary) {
    if (tokenUsage) resultSummary.tokenUsage = tokenUsage;
    if (resolvedPremiumRequests !== undefined && resultSummary.premiumRequests === undefined) {
      resultSummary.premiumRequests = resolvedPremiumRequests;
    }
  }

  const contentParts: string[] = [];
  for (const seg of segments) {
    if (seg.kind === 'raw') {
      contentParts.push(seg.text);
    } else {
      const text = seg.finalText !== undefined ? seg.finalText : seg.deltaText;
      if (text.length > 0) contentParts.push(text);
    }
  }

  return {
    isJsonl: true,
    events,
    textContent: contentParts.join('\n'),
    toolCalls,
    ...(resultSummary ? { resultSummary } : {}),
    errorEvents,
    sessionErrors,
    tokenUsage,
    ...(resolvedPremiumRequests !== undefined ? { premiumRequests: resolvedPremiumRequests } : {}),
    model: resolvedModel,
  };
}
