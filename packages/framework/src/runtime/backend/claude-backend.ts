import type { AgentInvocation, AgentResult, AgentTerminal, TokenUsageDetail } from '../context/types.js';
import { hasCounters, readCounters, readFreshAggregate, usageDetail, type Evidence } from './usage-counters.js';
import {
  getAgentBackendOptions,
  type AgentBackend,
  type AgentBackendDescriptor,
  type AgentInvocationOptions,
  type AgentOutputEventFormatter,
  type BackendRuntimeConfig,
  type ClaudeBackendOptions,
  type LoggerLike,
} from './contract.js';
import {
  classifyTransientFailure,
  isRecord,
  parsePlainTextTokenUsage,
  readFiniteNumber,
  runCliInvocation,
} from './cli-runner.js';
import { extractErrorMessage } from './log-formatter.js';

/** Parsed result of a Claude CLI `--output-format json` envelope. */
export interface ParsedClaudeJsonEnvelope {
  terminal: AgentTerminal;
  observedModel?: string;
  providerCostUsd?: number;
  /** Extracted assistant response text from `result`, when present. */
  result?: string;
  /** True when the envelope signals an error (`is_error === true` or `subtype === 'error'`). */
  isError: boolean;
  /** Error message extracted from the envelope when `isError` is true. */
  errorMessage?: string;
  /** Structured token usage parsed from `usage`, or null when absent. */
  tokenUsage: TokenUsageDetail | null;
  /** Resolved model identifier. */
  model?: string;
}

/**
 * Parse a Claude CLI `--output-format json` stdout envelope.
 *
 * Extracts `result` text, detects `is_error === true || subtype === 'error'`,
 * and converts `usage` into a structured `TokenUsageDetail` (with `input` equal
 * to fresh + cache-read + cache-write input tokens).
 */
export function parseClaudeJsonEnvelope(
  stdout: string,
  fallbackModel?: string,
): ParsedClaudeJsonEnvelope | null {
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
    'result' in parsed
    || 'usage' in parsed
    || 'modelUsage' in parsed
    || 'is_error' in parsed
    || 'subtype' in parsed
    || parsed['type'] === 'result';
  if (!hasEnvelopeField) return null;

  const isError =
    parsed['is_error'] === true
    || parsed['subtype'] === 'error'
    || (typeof parsed['subtype'] === 'string' && parsed['subtype'].startsWith('error_'));

  const resultText = typeof parsed['result'] === 'string' ? parsed['result'] : undefined;
  const cost = readFiniteNumber(parsed, ['total_cost_usd']);
  let terminal: AgentTerminal = { status: 'incomplete' };
  if (isError || parsed.error) {
    terminal = { status: 'error' };
  } else if ((parsed.type === undefined || parsed.type === 'result')
    && (parsed.subtype === undefined || parsed.subtype === 'success')
    && (parsed.is_error === undefined || parsed.is_error === false)
    && resultText !== undefined) {
    terminal = { status: 'complete', content: resultText };
  }
  const errorMessage = isError
    ? (resultText?.trim() || (typeof parsed['error'] === 'string' ? parsed['error'].trim() : undefined))
    : undefined;

  const models = new Map<string, Evidence>();
  if (isRecord(parsed['modelUsage'])) {
    for (const [name, usage] of Object.entries(parsed['modelUsage'])) {
      models.set(name || 'unknown', readCounters(usage, true));
    }
  }
  const reportedModel = typeof parsed['model'] === 'string' && parsed['model'].trim() || undefined;
  const measuredModels = [...models].filter(([, row]) => hasCounters(row));
  const resolvedModel = reportedModel ?? (measuredModels.length > 1 ? 'mixed' : measuredModels[0]?.[0])
    ?? fallbackModel ?? 'unknown';
  const tokenUsage = usageDetail(readFreshAggregate(parsed['usage'], models, true), models, resolvedModel, true);

  return {
    terminal,
    ...(reportedModel ? { observedModel: reportedModel } : {}),
    ...(cost !== undefined && cost >= 0 ? { providerCostUsd: cost } : {}),
    ...(resultText !== undefined ? { result: resultText } : {}),
    isError,
    ...(errorMessage !== undefined ? { errorMessage } : {}),
    tokenUsage,
    model: resolvedModel,
  };
}

