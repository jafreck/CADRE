import type { AgentTerminal, TokenUsageDetail } from '../context/types.js';

/** One newline-delimited event emitted by `agy -p ... --output-format stream-json`. */
export interface AntigravityStreamEvent {
  event?: string;
  type?: string;
  [key: string]: unknown;
}

/** Normalized tool call assembled from Antigravity `step_update` tool events. */
export interface AntigravityToolCall {
  name: string;
  status: string;
  toolCallId?: string;
}

/** Parsed result of an Antigravity CLI `--output-format json` stdout envelope. */
export interface ParsedAntigravityJsonEnvelope {
  terminal: AgentTerminal;
  conversationId?: string;
  status?: string;
  finishedReason?: string;
  /** Extracted assistant response text from `response`, when present. */
  response?: string;
  durationSeconds?: number;
  numTurns?: number;
  structuredOutput?: unknown;
  providerCostUsd?: number;
  /** True when the envelope signals a non-success status or error. */
  isError: boolean;
  /** Error message extracted from the envelope when `isError` is true. */
  errorMessage?: string;
  /** Structured token usage parsed from `usage` / `stats`, or null when absent. */
  tokenUsage: TokenUsageDetail | null;
  /** Resolved model identifier. */
  model?: string;
}

/** Full normalized parse result of an Antigravity CLI `--output-format stream-json` stream. */
export interface ParsedAntigravityStreamJson {
  /** True when stdout contained at least one recognized Antigravity stream-json event. */
  isStreamJson: boolean;
  terminal: AgentTerminal;
  /**
   * Extracted assistant text content. On successful multi-step `agent_response` streams where
   * `result.response` is omitted or concatenates all non-empty steps, contains only the final
   * non-empty `agent_response` step; otherwise preserves `result.response` or streamed order.
   */
  textContent: string;
  conversationId?: string;
  observedModel?: string;
  permissionMode?: string;
  providerCostUsd?: number;
  events: AntigravityStreamEvent[];
  toolCalls: AntigravityToolCall[];
  errorEvents: string[];
  tokenUsage: TokenUsageDetail | null;
  errorMessage?: string;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function readCount(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : undefined;
}

/**
 * Parse Antigravity CLI usage counters into CADRE's inclusive `TokenUsageDetail`.
 *
 * Verified against `agy 1.6.3`:
 * - `input_tokens` is uncached (`freshInput`).
 * - `cache_read_tokens` is reported separately and excluded from both `input_tokens`
 *   and `total_tokens` (`total_tokens === input_tokens + output_tokens`).
 * - `thinking_tokens` is already included in `output_tokens`.
 *
 * CADRE's `TokenUsageDetail.input` is inclusive (`freshInput + cachedInput`).
 */
function parseAntigravityUsage(value: unknown, fallbackModel?: string): {
  tokenUsage: TokenUsageDetail | null;
  costUsd?: number;
} {
  if (!isRecord(value)) return { tokenUsage: null };

  const inputRaw = readCount(value['input_tokens'] ?? value['inputTokens']);
  const outputRaw = readCount(value['output_tokens'] ?? value['outputTokens']);
  if (inputRaw === undefined && outputRaw === undefined) {
    const costOnly = readCount(value['total_cost_usd'] ?? value['totalCostUsd']);
    return { tokenUsage: null, ...(costOnly !== undefined ? { costUsd: costOnly } : {}) };
  }

  const thinkingRaw = readCount(value['thinking_tokens'] ?? value['thinkingTokens'] ?? value['reasoning_tokens']);
  const cacheReadRaw = readCount(value['cache_read_tokens'] ?? value['cacheReadTokens'] ?? value['cached_input_tokens']);
  const totalRaw = readCount(value['total_tokens'] ?? value['totalTokens']);
  const costUsd = readCount(value['total_cost_usd'] ?? value['totalCostUsd']);

  const reportedInput = inputRaw ?? 0;
  const output = outputRaw ?? 0;
  const cacheRead = cacheReadRaw ?? 0;

  // Guard against future/alternate shapes where `input_tokens` already includes `cache_read_tokens`.
  const inputAlreadyIncludesCache =
    cacheReadRaw !== undefined
    && cacheRead > 0
    && cacheRead <= reportedInput
    && totalRaw !== undefined
    && totalRaw === reportedInput + output
    && reportedInput === totalRaw - output
    && value['input_includes_cache'] === true;

  const input = inputAlreadyIncludesCache ? reportedInput : reportedInput + cacheRead;
  const freshInput = inputAlreadyIncludesCache ? reportedInput - cacheRead : reportedInput;

  const tokenUsage: TokenUsageDetail = {
    input,
    output,
    model: fallbackModel?.trim() || 'unknown',
    status: inputRaw !== undefined && outputRaw !== undefined ? 'complete' : 'partial',
    ...(cacheReadRaw !== undefined ? { freshInput, cachedInput: Math.min(input, cacheRead) } : {}),
    ...(thinkingRaw !== undefined ? { reasoning: thinkingRaw } : {}),
  };

  return {
    tokenUsage,
    ...(costUsd !== undefined ? { costUsd } : {}),
  };
}

function isSuccessStatus(status: string | undefined): boolean {
  if (!status) return false;
  const normalized = status.trim().toLowerCase();
  return normalized === 'success' || normalized === 'ok' || normalized === 'completed' || normalized === 'complete';
}

function extractEnvelopeError(record: Record<string, unknown>): string | undefined {
  const err = record['error'];
  if (typeof err === 'string' && err.trim()) return err.trim();
  if (isRecord(err) && typeof err['message'] === 'string' && err['message'].trim()) {
    return err['message'].trim();
  }
  const message = record['message'];
  if (typeof message === 'string' && message.trim()) return message.trim();
  return undefined;
}

/**
 * Parse a single Antigravity CLI (`agy -p ... --output-format json`) envelope.
 *
 * Verified `agy 1.6.3` shape:
 * `{ conversation_id, status, response, duration_seconds, num_turns, usage, error?, finished_reason? }`
 */
export function parseAntigravityJsonEnvelope(
  stdout: string,
  fallbackModel?: string,
): ParsedAntigravityJsonEnvelope | null {
  const trimmed = stdout.trim();
  if (!trimmed) return null;

  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return null;
  }

