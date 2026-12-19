import type { MonotonicTimeoutAxis } from '../process/three-axis-timeout.js';
import type { CopilotContextTier, CopilotEffortLevel } from '../backend/contract.js';

/**
 * Generic agent runtime types.
 *
 * These types are framework-agnostic — they use `string` for the agent field
 * so downstream consumers can narrow to their own agent name union.
 */

/** An invocation request for an agent. */
export interface AgentInvocation {
  /** Which agent to launch. */
  agent: string;
  /** The work item identifier. */
  workItemId: string;
  /** Current pipeline phase. */
  phase: number;
  /** Optional session ID (for Implementation phase). */
  sessionId?: string;
  /** Path to the context JSON file the agent should read. */
  contextPath: string;
  /** Expected output path(s). */
  outputPath: string;
  /** Timeout in ms (overrides default). */
  timeout?: number;
  /** Override the model for this invocation (for per-invocation routing, A/B testing, or fallback). */
  modelOverride?: string;
  effort?: CopilotEffortLevel;
  addDirs?: readonly string[];
  copilot?: {
    promptTransport?: 'argv' | 'stdin';
    context?: CopilotContextTier;
    availableTools?: readonly string[];
    allowTools?: readonly string[];
  };
  /** MCP servers to forward to the agent CLI subprocess. Key = server name, value = backend-specific server config. */
  mcpServers?: Record<string, Record<string, unknown>>;
  /** Inline prompt text. When provided, overrides the default context-file prompt (and skips `--agent` on Copilot). */
  prompt?: string;
  /** Optional system prompt instructions appended/prepended to the invocation. */
  systemPrompt?: string;
  /** Separator used when combining `systemPrompt` and `prompt` on backends without a separate system-prompt CLI flag (defaults to `'\n\n'`). */
  promptSeparator?: string;
  /** Copilot CLI `--excluded-tools` entries to exclude from the model's tool list. */
  excludedTools?: string[];
  /** Per-invocation built-in tool allowlist (Claude CLI `--tools`). */
  builtInTools?: string[];
  /** Per-invocation allowed tools (Claude CLI `--allowedTools`). */
  allowedTools?: string[];
  /** Per-invocation disallowed tools (Claude CLI `--disallowedTools`). */
  disallowedTools?: string[];
  /** Per-invocation strict MCP config override (Claude CLI `--strict-mcp-config`). */
  strictMcpConfig?: boolean;
  /** Per-invocation deny tool rules (Copilot CLI `--deny-tool`). */
  denyTools?: string[];
}

/** Detailed token usage split by input/output tokens and model. */
export interface TokenUsageDetail {
  /** Total input tokens (fresh + cached read + cached write). */
  input: number;
  /** Explicitly measured uncached input (subset of `input`); absent when only inclusive input was reported. */
  freshInput?: number;
  /** Output / completion tokens. */
  output: number;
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

/** Result of an agent invocation. */
export interface AgentResult {
  /** Which agent was invoked. */
  agent: string;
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
  /** Token usage (parsed from output if available), or null if not reported. */
  tokenUsage: TokenUsageDetail | number | null;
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

/** A discrete unit of work within an agent session. */
export interface AgentStep {
  /** Unique step ID (e.g. "session-001-step-001"). */
  id: string;
  /** Human-readable step name. */
  name: string;
  /** Description of what this step changes and why. */
  description: string;
  /** Source files to modify or create. */
  files: string[];
  /** Complexity estimate for this step. */
  complexity: 'simple' | 'moderate' | 'complex';
  /** Testable acceptance criteria. */
  acceptanceCriteria: string[];
}

/** A single code-writer agent invocation, containing an ordered list of steps. */
export interface AgentSession {
  /** Unique session ID (e.g. "session-001"). */
  id: string;
  /** Short human-readable label. */
  name: string;
  /** Why these steps are grouped together. */
  rationale: string;
  /** Session IDs that must complete before this session starts. */
  dependencies: string[];
  /** Ordered steps to execute within this session. */
  steps: AgentStep[];
  /** Whether to launch a test-writer for this session. Defaults to true. Set to false for sessions that produce no directly testable logic (e.g., docs-only, config-only, lockfile, type-definition-only). */
  testable?: boolean;
}

/** Result of a quality gate evaluation. */
export interface GateResult {
  status: 'pass' | 'warn' | 'fail';
  warnings: string[];
  errors: string[];
}

/** Phase result. */
export interface PhaseResult {
  phase: number;
  phaseName: string;
  success: boolean;
  duration: number;
  tokenUsage: TokenUsageDetail | number | null;
  outputPath?: string;
  error?: string;
  gateResult?: GateResult;
}

/** Agent context file structure written before launching an agent.
 *
 *  `TPayload` defaults to `Record<string, unknown>`.
 *  Narrow it to a phase-specific input type (e.g. `AgentContext<AnalysisInput>`)
 *  for compile-time safety on `payload`. */
export interface AgentContext<TPayload = Record<string, unknown>> {
  agent: string;
  workItemId: string;
  projectName: string;
  repository: string;
  worktreePath: string;
  phase: number;
  sessionId?: string;
  config: {
    commands: {
      install?: string;
      build?: string;
      test?: string;
      lint?: string;
    };
  };
  inputFiles: string[];
  outputPath: string;
  /** Typed payload — per-phase structured input passed to the agent.
   *  When `TPayload` is narrowed, this field is fully typed at compile time. */
  payload?: TPayload;
  outputSchema?: Record<string, unknown>;
}