/**
 * Format Claude CLI JSON envelope `result` events into human-readable log segments.
 */
export const formatClaudeOutputEvent: AgentOutputEventFormatter = (parsed, _rawLine, context) => {
  const type = typeof parsed['type'] === 'string' ? parsed['type'] : '';
  if (type !== 'result') return false;

  const data = isRecord(parsed['data']) ? parsed['data'] : parsed;
  const resultText =
    typeof parsed['result'] === 'string'
      ? parsed['result']
      : typeof data['result'] === 'string'
        ? data['result']
        : '';
  if (resultText.trim()) {
    context.segments.push({ kind: 'line', text: resultText });
  } else if (parsed['is_error'] === true) {
    const errMsg = extractErrorMessage(parsed['error']) ?? extractErrorMessage(data['error']);
    if (errMsg) {
      context.segments.push({ kind: 'line', text: `[error] ${errMsg}` });
    }
  }
  return true;
};

/** Descriptor encapsulating Anthropic Claude CLI conventions and log formatting. */
export const claudeBackendDescriptor: AgentBackendDescriptor = {
  name: 'claude',
  defaultCliCommand: 'claude',
  defaultAgentDir: 'agents',
  resolveConfiguredModel: (config) => config.agent.model,
  resolveCliCommand: (config) =>
    getAgentBackendOptions<ClaudeBackendOptions>(config, 'claude')?.cliCommand?.trim() || 'claude',
  resolveAgentDir: (config) =>
    getAgentBackendOptions<ClaudeBackendOptions>(config, 'claude')?.agentDir,
  workspace: {
    excludeDirs: ['.claude/agents/'],
    agentFiles: {
      destRelDir: '.claude/agents',
      formatFile: ({ agentName, displayName, description, body }) => {
        const frontmatter = [
          '---',
          `name: ${displayName}`,
          `description: "${description.replace(/"/g, '\\"')}"`,
          '---',
          '',
        ].join('\n');
        return {
          fileName: `${agentName}.md`,
          content: frontmatter + body,
        };
      },
    },
    mcpConfig: {
      relPath: '.claude/settings.local.json',
    },
  },
  formatOutputEvent: formatClaudeOutputEvent,
};

/**
 * Backend that invokes agents via the Anthropic Claude CLI.
 */
export class ClaudeBackend implements AgentBackend {
  readonly name = 'claude';
  readonly descriptor = claudeBackendDescriptor;

  private readonly cliCommand: string;
  private readonly defaultTimeout: number;
  private readonly defaultModel: string | undefined;
  private readonly allowedTools: string | undefined;
  private readonly strictMcpConfig: boolean;
  private readonly mcpConfigFormat: 'bare' | 'wrapped';
  private readonly structuredUsageOnly: boolean;

  constructor(
    private readonly config: BackendRuntimeConfig,
    private readonly logger: LoggerLike,
  ) {
    const options = getAgentBackendOptions<ClaudeBackendOptions>(config, this.name);
    this.cliCommand = options?.cliCommand?.trim() || 'claude';
    this.defaultTimeout = config.agent.timeout ?? 120_000;
    this.defaultModel = config.agent.model;
    this.allowedTools = options?.allowedTools;
    this.strictMcpConfig = options?.strictMcpConfig ?? false;
    this.mcpConfigFormat = options?.mcpConfigFormat ?? 'bare';
    this.structuredUsageOnly = options?.structuredUsageOnly ?? false;
  }

  getDefaultModel(): string | undefined {
    return this.defaultModel;
  }

  async init(): Promise<void> {
    this.logger.debug(`ClaudeBackend initialized (cli: ${this.cliCommand})`);
  }