  if (!isRecord(parsed)) return null;

  const hasEnvelopeField =
    'conversation_id' in parsed
    || 'response' in parsed
    || 'structured_output' in parsed
    || 'num_turns' in parsed
    || 'duration_seconds' in parsed
    || 'finished_reason' in parsed
    || ('status' in parsed && ('usage' in parsed || 'stats' in parsed || 'error' in parsed));
  if (!hasEnvelopeField) return null;

  const conversationId = typeof parsed['conversation_id'] === 'string'
    ? parsed['conversation_id']
    : undefined;
  const status = typeof parsed['status'] === 'string' ? parsed['status'] : undefined;
  const finishedReason = typeof parsed['finished_reason'] === 'string' ? parsed['finished_reason'] : undefined;
  const response = typeof parsed['response'] === 'string' ? parsed['response'] : undefined;
  const durationSeconds = readCount(parsed['duration_seconds']);
  const numTurns = readCount(parsed['num_turns']);
  const structuredOutput = parsed['structured_output'];
  const reportedError = extractEnvelopeError(parsed);

  const hasErrorField = parsed['error'] !== undefined && parsed['error'] !== null && parsed['error'] !== '';
  const isError =
    hasErrorField
    || (status !== undefined && !isSuccessStatus(status))
    || (finishedReason !== undefined && finishedReason.trim().toLowerCase() === 'error');

  let terminal: AgentTerminal = { status: 'incomplete' };
  if (isError) {
    terminal = { status: 'error' };
  } else if ((status === undefined || isSuccessStatus(status)) && response !== undefined) {
    terminal = { status: 'complete', content: response };
  }

  const errorMessage = isError
    ? (reportedError || response?.trim() || (status ? `Antigravity CLI finished with status: ${status}` : 'Antigravity CLI reported an error'))
    : undefined;

  const usageParsed = parseAntigravityUsage(parsed['usage'] ?? parsed['stats'], fallbackModel);
  const topLevelCost = readCount(parsed['total_cost_usd'] ?? parsed['totalCostUsd']);
  const providerCostUsd = topLevelCost ?? usageParsed.costUsd;

  return {
    terminal,
    ...(conversationId !== undefined ? { conversationId } : {}),
    ...(status !== undefined ? { status } : {}),
    ...(finishedReason !== undefined ? { finishedReason } : {}),
    ...(response !== undefined ? { response } : {}),
    ...(durationSeconds !== undefined ? { durationSeconds } : {}),
    ...(numTurns !== undefined ? { numTurns } : {}),
    ...(structuredOutput !== undefined ? { structuredOutput } : {}),
    ...(providerCostUsd !== undefined ? { providerCostUsd } : {}),
    isError,
    ...(errorMessage !== undefined ? { errorMessage } : {}),
    tokenUsage: usageParsed.tokenUsage,
    model: fallbackModel?.trim() || 'unknown',
  };
}

function skipWhitespace(value: string, start: number): number {
  let cursor = start;
  while (cursor < value.length) {
    const ch = value[cursor];
    if (ch === undefined || !/\s/.test(ch)) break;
    cursor += 1;
  }
  return cursor;
}

function normalizeLineEndings(value: string): string {
  return value.replaceAll('\r\n', '\n');
}

