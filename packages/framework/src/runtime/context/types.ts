import type { MonotonicTimeoutAxis } from '../process/three-axis-timeout.js';
import type { CopilotContextTier, CopilotEffortLevel } from '../backend/contract.js';

/**
 * Portable tool-access policy for an agent invocation.
 * Each backend maps applicable fields to its native CLI flags.
 */
export interface ToolPolicy {
  /** Tools explicitly allowed for this invocation (e.g. Copilot `--allow-tool`, Claude `--allowedTools`). */
  readonly allow?: readonly string[];
  /** Tools explicitly denied for this invocation (e.g. Copilot `--deny-tool`, Claude `--disallowedTools`). */
  readonly deny?: readonly string[];
  /** Built-in tool allowlist (e.g. Claude `--tools`, Copilot `--available-tools`). */
  readonly builtIn?: readonly string[];
  /** Tools excluded from the model's tool list (e.g. Copilot `--excluded-tools`). */
  readonly exclude?: readonly string[];
}

/** Optional backend-specific per-invocation overrides. */
export interface AgentBackendInvocationOptions {
  readonly copilot?: {
    readonly promptTransport?: 'argv' | 'stdin';
    readonly context?: CopilotContextTier;
  };
  readonly claude?: {
    readonly strictMcpConfig?: boolean;
  };
  readonly [backendName: string]: Readonly<Record<string, unknown>> | undefined;
}

/**
 * Generic invocation request for an agent.
 * Parameterize `TAgent` to narrow `agent` to an application-specific agent name union.
 */
export interface AgentInvocation<TAgent extends string = string> {
  /** Which agent to launch. */
  agent: TAgent;
  /** The work item identifier. */
  workItemId: string;
  /** Current pipeline phase. */
  phase: number;
  /** Optional session ID. */
  sessionId?: string;
  /** Path to the context JSON file the agent should read. */
  contextPath: string;
  /** Expected output path(s). */
  outputPath: string;
  /** Timeout in ms (overrides default). */
  timeout?: number;
  /** Override the model for this invocation (for per-invocation routing, A/B testing, or fallback). */
  modelOverride?: string;
  /** Optional reasoning effort level. */
  effort?: CopilotEffortLevel;
  /** Additional directories granted to the agent CLI (`--add-dir`). */
  addDirs?: readonly string[];
  /** MCP servers to forward to the agent CLI subprocess. Key = server name, value = backend-specific server config. */
  mcpServers?: Record<string, Record<string, unknown>>;
  /** Inline prompt text. When provided, overrides the default context-file prompt. */
  prompt?: string;
  /** Optional system prompt instructions appended/prepended to the invocation. */
  systemPrompt?: string;
  /** Separator used when combining `systemPrompt` and `prompt` on backends without a separate system-prompt CLI flag (defaults to `'\n\n'`). */
  promptSeparator?: string;
  /** Portable per-invocation tool allow/deny/built-in/exclude policy. */
  toolPolicy?: ToolPolicy;
  /** Backend-specific invocation overrides that do not map to portable fields. */
  backendOptions?: AgentBackendInvocationOptions;
}

/** Detailed token usage split by input/output tokens and model. */
export interface TokenUsageDetail {
  /** Total input tokens (fresh + cached read + cached write). */
  input: number;
  /** Explicitly measured uncached input (subset of `input`); absent when only inclusive input was reported. */
  freshInput?: number;
  /** Output / completion tokens. */
  output: number;
  /** Aggregate total when only an unsplit total estimate was parsed from plain text. */
  total?: number;
  model: string;
  /** Cached input tokens read from prompt cache (subset of `input`). */
  cachedInput?: number;
  /** Input tokens written to prompt cache (subset of `input`). */
  cacheWriteInput?: number;
  /** Reasoning / thinking tokens when reported separately. */
  reasoning?: number;
  /** Model splits sum to aggregate input, output and cache subsets; `unknown` is unattributed usage. */
  byModel?: Record<string, { input: number; output: number; cachedInput?: number; cacheWriteInput?: number }>;
  /** Accuracy status of the reported token usage. */
  status?: 'complete' | 'partial' | 'estimated';
}

export type AgentTerminal =
  | { status: 'complete'; content: string }
  | { status: 'incomplete' | 'error' };

/**
 * Result of an agent invocation.
 * Parameterize `TAgent` to narrow `agent` to an application-specific agent name union.
 */
export interface AgentResult<TAgent extends string = string> {
  /** Which agent was invoked. */
  agent: TAgent;
  /** Whether the agent completed successfully. */
  success: boolean;
  /** Process exit code. */
  exitCode: number | null;
  /** Whether the agent was killed due to timeout. */
  timedOut: boolean;
  /** Which monotonic timeout axis fired when `timedOut` is true (e.g. via sandbox 3-axis timeout). */
  timeoutAxis?: MonotonicTimeoutAxis;
  /** Whether the agent invocation was cancelled via AbortSignal. */
  cancelled?: boolean;
  /** Duration in ms. */
  duration: number;
  /** Time spent waiting on the shared launch gate / invocation pacing before starting the process, in ms. */
  queueDelayMs?: number;
  /** Full stdout from the agent process (reconstructed assistant text for JSONL backends). */
  stdout: string;
  terminal?: AgentTerminal;
  observedModel?: string;
  providerCostUsd?: number;
  /** Raw unparsed stdout when the backend emitted structured JSONL events. */
  rawStdout?: string;
  /** Full stderr from the agent process. */
  stderr: string;
  /** Structured token usage (parsed from output if available), or null if not reported. */
  tokenUsage: TokenUsageDetail | null;
  /** Provenance of `tokenUsage` when known. */
  tokenUsageSource?: 'usage-file' | 'jsonl' | 'json-envelope' | 'text' | 'none';
  /** Estimated premium requests consumed (Copilot CLI only). */
  premiumRequests?: number;
  /** Normalized tool calls observed from structured backend output, when available. */
  toolCalls?: Array<{ name: string; status: string }>;
  /** Raw parsed structured events emitted by the backend (e.g., Copilot JSONL), when available. */
  events?: readonly Record<string, unknown>[];
  /** Path to the output file(s) the agent produced. */
  outputPath: string;
  /** Whether the expected output file exists. */
  outputExists: boolean;
  /** Error message if the agent failed. */
  error?: string;
  /** Classified transient failure kind when the invocation failed due to rate limiting or transport errors. */
  failureKind?: 'rate-limit' | 'transport';
  /** Suggested retry delay in ms parsed from rate-limit / transient error output, if available. */
  retryAfterMs?: number;
}
