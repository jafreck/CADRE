import type { AgentInvocation, AgentResult } from '../context/types.js';
import type { LoggerLike } from '../../core/logger.js';
import type { SandboxExecutor } from '../sandbox/types.js';
import type { CommandExecutor } from '../types.js';
import type { AgentLogMetadata } from '../logs/agent-log-stream.js';

export type { LoggerLike };

export type BackendOptions = Record<string, unknown>;

export type CopilotEffortLevel = 'none' | 'minimal' | 'low' | 'medium' | 'high' | 'xhigh' | 'max';

export type CopilotContextTier = 'default' | 'long_context' | (string & {});

export interface CopilotBackendOptions extends BackendOptions {
  cliCommand?: string;
  agentDir?: string;
  costOverrides?: Record<string, unknown>;
  /** Pass --effort to the Copilot CLI. When omitted, the CLI default is used. */
  effort?: CopilotEffortLevel;
  /** Pass --allow-all-tools to the Copilot CLI. Must be explicitly enabled. */
  allowAllTools?: boolean;
  /** Pass --allow-all-paths to the Copilot CLI. Must be explicitly enabled. */
  allowAllPaths?: boolean;
  /** Pass --no-custom-instructions to the Copilot CLI. */
  noCustomInstructions?: boolean;
  /** Pass --disable-builtin-mcps to the Copilot CLI. */
  disableBuiltinMcps?: boolean;
  /** Pass --context <tier> to the Copilot CLI. */
  context?: CopilotContextTier;
  /**
   * How `invocation.excludedTools` is formatted into CLI flags.
   * `'repeated'` (default) emits `--excluded-tools=<tool>` per entry;
   * `'csv'` emits a single `--excluded-tools=a,b,c` flag.
   */
  excludedToolsFormat?: 'repeated' | 'csv';
  /**
   * When true, disable plain-text regex token-usage fallbacks and return
   * `tokenUsage: null` with `tokenUsageSource: 'none'` when structured usage is absent.
   */
  structuredUsageOnly?: boolean;
}

export interface ClaudeBackendOptions extends BackendOptions {
  cliCommand?: string;
  agentDir?: string;
  /** Comma-separated tool names for --allowedTools. When omitted, --allowedTools is not passed. */
  allowedTools?: string;
  /** Pass --strict-mcp-config to the Claude CLI. */
  strictMcpConfig?: boolean;
  /**
   * How `invocation.mcpServers` is serialized for `--mcp-config`.
   * `'bare'` (default) passes one `--mcp-config '{"<name>":...}'` flag per server;
   * `'wrapped'` passes a single `--mcp-config '{"mcpServers":{...}}'` flag.
   */
  mcpConfigFormat?: 'bare' | 'wrapped';
  /**
   * When true, disable plain-text regex token-usage fallbacks and return
   * `tokenUsage: null` with `tokenUsageSource: 'none'` when structured usage is absent.
   */
  structuredUsageOnly?: boolean;
}

export type DeepSeekHarnessApprovalPolicy = 'ask' | 'never';

export interface DeepSeekHarnessBackendOptions extends BackendOptions {
  /** DSH executable. Defaults to `dsh`. */
  cliCommand?: string;
  /** DSH profile to boot. Defaults to `headless`. */
  profile?: string;
  /** Directory containing plain `{agent}.md` CADRE role instructions. Defaults to `agents`. */
  agentDir?: string;
  /** Permission preset forwarded as `--permission-mode`. Defaults to `workspace-write`. */
  permissionMode?: string;
  /** Approval behavior forwarded as `--approval-policy`. Defaults to `never` for unattended runs. */
  approvalPolicy?: DeepSeekHarnessApprovalPolicy;
  /** DSH provider route used when a model override is supplied. Defaults to `deepseek-official`. */
  provider?: string;
  /** DSH model id. When omitted, the active DSH profile's model selection is used. */
  model?: string;
  /** DSH reasoning effort, applied with a model override. */
  reasoningEffort?: string;
  /** Extra DSH arguments inserted before CADRE's managed arguments. */
  extraArgs?: string[];
  /**
   * When true, disable plain-text regex token-usage fallbacks and return
   * `tokenUsage: null` with `tokenUsageSource: 'none'` when structured usage is absent.
   */
  structuredUsageOnly?: boolean;
}

