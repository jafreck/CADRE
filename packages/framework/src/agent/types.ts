/**
 * Clean, runtime-agnostic contracts for multi-backend agent execution.
 *
 * @module agent/types
 */

import type { SandboxExecResult, TimeoutAxis, TimeoutPolicy } from '../sandbox/types.js';

export interface LoggerLike {
  debug(message: string, context?: Record<string, unknown>): void;
  info(message: string, context?: Record<string, unknown>): void;
  warn(message: string, context?: Record<string, unknown>): void;
  error(message: string, context?: Record<string, unknown>): void;
}

export type AgentEffort = 'none' | 'minimal' | 'low' | 'medium' | 'high' | 'xhigh' | 'max';

/**
 * Semantic capability policy enforced natively by every agent adapter.
 * Defaults allow all capabilities unless explicitly restricted.
 */
export interface ToolPolicy {
  /** Allow shell/command execution tools (default: `true`). */
  readonly shell?: boolean;
  /** Allow file write/edit/delete tools (default: `true`). */
  readonly write?: boolean;
  /** Allow subagent/task delegation tools (default: `true`). */
  readonly delegate?: boolean;
  /** Optional explicit tool allowlist (best-effort per adapter). */
  readonly allow?: readonly string[];
  /** Optional explicit tool denylist (best-effort per adapter). */
  readonly deny?: readonly string[];
}

export type McpServerSpec =
  | {
      readonly transport: 'stdio';
      readonly command: string;
      readonly args?: readonly string[];
      readonly env?: Readonly<Record<string, string>>;
      readonly cwd?: string;
    }
  | {
      readonly transport: 'http';
      readonly url: string;
      readonly headers?: Readonly<Record<string, string>>;
    };

export interface ModelTokenCounts {
  readonly input: number;
  readonly output: number;
  readonly cachedInput?: number;
  readonly cacheWriteInput?: number;
}

export interface TokenUsage {
  /** Inclusive total input tokens (`freshInput + cachedInput + cacheWriteInput`). */
  readonly input: number;
  /** Uncached input tokens when reported distinctly. */
  readonly freshInput?: number;
  /** Output / completion tokens. */
  readonly output: number;
  readonly model: string;
  /** Cached input tokens read from prompt cache (subset of `input`). */
  readonly cachedInput?: number;
  /** Input tokens written to prompt cache (subset of `input`). */
  readonly cacheWriteInput?: number;
  /** Reasoning / thinking tokens when reported separately. */
  readonly reasoning?: number;
  /** Disjoint per-model breakdown when multiple models contributed. */
  readonly byModel?: Readonly<Record<string, ModelTokenCounts>>;
  /** Completeness / provenance confidence. */
  readonly status?: 'complete' | 'partial' | 'estimated';
}

export type AgentErrorKind = 'rate-limit' | 'transport' | 'auth' | 'cli' | 'unknown';

export interface AgentError {
  readonly message: string;
  readonly kind: AgentErrorKind;
  readonly retryAfterMs?: number;
}

export type AgentEvent =
  | { readonly type: 'text'; readonly text: string; readonly delta?: boolean; readonly messageId?: string }
  | { readonly type: 'thinking'; readonly text: string }
  | { readonly type: 'tool_start'; readonly callId?: string; readonly name: string; readonly args?: unknown }
  | { readonly type: 'tool_end'; readonly callId?: string; readonly name: string; readonly ok: boolean; readonly error?: string }
  | { readonly type: 'usage'; readonly usage: TokenUsage }
  | { readonly type: 'error'; readonly message: string; readonly kind?: AgentErrorKind; readonly retryAfterMs?: number }
  | { readonly type: 'raw'; readonly stream: 'stdout' | 'stderr'; readonly text: string };

export interface AgentFilesystemPolicy {
  /** Writable roots granted inside confinement (defaults to `[cwd]`; pass `[]` for read-only). */
  readonly writableRoots?: readonly string[];
  /** Additional read-only roots granted inside confinement and forwarded as `--add-dir` where supported. */
  readonly readableRoots?: readonly string[];
  /** Additional read-only roots granted inside OS confinement only (never forwarded to CLI `--add-dir`). */
  readonly sandboxReadableRoots?: readonly string[];
}

export interface PhysicalExecStartEvent {
  readonly invocationId: string;
  readonly adapter: string;
  /** 1-indexed physical subprocess launch count within a single `AgentRunner.run()` call. */
  readonly attempt: number;
  readonly request: AgentRequest;
  readonly command: string;
  readonly args: readonly string[];
}

export interface PhysicalExecEndEvent extends PhysicalExecStartEvent {
  readonly exec?: SandboxExecResult;
  readonly response?: AgentResponse;
  readonly error?: unknown;
}

