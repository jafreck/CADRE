// @cadre-dev/framework/agent — Rust-backed ACP-first agent runtime facade

import { native } from '@cadre-dev/native';
import { rethrowAgentError } from './errors.js';
import type { AgentErrorKind, McpServerSpec } from './types.js';

export { AgentRunner, AgentRunStream, type AgentRunnerOptions } from './runner.js';
export {
  acp,
  copilot,
  antigravity,
  deepseek,
  claude,
  type GenericAcpOptions,
  type CopilotAdapterOptions,
  type AntigravityAuthSeed,
  type AntigravityAdapterOptions,
  type DeepSeekAdapterOptions,
  type ClaudeOutputFormat,
  type ClaudePromptTransport,
  type ClaudeMcpConfigFormat,
  type ClaudeAdapterOptions,
} from './adapters.js';
export {
  RateLimitGate,
  type RateLimitGateOptions,
  type RateLimitGateState,
} from './rate-limit-gate.js';
export {
  CostEstimator,
  DEFAULT_MODEL_PRICING,
  type CostEstimate,
  type CostEstimatorConfig,
  type ModelPricing,
  type PricingUnit,
} from './cost.js';
export {
  FileAgentLogSink,
  formatAgentEvent,
  type AgentLogHandle,
  type AgentLogMetadata,
  type AgentLogSink,
} from './log-sink.js';
export {
  AgentError,
  toAgentError,
  rethrowAgentError,
  type AgentErrorCode,
  type AgentErrorOptions,
} from './errors.js';
export {
  isProgressAgentEvent,
  isTransientErrorKind,
  type AgentAdapter,
  type AgentAdapterKind,
  type AgentEffort,
  type AgentErrorDetail,
  type AgentErrorKind,
  type AgentEvent,
  type AgentFilesystemPolicy,
  type AgentRequest,
  type AgentResponse,
  type AgentRunStatus,
  type AgentToolCallSummary,
  type LoggerLike,
  type McpServerSpec,
  type ModelTokenCounts,
  type PhysicalExecContext,
  type PhysicalExecMiddleware,
  type PreparedLaunch,
  type TokenUsage,
  type ToolPolicy,
  type UsageStatus,
} from './types.js';

/** Classify stderr/error text into `{ kind, retryAfterMs? }` using Rust `cadre-agent`. */
export function classifyAgentError(
  stderr: string,
  details?: readonly Record<string, unknown>[],
  extraText?: string,
): { readonly kind: AgentErrorKind; readonly retryAfterMs?: number } {
  try {
    return native.classifyAgentError(stderr, details ?? null, extraText ?? null) as {
      readonly kind: AgentErrorKind;
      readonly retryAfterMs?: number;
    };
  } catch (err) {
    rethrowAgentError(err);
  }
}

/** Parse a `Retry-After` or natural-language backoff hint into milliseconds. */
export function parseRetryAfterMs(text: string, nowMs?: number): number | null {
  return native.parseRetryAfterMs(text, nowMs ?? null);
}

/** Extract unique loopback TCP ports from local HTTP MCP servers. */
export function extractMcpLoopbackPorts(
  mcpServers: Readonly<Record<string, McpServerSpec>>,
): number[] {
  try {
    return native.extractMcpLoopbackPortsNative(
      mcpServers as unknown as Record<string, unknown>,
    );
  } catch (err) {
    rethrowAgentError(err);
  }
}