/** Short alias for {@link DeepSeekHarnessBackendOptions}. */
export type DshBackendOptions = DeepSeekHarnessBackendOptions;

export type AntigravityMode = 'accept-edits' | 'auto' | 'plan';

export type AntigravityOutputFormat = 'json' | 'stream-json';

export type AntigravityEffortLevel = 'none' | 'low' | 'medium' | 'high' | 'xhigh' | 'max';

export interface AntigravityBackendOptions extends BackendOptions {
  /** Antigravity CLI executable. Defaults to `agy`. */
  cliCommand?: string;
  /** Directory containing plain `{agent}.md` CADRE role instructions. Defaults to `agents`. */
  agentDir?: string;
  /** Headless output format forwarded as `--output-format`. Defaults to `json`. */
  outputFormat?: AntigravityOutputFormat;
  /** Agent execution mode forwarded as `--mode`. When omitted, CLI default is used. */
  mode?: AntigravityMode;
  /** Antigravity model id. When omitted, the CLI's default model is used. */
  model?: string;
  /** Reasoning effort forwarded as `--effort`. */
  effort?: AntigravityEffortLevel;
  /** Run inside Antigravity's terminal sandbox (`--sandbox`). */
  sandbox?: boolean;
  /** Pass `--dangerously-skip-permissions` for unattended execution. */
  dangerouslySkipPermissions?: boolean;
  /** Pass `--disable-slash-commands` to disable slash command/skill expansion in print mode. */
  disableSlashCommands?: boolean;
  /** Pass `--no-server` to run with an embedded language server instead of a shared CLI server. */
  noServer?: boolean;
  /** Optional headless timeout duration forwarded as `--print-timeout` (e.g. `10m`, `300s`). */
  printTimeout?: string;
  /** Extra CLI arguments inserted before CADRE's managed arguments. */
  extraArgs?: string[];
  /**
   * When true, disable plain-text token-usage fallbacks and return
   * `tokenUsage: null` with `tokenUsageSource: 'none'` when structured usage is absent.
   */
  structuredUsageOnly?: boolean;
}

export interface BackendAgentConfig {
  backend: string;
  model?: string;
  timeout?: number;
  backends?: Record<string, BackendOptions | undefined>;
  copilot?: CopilotBackendOptions;
  claude?: ClaudeBackendOptions;
  deepseek?: DeepSeekHarnessBackendOptions;
  antigravity?: AntigravityBackendOptions;
}

export interface BackendRuntimeConfig {
  agent: BackendAgentConfig;
  environment: {
    extraPath: string[];
  };
}

export interface InvocationFallback {
  readonly reason: 'unsupported-usage-output-file';
  readonly message: string;
}

export type PhysicalInvocationEvent = {
  readonly reason: 'initial' | InvocationFallback['reason'];
} & (
  | { phase: 'before' }
  | { phase: 'after'; result: AgentResult; fallback?: InvocationFallback }
  | { phase: 'error'; cause: unknown }
);