export interface AgentRequest {
  /** Named adapter registered on `AgentRunner` (falls back to `defaultAdapter`). */
  readonly adapter?: string;
  /** Optional caller-supplied invocation ID used for logs and execution hooks. */
  readonly invocationId?: string;
  /** Task prompt sent to the agent. */
  readonly prompt: string;
  /** Optional system / role instructions. */
  readonly systemPrompt?: string;
  /** Working directory for the agent invocation. */
  readonly cwd: string;
  /** Model override (adapter default used when omitted). */
  readonly model?: string;
  /** Semantic reasoning effort level. */
  readonly effort?: AgentEffort;
  /** Semantic tool/capability restrictions translated by each adapter. */
  readonly tools?: ToolPolicy;
  /** Normalized MCP servers forwarded to the agent runtime. */
  readonly mcpServers?: Readonly<Record<string, McpServerSpec>>;
  /** Filesystem boundaries enforced by the sandbox. */
  readonly filesystem?: AgentFilesystemPolicy;
  /** Three-axis monotonic timeout configuration. */
  readonly timeout?: TimeoutPolicy;
  /** Extra environment variables for this invocation. */
  readonly env?: Readonly<Record<string, string | undefined>>;
  /** Unified live event listener across all agent backends. */
  readonly onEvent?: (event: AgentEvent) => void;
  /**
   * Optional lifecycle hook invoked before each physical `sandbox.exec()` call
   * (including adapter-internal retries). Throwing aborts the launch before spawning.
   */
  readonly onExecStart?: (event: PhysicalExecStartEvent) => void | Promise<void>;
  /**
   * Optional lifecycle hook invoked after each physical `sandbox.exec()` call
   * settles (with `exec`/`response` or `error`).
   */
  readonly onExecEnd?: (event: PhysicalExecEndEvent) => void | Promise<void>;
  /** Cancellation signal. */
  readonly signal?: AbortSignal;
  /** Opaque consumer metadata forwarded to logs and telemetry (e.g., `{ taskId, stage }`). */
  readonly tags?: Readonly<Record<string, string>>;
  /** Namespaced escape hatch for backend-specific knobs. */
  readonly providerOptions?: Readonly<Record<string, unknown>>;
}

export type AgentRunStatus = 'completed' | 'failed' | 'timed-out' | 'cancelled';

export interface AgentToolCallSummary {
  readonly name: string;
  readonly ok: boolean;
}

export interface AgentResponse {
  readonly ok: boolean;
  readonly status: AgentRunStatus;
  readonly adapter: string;
  /** Effective model (observed from backend when available, otherwise requested/default model). */
  readonly model?: string;
  /** Model explicitly observed in backend output or usage receipts (`undefined` if unreported). */
  readonly observedModel?: string;
  readonly text: string;
  readonly exitCode: number | null;
  readonly durationMs: number;
  readonly queueDelayMs?: number;
  readonly timeoutAxis?: TimeoutAxis;
  readonly usage: TokenUsage | null;
  readonly costUsd?: number;
  readonly toolCalls: readonly AgentToolCallSummary[];
  readonly error?: AgentError;
  readonly stderr: string;
  readonly rawStdout?: string;
  readonly providerMeta?: Readonly<Record<string, unknown>>;
}

export interface PreparedCliInvocation {
  readonly command: string;
  readonly args: readonly string[];
  readonly stdin?: string;
  readonly env?: Readonly<Record<string, string | undefined>>;
  readonly writableRoots?: readonly string[];
  readonly readableRoots?: readonly string[];
  readonly scratchFiles?: Readonly<Record<string, string>>;
  readonly allowLocalLoopback?: boolean;
  readonly timeout?: TimeoutPolicy;
}

export interface AgentParsedOutput {
  readonly ok: boolean;
  readonly text: string;
  readonly rawStdout?: string;
  readonly model?: string;
  /** Model explicitly reported by the backend (never echoed from requested/default model). */
  readonly observedModel?: string;
  readonly usage: TokenUsage | null;
  readonly costUsd?: number;
  readonly toolCalls: readonly AgentToolCallSummary[];
  readonly error?: AgentError;
  readonly providerMeta?: Readonly<Record<string, unknown>>;
}

export interface AgentStreamParser {
  /** Incrementally parse a stdout/stderr chunk into normalized `AgentEvent`s. */
  feed(chunk: string, stream: 'stdout' | 'stderr'): readonly AgentEvent[];
  /** Produce the final parsed output after process exit. */
  finalize(exec: SandboxExecResult): AgentParsedOutput | Promise<AgentParsedOutput>;
}

export interface AdapterExecutionContext {
  readonly confined: boolean;
  readonly logger: LoggerLike;
  exec(
    prepared: PreparedCliInvocation,
    parser: AgentStreamParser,
  ): Promise<{ readonly exec: SandboxExecResult; readonly response: AgentResponse }>;
}

export interface AgentAdapter {
  readonly name: string;
  readonly defaultModel?: string;
  init?(): Promise<void>;
  invoke(request: AgentRequest, runtime: AdapterExecutionContext): Promise<AgentResponse>;
}

export function isProgressAgentEvent(event: AgentEvent): boolean {
  return (
    event.type === 'text'
    || event.type === 'thinking'
    || event.type === 'tool_start'
    || event.type === 'tool_end'
  );
}
