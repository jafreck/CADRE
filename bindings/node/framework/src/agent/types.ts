import type { TimeoutAxis, TimeoutPolicy } from '../sandbox/child.js';

export interface LoggerLike {
  debug(message: string, context?: Record<string, unknown>): void;
  info(message: string, context?: Record<string, unknown>): void;
  warn(message: string, context?: Record<string, unknown>): void;
  error(message: string, context?: Record<string, unknown>): void;
}

export type AgentEffort = 'none' | 'minimal' | 'low' | 'medium' | 'high' | 'xhigh' | 'max';

/**
 * Semantic capability policy enforced natively by ACP permission gating and CLI adapters.
 * Defaults allow all capabilities unless explicitly restricted.
 */
export interface ToolPolicy {
  /** Allow shell/command execution tools (default: `true`). */
  readonly shell?: boolean;
  /** Allow file write/edit/delete tools (default: `true`). */
  readonly write?: boolean;
  /** Allow subagent/task delegation tools (default: `true`). */
  readonly delegate?: boolean;
  /** Optional explicit tool allowlist. */
  readonly allow?: readonly string[];
  /** Optional explicit tool denylist. */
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
  readonly cacheRead?: number;
  readonly cacheWrite?: number;
  readonly thought?: number;
}

export type UsageStatus = 'complete' | 'partial' | 'estimated';

export interface TokenUsage {
  /** Inclusive total input tokens (`freshInput + cacheRead + cacheWrite`). */
  readonly input: number;
  /** Uncached input tokens when reported distinctly. */
  readonly freshInput?: number;
  /** Output / completion tokens. */
  readonly output: number;
  /** Cached input tokens read from prompt cache (subset of `input`). */
  readonly cacheRead?: number;
  /** Input tokens written to prompt cache (subset of `input`). */
  readonly cacheWrite?: number;
  /** Reasoning / thinking tokens when reported separately. */
  readonly thought?: number;
  /** Alias for `thought` matching ACP `thoughtTokens` naming. */
  readonly thoughtTokens?: number;
  /** Total tokens processed. */
  readonly total: number;
  /** Primary model identifier (or `"mixed"` / `"unknown"`). */
  readonly model: string;
  /** Explicitly observed model reported by the backend (`undefined` if unreported). */
  readonly observedModel?: string;
  /** Disjoint per-model breakdown when multiple models contributed. */
  readonly byModel?: Readonly<Record<string, ModelTokenCounts>>;
  /** Provider-reported USD cost when available. */
  readonly costUsd?: number;
  /** Completeness / provenance confidence. */
  readonly status?: UsageStatus;
  /** True when usage came strictly from structured protocol payloads. */
  readonly structuredOnly?: boolean;
}

export type AgentErrorKind = 'rate-limit' | 'transport' | 'auth' | 'cli' | 'unknown';

export interface AgentErrorDetail {
  readonly message: string;
  readonly kind: AgentErrorKind;
  readonly retryAfterMs?: number;
  readonly code?: string;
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
  /** Additional read-only roots granted inside OS confinement only. */
  readonly readableRoots?: readonly string[];
  /** Additional directories exposed to the agent (`additionalDirectories` / `--add-dir`). */
  readonly addDirs?: readonly string[];
}

export interface PreparedLaunch {
  readonly adapter: string;
  readonly command: string;
  readonly args: readonly string[];
  readonly cwd: string;
  readonly allowedLoopbackPorts: readonly number[];
  readonly allowLocalLoopback: boolean;
  readonly env: Readonly<Record<string, string | null>>;
  readonly writableRoots?: readonly string[];
  readonly readableRoots: readonly string[];
}

export interface PhysicalExecContext {
  readonly invocationId: string;
  readonly adapter: string;
  /** 1-indexed physical launch count within an `AgentRunner.run()` call. */
  readonly attempt: number;
  readonly request: AgentRequest;
  readonly command: string;
  readonly args: readonly string[];
  readonly prepared: PreparedLaunch;
}

export type PhysicalExecMiddleware = (
  ctx: PhysicalExecContext,
  next: () => Promise<AgentResponse>,
) => Promise<AgentResponse>;

export interface AgentRequest {
  /** Named adapter registered on `AgentRunner` (falls back to `defaultAdapter`). */
  readonly adapter?: string;
  /** Optional caller-supplied invocation ID used for logs and execution middleware. */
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
  /** Semantic tool/capability restrictions enforced natively by ACP / CLI adapters. */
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
  /** Cancellation signal (sends ACP `session/cancel` before SIGTERM). */
  readonly signal?: AbortSignal;
  /** Opaque consumer metadata forwarded to logs and telemetry. */
  readonly tags?: Readonly<Record<string, string>>;
  /** Namespaced escape hatch for backend-specific knobs. */
  readonly providerOptions?: Readonly<Record<string, unknown>>;
  /** Never fall back to heuristic plain-text token usage parsing. */
  readonly structuredUsageOnly?: boolean;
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
  /** Model explicitly observed in backend output or usage receipts (`undefined` if unreported). */
  readonly model?: string;
  readonly text: string;
  readonly exitCode: number | null;
  readonly durationMs: number;
  readonly queueDelayMs?: number;
  readonly timeoutAxis?: TimeoutAxis;
  readonly usage: TokenUsage | null;
  readonly costUsd?: number;
  readonly toolCalls: readonly AgentToolCallSummary[];
  readonly error?: AgentErrorDetail;
  readonly stderr: string;
  readonly rawStdout?: string;
  readonly providerMeta?: Readonly<Record<string, unknown>>;
}