/** Optional per-invocation runtime controls (streaming, cancellation, sandboxing, timeouts, log metadata). */
export interface AgentInvocationOptions {
  env?: Readonly<Record<string, string | undefined>>;
  onInvocation?: (event: PhysicalInvocationEvent) => void | Promise<void>;
  /** Called with each stdout/stderr chunk as it streams from the subprocess. */
  onData?: (chunk: string, stream: 'stdout' | 'stderr') => void;
  /** Optional AbortSignal to cancel the running agent subprocess. */
  signal?: AbortSignal;
  /** Optional unified command executor (e.g. HostSession, SandboxSession, DockerSession). */
  executor?: CommandExecutor;
  /** Optional OS-confinement executor; when provided, CLI backends run via `sandbox.exec()` with `profile: 'online-agent'`. */
  sandbox?: SandboxExecutor;
  /** Explicit writable directory roots passed to `sandbox.exec()` (pass `[]` for read-only roles). */
  writableRoots?: readonly string[];
  /** Explicit read-only directory roots passed to `sandbox.exec()`. */
  readableRoots?: readonly string[];
  /** Monotonic inactivity timeout (ms) forwarded to `sandbox.exec()`. */
  inactivityTimeoutMs?: number;
  /** Monotonic progress timeout (ms) forwarded to `sandbox.exec()`. */
  progressTimeoutMs?: number;
  /** Optional predicate identifying stdout/stderr chunks that count as meaningful progress for `sandbox.exec()`. */
  isProgressChunk?: (chunk: string, stream: 'stdout' | 'stderr') => boolean;
  /** Optional explicit invocation ID used for `AgentLogStreamWriter` filenames when `agentLogDir` is configured. */
  logInvocationId?: string;
  /** Optional metadata overrides merged into `AgentLogMetadata` when `agentLogDir` is configured. */
  logMeta?: Partial<Omit<AgentLogMetadata, 'id' | 'status' | 'logFile'>>;
}

/** Input passed to a backend's worktree agent-file formatter. */
export interface AgentFileTemplateInput {
  /** Base role name without extension (e.g. `'code-writer'`). */
  readonly agentName: string;
  /** Human-readable display name (e.g. `'Code Writer'`). */
  readonly displayName: string;
  /** One-line description of the agent's role. */
  readonly description: string;
  /** Expanded markdown template body (partials already substituted). */
  readonly body: string;
}

/** Formatted agent instruction file emitted into the shared worktree cache. */
export interface FormattedAgentFile {
  readonly fileName: string;
  readonly content: string;
}

/** Spec describing how a backend expects agent instruction files synced into a worktree. */
export interface AgentBackendAgentFilesSpec {
  /** Worktree-relative directory where symlinked agent files are placed (e.g. `'.github/agents'`). */
  readonly destRelDir: string;
  /** Render a plain `{agentName}.md` template into the backend's worktree file format. */
  formatFile(input: AgentFileTemplateInput): FormattedAgentFile;
}

/** Spec describing where a backend reads workspace MCP server configuration. */
export interface AgentBackendMcpConfigSpec {
  /** Worktree-relative path to the MCP config JSON file (e.g. `'.github/copilot/mcp.json'`). */
  readonly relPath: string;
}

/** Worktree filesystem conventions owned by a backend. */
export interface AgentBackendWorkspaceSpec {
  /** Worktree-relative directory patterns excluded from git commits and treated as runtime artifacts. */
  readonly excludeDirs: readonly string[];
  /** Optional agent-file cache & symlink layout. Omit when the backend reads role files directly. */
  readonly agentFiles?: AgentBackendAgentFilesSpec;
  /** Optional workspace MCP config file path. */
  readonly mcpConfig?: AgentBackendMcpConfigSpec;
}

/** Accumulated text segment emitted by a backend log event formatter. */
export interface AgentOutputMessageSegment {
  readonly kind: 'message';
  messageId?: string;
  deltaText: string;
  finalText?: string;
}

/** Output segment produced while formatting a raw agent stdout stream. */
export type AgentOutputSegment =
  | { readonly kind: 'line'; readonly text: string }
  | AgentOutputMessageSegment;

/** Shared mutable state passed to backend log event formatters across lines in one stream. */
export interface AgentOutputFormatContext {
  readonly toolCallNameById: Map<string, string>;
  readonly messageSegmentsById: Map<string, AgentOutputMessageSegment>;
  readonly segments: AgentOutputSegment[];
  readonly state: Map<string, unknown>;
}

/**
 * Backend-specific formatter for one parsed JSON line emitted on an agent's stdout stream.
 * Returns `true` when the event belonged to this backend and was handled.
 */
export type AgentOutputEventFormatter = (
  parsed: Record<string, unknown>,
  rawLine: string,
  context: AgentOutputFormatContext,
) => boolean;

/** Predicate determining whether one parsed JSON stdout event represents meaningful progress. */
export type AgentProgressEventPredicate = (parsed: Record<string, unknown>) => boolean;

