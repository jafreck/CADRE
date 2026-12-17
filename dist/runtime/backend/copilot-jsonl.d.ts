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
/**
 * Parse the JSON file written by `copilot --usage-output-file <path>`.
 *
 * Aggregates `inputTokens`, `outputTokens`, `cacheReadTokens`, `cacheWriteTokens`,
 * and `reasoningTokens` across all models in `modelMetrics` (falling back to
 * `tokenDetails`). Missing primary counters are partial, not measured zeros.
 */
export declare function parseCopilotUsageFile(jsonContent: string, fallbackModel?: string): ParsedCopilotUsageFile | null;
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
export declare function parseCopilotJsonl(stdout: string, fallbackModel?: string): ParsedCopilotJsonl;
//# sourceMappingURL=copilot-jsonl.d.ts.map