export type AgentAdapterKind = 'acp' | 'copilot' | 'antigravity' | 'deepseek' | 'claude';

/** Declarative Rust-backed agent adapter handle passed to [`AgentRunner`]. */
export interface AgentAdapter {
  readonly name: string;
  readonly kind: AgentAdapterKind;
  readonly defaultModel?: string;
  readonly options: Readonly<Record<string, unknown>>;
  init?(): Promise<void>;
  prepareLaunch(request: AgentRequest, confined?: boolean): Promise<PreparedLaunch>;
}

/** Returns `true` for events representing meaningful forward progress. */
export function isProgressAgentEvent(event: AgentEvent): boolean {
  return (
    event.type === 'text'
    || event.type === 'thinking'
    || event.type === 'tool_start'
    || event.type === 'tool_end'
  );
}

/** Returns `true` for transient error kinds (`rate-limit` or `transport`). */
export function isTransientErrorKind(kind: AgentErrorKind | undefined): boolean {
  return kind === 'rate-limit' || kind === 'transport';
}

/** @internal Normalize raw Rust TokenUsage wire object into TS `TokenUsage`. */
export function normalizeTokenUsage(raw: unknown): TokenUsage | null {
  if (!raw || typeof raw !== 'object') return null;
  const r = raw as Record<string, unknown>;
  const input = typeof r.input === 'number' ? r.input : 0;
  const output = typeof r.output === 'number' ? r.output : 0;
  const thought = typeof r.thought === 'number' ? r.thought : undefined;
  return {
    input,
    ...(typeof r.freshInput === 'number' ? { freshInput: r.freshInput } : {}),
    output,
    ...(typeof r.cacheRead === 'number' ? { cacheRead: r.cacheRead } : {}),
    ...(typeof r.cacheWrite === 'number' ? { cacheWrite: r.cacheWrite } : {}),
    ...(thought !== undefined ? { thought, thoughtTokens: thought } : {}),
    total: typeof r.total === 'number' ? r.total : input + output,
    model: typeof r.model === 'string' ? r.model : 'unknown',
    ...(typeof r.observedModel === 'string' ? { observedModel: r.observedModel } : {}),
    ...(r.byModel && typeof r.byModel === 'object'
      ? { byModel: r.byModel as Record<string, ModelTokenCounts> }
      : {}),
    ...(typeof r.costUsd === 'number' ? { costUsd: r.costUsd } : {}),
    ...(typeof r.status === 'string' ? { status: r.status as UsageStatus } : {}),
    ...(typeof r.structuredOnly === 'boolean' ? { structuredOnly: r.structuredOnly } : {}),
  };
}

/** @internal Normalize raw Rust AgentEvent wire object. */
export function normalizeAgentEvent(raw: Record<string, unknown>): AgentEvent {
  if (raw.type === 'usage') {
    const usage = normalizeTokenUsage(raw.usage);
    return {
      type: 'usage',
      usage: usage ?? { input: 0, output: 0, total: 0, model: 'unknown' },
    };
  }
  return raw as unknown as AgentEvent;
}

/** @internal Normalize raw Rust AgentResponse wire object. */
export function normalizeAgentResponse(raw: Record<string, unknown>): AgentResponse {
  return {
    ok: Boolean(raw.ok),
    status: (raw.status as AgentRunStatus) ?? 'failed',
    adapter: typeof raw.adapter === 'string' ? raw.adapter : 'unknown',
    ...(typeof raw.model === 'string' ? { model: raw.model } : {}),
    text: typeof raw.text === 'string' ? raw.text : '',
    exitCode: typeof raw.exitCode === 'number' ? raw.exitCode : null,
    durationMs: typeof raw.durationMs === 'number' ? raw.durationMs : 0,
    ...(typeof raw.queueDelayMs === 'number' ? { queueDelayMs: raw.queueDelayMs } : {}),
    ...(typeof raw.timeoutAxis === 'string' ? { timeoutAxis: raw.timeoutAxis as TimeoutAxis } : {}),
    usage: normalizeTokenUsage(raw.usage),
    ...(typeof raw.costUsd === 'number' ? { costUsd: raw.costUsd } : {}),
    toolCalls: Array.isArray(raw.toolCalls) ? (raw.toolCalls as AgentToolCallSummary[]) : [],
    ...(raw.error && typeof raw.error === 'object' ? { error: raw.error as AgentErrorDetail } : {}),
    stderr: typeof raw.stderr === 'string' ? raw.stderr : '',
    ...(typeof raw.rawStdout === 'string' ? { rawStdout: raw.rawStdout } : {}),
    ...(raw.providerMeta && typeof raw.providerMeta === 'object'
      ? { providerMeta: raw.providerMeta as Record<string, unknown> }
      : {}),
  };
}