/**
 * Static descriptor capturing a backend's capabilities, defaults, worktree
 * conventions, and log event formatter so the rest of the runtime never
 * branches on backend names.
 */
export interface AgentBackendDescriptor {
  /** Canonical lowercase backend identifier (e.g. `'copilot'`, `'claude'`, `'deepseek'`, `'antigravity'`). */
  readonly name: string;
  /** Default CLI executable name when none is explicitly configured. */
  readonly defaultCliCommand?: string;
  /** Default agent instruction directory when none is explicitly configured. */
  readonly defaultAgentDir?: string;
  /**
   * Whether the backend uses the top-level `config.agent.model` fallback when no
   * backend-specific model is configured. Defaults to `true`.
   */
  readonly usesGenericModel?: boolean;
  /** Resolve the backend's configured model for logging/metadata from runtime config. */
  resolveConfiguredModel?(config: BackendRuntimeConfig): string | undefined;
  /** Resolve the backend's configured CLI command from runtime config. */
  resolveCliCommand?(config: BackendRuntimeConfig): string | undefined;
  /** Resolve the backend's configured agent instruction directory from runtime config. */
  resolveAgentDir?(config: BackendRuntimeConfig): string | undefined;
  /** Worktree directory exclusions, agent-file sync layout, and MCP config path. */
  readonly workspace?: AgentBackendWorkspaceSpec;
  /** Optional formatter converting this backend's structured JSON events into human-readable log lines. */
  readonly formatOutputEvent?: AgentOutputEventFormatter;
  /** Optional predicate identifying structured JSON stdout events that count as progress for `progressTimeoutMs`. */
  readonly isProgressEvent?: AgentProgressEventPredicate;
}

export interface AgentBackend {
  readonly name: string;
  /** Optional descriptor exposing backend capabilities, defaults, and worktree conventions. */
  readonly descriptor?: AgentBackendDescriptor;
  /** Optional configured default model used for log metadata (distinguishes explicit `undefined` from absent). */
  getDefaultModel?(): string | undefined;
  init(): Promise<void>;
  invoke<TAgent extends string = string>(
    invocation: AgentInvocation<TAgent>,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult<TAgent>>;
}

export type BackendFactory = (config: BackendRuntimeConfig, logger: LoggerLike) => AgentBackend;

const BUILTIN_OPTION_KEYS: Readonly<
  Record<string, keyof Pick<BackendAgentConfig, 'copilot' | 'claude' | 'deepseek' | 'antigravity'>>
> = {
  copilot: 'copilot',
  claude: 'claude',
  deepseek: 'deepseek',
  antigravity: 'antigravity',
};

export function normalizeAgentBackendName(name: string): string {
  return name.trim().toLowerCase();
}

export function ensureValidAgentBackendName(name: string, context: string): string {
  const normalized = normalizeAgentBackendName(name);
  if (!normalized) {
    throw new Error(`Agent backend ${context} must be a non-empty string.`);
  }
  return normalized;
}

function assertBackendOptionsShape(backendName: string, source: string, options: unknown): asserts options is BackendOptions {
  if (options === undefined) {
    return;
  }
  if (options === null || Array.isArray(options) || typeof options !== 'object') {
    throw new Error(`Agent backend "${backendName}" ${source} options must be an object when provided.`);
  }
}

export function getAgentBackendOptions<TOptions extends object = BackendOptions>(
  config: BackendRuntimeConfig,
  backendName: string,
): TOptions | undefined {
  const normalizedName = ensureValidAgentBackendName(backendName, 'name');
  const explicit = config.agent.backends?.[normalizedName];
  const builtinKey = Object.prototype.hasOwnProperty.call(BUILTIN_OPTION_KEYS, normalizedName)
    ? BUILTIN_OPTION_KEYS[normalizedName]
    : undefined;
  const builtin = builtinKey ? config.agent[builtinKey] : undefined;

  assertBackendOptionsShape(normalizedName, 'generic', explicit);
  assertBackendOptionsShape(normalizedName, 'built-in', builtin);

  if (explicit && builtin) {
    return { ...builtin, ...explicit } as TOptions;
  }

  return (explicit ?? builtin) as TOptions | undefined;
}
