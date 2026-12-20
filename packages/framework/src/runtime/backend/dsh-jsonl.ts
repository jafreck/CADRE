import type { AgentTerminal, TokenUsageDetail } from '../context/types.js';

/** One newline-delimited event emitted by `dsh --profile headless --json`. */
export interface DshJsonlEvent {
  type: string;
  [key: string]: unknown;
}

/** Normalized tool call assembled from DSH `tool_call` / `tool_result` events. */
export interface DshToolCall {
  name: string;
  status: string;
  toolCallId?: string;
}

/** Durable reason carried by the terminal `final` and `status(turn_end)` events. */
export interface DshTurnReason {
  kind: string;
  error?: {
    code?: string;
    message?: string;
    status?: number;
    providerRetryAfterMs?: number;
  };
}

/** Full normalized parse result of the DSH headless JSON event stream. */
export interface ParsedDshJsonl {
  /** True when stdout contained at least one DSH JSONL event. */
  isJsonl: boolean;
  terminal: AgentTerminal;
  /** The lossless terminal answer when present, otherwise committed `text` events. */
  textContent: string;
  sessionId?: string;
  events: DshJsonlEvent[];
  toolCalls: DshToolCall[];
  errorEvents: string[];
  /** Durable turn-end reason, when a `final` event was observed. */
  turnReason?: DshTurnReason | null;
  /** Structured token usage aggregated from `status.step_end` events. */
  tokenUsage: TokenUsageDetail | null;
  /** Human-readable error explaining a non-completed terminal outcome. */
  errorMessage?: string;
  /** Provider-supplied retry delay carried by a failed turn reason, if any. */
  retryAfterMs?: number;
}