function isConcatenationOfSteps(response: string, trimmedSteps: readonly string[]): boolean {
  const normalizedResponse = normalizeLineEndings(response);
  let cursor = 0;
  for (const segment of trimmedSteps) {
    cursor = skipWhitespace(normalizedResponse, cursor);
    if (!normalizedResponse.startsWith(segment, cursor)) {
      return false;
    }
    cursor += segment.length;
  }
  return skipWhitespace(normalizedResponse, cursor) === normalizedResponse.length;
}

function resolveStreamTextContent(params: {
  resultResponse: string | undefined;
  textSegments: readonly string[];
  agentResponseByStep: ReadonlyMap<number, string>;
  hasUnindexedAgentResponse: boolean;
  isComplete: boolean;
}): string {
  const { resultResponse, textSegments, agentResponseByStep, hasUnindexedAgentResponse, isComplete } = params;

  if (isComplete && !hasUnindexedAgentResponse) {
    const nonEmptySteps = [...agentResponseByStep.entries()]
      .sort(([a], [b]) => a - b)
      .map(([, raw]) => ({ raw, trimmed: normalizeLineEndings(raw.trim()) }))
      .filter((step) => step.trimmed.length > 0);

    const finalStep = nonEmptySteps.at(-1);
    if (nonEmptySteps.length > 1 && finalStep !== undefined) {
      if (
        resultResponse === undefined
        || isConcatenationOfSteps(resultResponse, nonEmptySteps.map((step) => step.trimmed))
      ) {
        return finalStep.raw;
      }
    }
  }

  return resultResponse ?? textSegments.join('');
}

/**
 * Parse the newline-delimited event stream written by `agy -p ... --output-format stream-json`.
 *
 * When a successful turn emits multiple non-empty `agent_response` steps (for example,
 * intermediate progress prose emitted while waiting on background commands followed by a final
 * structured JSON reply) and `result.response` is omitted or is the concatenation of those steps,
 * `textContent` and `terminal.content` return only the final non-empty `agent_response` step.
 * Incomplete and error streams preserve the full streamed text for diagnostics.
 * Note: `--output-format json` (`parseAntigravityJsonEnvelope`) has no step boundaries and cannot
 * separate intermediate steps from the final reply.
 *
 * Verified `agy 1.6.3` event shapes:
 * - `{"event":"init","conversation_id":"...","init":{"model":"...","cwd":"...","tools":[...],"permission_mode":"..."}}`
 * - `{"event":"step_update","step_update":{"conversation_id":"...","step_index":N,"state":"ACTIVE"|"DONE","step_type":"user_input"|"agent_response"|"tool",...}}`
 * - `{"event":"result","result":{"conversation_id":"...","status":"SUCCESS"|"ERROR","response":"...","error?":"...","duration_seconds":N,"num_turns":N,"usage":{...}}}`
 */