  async invoke<TAgent extends string = string>(
    invocation: AgentInvocation<TAgent>,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult<TAgent>> {
    const prompt = invocation.prompt ?? `Read your context file at: ${invocation.contextPath}`;
    const args = ['-p', prompt];
    const policy = invocation.toolPolicy;
    const claudeOpts = invocation.backendOptions?.claude;

    if (invocation.systemPrompt) {
      args.push('--append-system-prompt', invocation.systemPrompt);
    }
    if (invocation.effort) args.push('--effort', invocation.effort);
    for (const dir of invocation.addDirs ?? []) args.push('--add-dir', dir);
    if (policy?.builtIn !== undefined) {
      if (policy.builtIn.length === 0) {
        throw new RangeError('toolPolicy.builtIn must not be empty when specified');
      }
      args.push('--tools', policy.builtIn.join(','));
    }
    if (policy?.allow !== undefined) {
      if (policy.allow.length > 0) {
        args.push('--allowedTools', policy.allow.join(','));
      }
    } else if (this.allowedTools) {
      args.push('--allowedTools', this.allowedTools);
    }
    if (policy?.deny && policy.deny.length > 0) {
      args.push('--disallowedTools', policy.deny.join(','));
    }
    if (claudeOpts?.strictMcpConfig ?? this.strictMcpConfig) {
      args.push('--strict-mcp-config');
    }

    args.push('--output-format', 'json');
    const model = invocation.modelOverride ?? this.defaultModel;
    if (model) {
      args.push('--model', model);
    }
    if (invocation.mcpServers && Object.keys(invocation.mcpServers).length > 0) {
      if (this.mcpConfigFormat === 'wrapped') {
        args.push('--mcp-config', JSON.stringify({ mcpServers: invocation.mcpServers }));
      } else {
        for (const [name, cfg] of Object.entries(invocation.mcpServers)) {
          args.push('--mcp-config', JSON.stringify({ [name]: cfg }));
        }
      }
    }
    const timeout = invocation.timeout ?? this.defaultTimeout;

    return runCliInvocation<unknown, TAgent>({
      cliCommand: this.cliCommand,
      args,
      invocation,
      worktreePath,
      config: this.config,
      logger: this.logger,
      backendName: 'claude',
      timeout,
      options,
      effectiveModel: model,
      parseResult: (r) => {
        const envelope = parseClaudeJsonEnvelope(r.stdout, model);
        if (envelope) {
          const success = r.exitCode === 0 && !r.timedOut && !envelope.isError;
          const error = success
            ? undefined
            : (envelope.errorMessage || r.stderr.trim() || `Exit code: ${r.exitCode}`);
          const transient = success
            ? {}
            : classifyTransientFailure(r.stderr, undefined, envelope.errorMessage);
          const usageParsed = envelope.tokenUsage
            ? { tokenUsage: envelope.tokenUsage as TokenUsageDetail | null, source: 'json-envelope' as const }
            : parsePlainTextTokenUsage(r, this.structuredUsageOnly, model);
          return {
            success,
            terminal: envelope.terminal,
            observedModel: envelope.observedModel,
            providerCostUsd: envelope.providerCostUsd,
            stdout: envelope.result ?? r.stdout,
            rawStdout: r.stdout,
            tokenUsage: usageParsed.tokenUsage,
            tokenUsageSource: usageParsed.source,
            error,
            ...transient,
          };
        }

        const success = r.exitCode === 0 && !r.timedOut;
        const transient = success ? {} : classifyTransientFailure(r.stderr);
        const usageParsed = parsePlainTextTokenUsage(r, this.structuredUsageOnly, model);
        return {
          success,
          terminal: { status: 'incomplete' },
          tokenUsage: usageParsed.tokenUsage,
          tokenUsageSource: usageParsed.source,
          error: success ? undefined : (r.stderr || `Exit code: ${r.exitCode}`),
          ...transient,
        };
      },
    });
  }
}