interface DshUsageTotals {
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  reasoning: number;
  cacheFieldsObserved: boolean;
  reasoningObserved: boolean;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function readCount(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : undefined;
}

function parseUsage(value: unknown): {
  input: number;
  output: number;
  cacheRead?: number;
  cacheWrite?: number;
  reasoning?: number;
} | null {
  if (!isRecord(value)) return null;
  const input = readCount(value['inputTokens']);
  const output = readCount(value['outputTokens']);
  if (input === undefined || output === undefined) return null;
  const cacheRead = readCount(value['cacheReadTokens']);
  const cacheWrite = readCount(value['cacheWriteTokens']);
  const reasoning = readCount(value['reasoningTokens']);
  return {
    input,
    output,
    ...(cacheRead !== undefined ? { cacheRead } : {}),
    ...(cacheWrite !== undefined ? { cacheWrite } : {}),
    ...(reasoning !== undefined ? { reasoning } : {}),
  };
}

function parseTurnReason(value: unknown): DshTurnReason | null {
  if (!isRecord(value) || typeof value['kind'] !== 'string') return null;
  const error = isRecord(value['error']) ? value['error'] : undefined;
  return {
    kind: value['kind'],
    ...(error
      ? {
          error: {
            ...(typeof error['code'] === 'string' ? { code: error['code'] } : {}),
            ...(typeof error['message'] === 'string' ? { message: error['message'] } : {}),
            ...(readCount(error['status']) !== undefined ? { status: error['status'] as number } : {}),
            ...(readCount(error['providerRetryAfterMs']) !== undefined
              ? { providerRetryAfterMs: error['providerRetryAfterMs'] as number }
              : {}),
          },
        }
      : {}),
  };
}

function describeTurnReason(reason: DshTurnReason): string {
  if (reason.kind === 'error') {
    const code = reason.error?.code ? `${reason.error.code}: ` : '';
    return `DSH turn failed (${code}${reason.error?.message ?? 'no error message'})`;
  }
  return `DSH turn ended without completing (${reason.kind})`;
}

/**
 * Parse the newline-delimited event stream written by DSH headless `--json`.
 *
 * DSH reports input tokens as uncached input only; CADRE's
 * `TokenUsageDetail.input` is inclusive, so the cache read/write buckets are
 * added to a separate `freshInput` value. Step usage is summed only across
 * disjoint step completions, and is marked partial when any `step_end` omitted
 * its usage sample (for example after a failed attempt).
 */
export function parseDshJsonl(stdout: string, fallbackModel?: string): ParsedDshJsonl {
  const events: DshJsonlEvent[] = [];
  const textSegments: string[] = [];
  const toolCalls: DshToolCall[] = [];
  const callsById = new Map<string, DshToolCall>();
  const errorEvents: string[] = [];

  let sessionId: string | undefined;
  let finalText: string | undefined;
  let sawFinal = false;
  let turnReason: DshTurnReason | null | undefined;
  let retryAfterMs: number | undefined;
  let stepEnds = 0;
  let usageSteps = 0;
  let usageComplete = true;
  const usage: DshUsageTotals = {
    input: 0,
    output: 0,
    cacheRead: 0,
    cacheWrite: 0,
    reasoning: 0,
    cacheFieldsObserved: false,
    reasoningObserved: false,
  };

  for (const rawLine of stdout.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch {
      continue;
    }
    if (!isRecord(parsed) || typeof parsed['type'] !== 'string') continue;
    const event = parsed as DshJsonlEvent;
    events.push(event);

    switch (event.type) {
      case 'session': {
        if (typeof event['sessionId'] === 'string') sessionId = event['sessionId'];
        break;
      }
      case 'text': {
        if (typeof event['text'] === 'string' && event['text'].length > 0) {
          textSegments.push(event['text']);
        }
        break;
      }
      case 'tool_call': {
        const name = typeof event['tool'] === 'string' ? event['tool'] : undefined;
        if (!name) break;
        const toolCallId = typeof event['callId'] === 'string' ? event['callId'] : undefined;
        const call: DshToolCall = {
          name,
          status: 'called',
          ...(toolCallId !== undefined ? { toolCallId } : {}),
        };
        toolCalls.push(call);
        if (toolCallId) callsById.set(toolCallId, call);
        break;
      }
      case 'tool_result': {
        const callId = typeof event['callId'] === 'string' ? event['callId'] : undefined;
        const status = event['status'] === 'error' ? 'error' : 'completed';
        const existing = callId ? callsById.get(callId) : undefined;
        if (existing) {
          existing.status = status;
        } else {
          toolCalls.push({
            name: callId ?? 'unknown',
            status,
            ...(callId !== undefined ? { toolCallId: callId } : {}),
          });
        }
        break;
      }
      case 'status': {
        if (event['phase'] !== 'step_end') break;
        stepEnds++;
        const stepUsage = parseUsage(event['usage']);
        if (!stepUsage) {
          usageComplete = false;
          break;
        }
        usageSteps++;
        usage.input += stepUsage.input;
        usage.output += stepUsage.output;
        usage.cacheRead += stepUsage.cacheRead ?? 0;
        usage.cacheWrite += stepUsage.cacheWrite ?? 0;
        usage.reasoning += stepUsage.reasoning ?? 0;
        if (stepUsage.cacheRead !== undefined || stepUsage.cacheWrite !== undefined) {
          usage.cacheFieldsObserved = true;
        }
        if (stepUsage.reasoning !== undefined) usage.reasoningObserved = true;
        break;
      }
      case 'final': {
        sawFinal = true;
        if (typeof event['text'] === 'string') finalText = event['text'];
        if (typeof event['sessionId'] === 'string') sessionId = event['sessionId'];
        turnReason = parseTurnReason(event['reason']);
        const retry = isRecord(event['reason']) && isRecord(event['reason']['error'])
          ? readCount(event['reason']['error']['providerRetryAfterMs'])
          : undefined;
        if (retry !== undefined) retryAfterMs = retry;
        break;
      }
      case 'error': {
        const message = typeof event['message'] === 'string'
          ? event['message']
          : 'DSH reported an error without a message';
        errorEvents.push(message);
        const retry = readCount(event['retryAfterMs']);
        if (retry !== undefined) retryAfterMs = retry;
        break;
      }
      default:
        break;
    }
  }

  if (events.length === 0) {
    return {
      isJsonl: false,
      terminal: { status: 'incomplete' },
      textContent: stdout,
      events: [],
      toolCalls: [],
      errorEvents: [],
      tokenUsage: null,
    };
  }

  let errorMessage: string | undefined;
  if (sawFinal) {
    if (turnReason?.kind !== 'completed') {
      errorMessage = turnReason ? describeTurnReason(turnReason) : 'DSH final event had no terminal turn reason';
    }
  } else if (errorEvents.length > 0) {
    errorMessage = errorEvents.join('; ');
  } else {
    errorMessage = 'DSH event stream ended without a final event';
  }
  if (errorEvents.length > 0 && !errorMessage) errorMessage = errorEvents.join('; ');

  const terminal: AgentTerminal = !sawFinal
    ? errorEvents.length > 0
      ? { status: 'error' }
      : { status: 'incomplete' }
    : turnReason?.kind === 'completed' && finalText !== undefined
      ? { status: 'complete', content: finalText }
      : { status: 'error' };

  let tokenUsage: TokenUsageDetail | null = null;
  if (usageSteps > 0) {
    tokenUsage = {
      input: usage.input + usage.cacheRead + usage.cacheWrite,
      freshInput: usage.input,
      output: usage.output,
      ...(usage.cacheFieldsObserved ? { cachedInput: usage.cacheRead, cacheWriteInput: usage.cacheWrite } : {}),
      ...(usage.reasoningObserved ? { reasoning: usage.reasoning } : {}),
      model: fallbackModel?.trim() || 'unknown',
      status: usageComplete && usageSteps === stepEnds ? 'complete' : 'partial',
    };
  }

  return {
    isJsonl: true,
    terminal,
    textContent: finalText ?? textSegments.join('\n'),
    ...(sessionId !== undefined ? { sessionId } : {}),
    events,
    toolCalls,
    errorEvents,
    ...(turnReason !== undefined ? { turnReason } : {}),
    tokenUsage,
    ...(errorMessage !== undefined ? { errorMessage } : {}),
    ...(retryAfterMs !== undefined ? { retryAfterMs } : {}),
  };
}