export function parseAntigravityStreamJson(
  stdout: string,
  fallbackModel?: string,
): ParsedAntigravityStreamJson {
  const events: AntigravityStreamEvent[] = [];
  const textSegments: string[] = [];
  const agentResponseByStep = new Map<number, string>();
  let hasUnindexedAgentResponse = false;
  const toolCalls: AntigravityToolCall[] = [];
  const callsByStep = new Map<string, AntigravityToolCall>();
  const errorEvents: string[] = [];

  let conversationId: string | undefined;
  let observedModel: string | undefined;
  let permissionMode: string | undefined;
  let providerCostUsd: number | undefined;
  let sawResult = false;
  let resultStatus: string | undefined;
  let resultResponse: string | undefined;
  let tokenUsage: TokenUsageDetail | null = null;

  for (const rawLine of stdout.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch {
      continue;
    }
    if (!isRecord(parsed)) continue;
    const eventName = typeof parsed['event'] === 'string' ? parsed['event'] : undefined;
    if (!eventName) continue;

    const event = parsed as AntigravityStreamEvent;
    events.push(event);

    switch (eventName) {
      case 'init': {
        if (typeof parsed['conversation_id'] === 'string' && parsed['conversation_id']) {
          conversationId = parsed['conversation_id'];
        }
        const init = isRecord(parsed['init']) ? parsed['init'] : undefined;
        if (init) {
          if (typeof init['model'] === 'string' && init['model'].trim()) {
            observedModel = init['model'].trim();
          }
          if (typeof init['permission_mode'] === 'string' && init['permission_mode'].trim()) {
            permissionMode = init['permission_mode'].trim();
          }
        }
        break;
      }
      case 'step_update': {
        const update = isRecord(parsed['step_update']) ? parsed['step_update'] : undefined;
        if (!update) break;
        if (typeof update['conversation_id'] === 'string' && update['conversation_id']) {
          conversationId = update['conversation_id'];
        }
        const stepType = typeof update['step_type'] === 'string' ? update['step_type'] : undefined;
        const state = typeof update['state'] === 'string' ? update['state'].trim().toUpperCase() : undefined;

        if (stepType === 'agent_response') {
          const delta = update['text_delta'];
          if (typeof delta === 'string' && delta.length > 0) {
            textSegments.push(delta);
            const rawStepIndex = update['step_index'];
            const stepIndex = typeof rawStepIndex === 'number' && Number.isInteger(rawStepIndex) && rawStepIndex >= 0
              ? rawStepIndex
              : undefined;
            if (stepIndex !== undefined) {
              agentResponseByStep.set(stepIndex, (agentResponseByStep.get(stepIndex) ?? '') + delta);
            } else if (delta.trim().length > 0) {
              hasUnindexedAgentResponse = true;
            }
          }
        } else if (stepType === 'tool') {
          const toolInfo = isRecord(update['tool_info']) ? update['tool_info'] : undefined;
          const name = (typeof update['tool_name'] === 'string' && update['tool_name'])
            ? update['tool_name']
            : (toolInfo && typeof toolInfo['name'] === 'string' && toolInfo['name'])
              ? toolInfo['name']
              : 'tool';
          const stepIndex = typeof update['step_index'] === 'number' ? String(update['step_index']) : undefined;
          const status = state === 'ERROR' || state === 'FAILED'
            ? 'error'
            : state === 'DONE'
              ? 'completed'
              : 'called';
          const existing = stepIndex ? callsByStep.get(stepIndex) : undefined;
          if (existing) {
            existing.status = status;
          } else {
            const call: AntigravityToolCall = {
              name,
              status,
              ...(stepIndex !== undefined ? { toolCallId: `step-${stepIndex}` } : {}),
            };
            toolCalls.push(call);
            if (stepIndex) callsByStep.set(stepIndex, call);
          }
        }
        break;
      }
      case 'result': {
        sawResult = true;
        const result = isRecord(parsed['result']) ? parsed['result'] : parsed;
        if (typeof result['conversation_id'] === 'string' && result['conversation_id']) {
          conversationId = result['conversation_id'];
        }
        if (typeof result['status'] === 'string') resultStatus = result['status'];
        if (typeof result['response'] === 'string') resultResponse = result['response'];
        const usageParsed = parseAntigravityUsage(
          result['usage'] ?? result['stats'],
          observedModel ?? fallbackModel,
        );
        if (usageParsed.tokenUsage) tokenUsage = usageParsed.tokenUsage;
        if (usageParsed.costUsd !== undefined) providerCostUsd = usageParsed.costUsd;
        const topCost = readCount(result['total_cost_usd'] ?? result['totalCostUsd']);
        if (topCost !== undefined) providerCostUsd = topCost;
        const errMsg = extractEnvelopeError(result);
        if (errMsg) errorEvents.push(errMsg);
        break;
      }
      case 'error': {
        const errPayload = isRecord(parsed['error']) ? parsed['error'] : parsed;
        errorEvents.push(extractEnvelopeError(errPayload) ?? 'Antigravity CLI reported an error');
        break;
      }
      default:
        break;
    }
  }

  if (events.length === 0) {
    return {
      isStreamJson: false,
      terminal: { status: 'incomplete' },
      textContent: stdout,
      events: [],
      toolCalls: [],
      errorEvents: [],
      tokenUsage: null,
    };
  }

  const resultFailed = sawResult && resultStatus !== undefined && !isSuccessStatus(resultStatus);
  const isComplete = errorEvents.length === 0
    && !resultFailed
    && sawResult
    && isSuccessStatus(resultStatus ?? 'SUCCESS');

  const textContent = resolveStreamTextContent({
    resultResponse,
    textSegments,
    agentResponseByStep,
    hasUnindexedAgentResponse,
    isComplete,
  });

  let errorMessage: string | undefined;
  if (errorEvents.length > 0) {
    errorMessage = errorEvents.join('; ');
  } else if (resultFailed) {
    errorMessage = `Antigravity CLI finished with status: ${resultStatus}`;
  } else if (!sawResult) {
    errorMessage = 'Antigravity CLI event stream ended without a result event';
  }

  const terminal: AgentTerminal = errorEvents.length > 0 || resultFailed
    ? { status: 'error' }
    : isComplete
      ? { status: 'complete', content: textContent }
      : { status: 'incomplete' };

  return {
    isStreamJson: true,
    terminal,
    textContent,
    ...(conversationId !== undefined ? { conversationId } : {}),
    ...(observedModel !== undefined ? { observedModel } : {}),
    ...(permissionMode !== undefined ? { permissionMode } : {}),
    ...(providerCostUsd !== undefined ? { providerCostUsd } : {}),
    events,
    toolCalls,
    errorEvents,
    tokenUsage,
    ...(errorMessage !== undefined ? { errorMessage } : {}),
  };
}
