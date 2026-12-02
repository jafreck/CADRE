import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { randomUUID } from 'node:crypto';
import { writeFile, readFile, unlink, mkdir, access } from 'node:fs/promises';
import { constants } from 'node:fs';
import type { AgentInvocation, AgentResult, TokenUsageDetail } from '../context/types.js';
import { spawnProcess, stripVSCodeEnv, trackProcess, type ProcessResult } from '../commands/exec.js';
import {
  getAgentBackendOptions,
  type AgentInvocationOptions,
  type BackendLoggerLike,
  type BackendRuntimeConfig,
  type AgentBackend,
  type CopilotBackendOptions,
  type ClaudeBackendOptions,
  type CopilotContextTier,
  type CopilotEffortLevel,
  type LoggerLike,
} from './contract.js';
import {
  parseCopilotJsonl,
  parseCopilotUsageFile,
  type CopilotSessionError,
  type ParsedCopilotUsageFile,
} from './copilot-jsonl.js';

export type {
  AgentBackend,
  AgentInvocationOptions,
  BackendLoggerLike,
  BackendRuntimeConfig,
  CopilotBackendOptions,
  ClaudeBackendOptions,
  CopilotContextTier,
  CopilotEffortLevel,
  LoggerLike,
} from './contract.js';
export {
  parseCopilotJsonl,
  parseCopilotUsageFile,
  type CopilotJsonlEvent,
  type CopilotToolCall,
  type CopilotSessionError,
  type CopilotCodeChanges,
  type CopilotResultSummary,
  type ParsedCopilotJsonl,
  type ParsedCopilotUsageFile,
} from './copilot-jsonl.js';

/** Parsed result of a Claude CLI `--output-format json` envelope. */
export interface ParsedClaudeJsonEnvelope {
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

/** Parameters for the shared CLI invocation pipeline helper. */
export interface CliInvocationParams {
  cliCommand: string;
  args: string[];
  invocation: AgentInvocation;
  worktreePath: string;
  config: BackendRuntimeConfig;
  logger: LoggerLike;
  backendName: string;
  timeout: number;
  options?: AgentInvocationOptions;
  effectiveModel?: string;
  usageFilePath?: string;
  /** Backend-specific parser/classifier turning raw process output into AgentResult fields. */
  parseResult?: (
    processResult: ProcessResult,
    usageFileResult: ParsedCopilotUsageFile | null,
  ) => {
    success: boolean;
    stdout?: string;
    rawStdout?: string;
    tokenUsage?: TokenUsageDetail | number | null;
    premiumRequests?: number;
    error?: string;
    failureMessage?: string;
    failureKind?: 'rate-limit' | 'transport';
    retryAfterMs?: number;
  };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function readFiniteNumber(record: Record<string, unknown>, keys: readonly string[]): number | undefined {
  for (const key of keys) {
    const value = record[key];
    if (typeof value === 'number' && Number.isFinite(value)) {
      return value;
    }
  }
  return undefined;
}

async function fsExists(path: string): Promise<boolean> {
  if (!path) return false;
  try {
    await access(path, constants.F_OK);
    return true;
  } catch {
    return false;
  }
}

async function ensureDir(dirPath: string): Promise<void> {
  await mkdir(dirPath, { recursive: true });
}

/**
 * Shared helper: build environment variables for an agent process.
 */
function buildEnv(
  invocation: AgentInvocation,
  worktreePath: string,
  config: BackendRuntimeConfig,
): Record<string, string | undefined> {
  let env = { ...process.env };

  env = stripVSCodeEnv(env);

  env['CADRE_WORK_ITEM_ID'] = invocation.workItemId;
  env['CADRE_WORKTREE_PATH'] = worktreePath;
  env['CADRE_PHASE'] = String(invocation.phase);
  if (invocation.sessionId) {
    env['CADRE_SESSION_ID'] = invocation.sessionId;
  }

  if (config.environment.extraPath.length > 0) {
    const separator = process.platform === 'win32' ? ';' : ':';
    env['PATH'] = [
      ...config.environment.extraPath,
      env['PATH'] ?? '',
    ].join(separator);
  }

  return env;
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
    || 'is_error' in parsed
    || 'subtype' in parsed
    || parsed['type'] === 'result';
  if (!hasEnvelopeField) return null;

  const isError =
    parsed['is_error'] === true
    || parsed['subtype'] === 'error'
    || (typeof parsed['subtype'] === 'string' && parsed['subtype'].startsWith('error_'));

  const resultText = typeof parsed['result'] === 'string' ? parsed['result'] : undefined;
  const errorMessage = isError
    ? (resultText?.trim() || (typeof parsed['error'] === 'string' ? parsed['error'].trim() : undefined))
    : undefined;

  let observedModel: string | undefined;
  if (typeof parsed['model'] === 'string' && parsed['model'].trim().length > 0) {
    observedModel = parsed['model'].trim();
  } else if (isRecord(parsed['modelUsage'])) {
    const modelKeys = Object.keys(parsed['modelUsage']);
    if (modelKeys.length > 0) observedModel = modelKeys[0];
  }
  const resolvedModel = observedModel ?? fallbackModel ?? 'unknown';

  let tokenUsage: TokenUsageDetail | null = null;
  if (isRecord(parsed['usage'])) {
    const usage = parsed['usage'];
    const freshInput = readFiniteNumber(usage, ['input_tokens', 'inputTokens']) ?? 0;
    const output = readFiniteNumber(usage, ['output_tokens', 'outputTokens']) ?? 0;
    const cacheRead = readFiniteNumber(usage, ['cache_read_input_tokens', 'cacheReadInputTokens']) ?? 0;
    const cacheWrite = readFiniteNumber(usage, ['cache_creation_input_tokens', 'cacheCreationInputTokens']) ?? 0;
    const totalInput = freshInput + cacheRead + cacheWrite;

    tokenUsage = {
      input: totalInput,
      output,
      model: resolvedModel,
      ...(cacheRead > 0 ? { cachedInput: cacheRead } : {}),
      ...(cacheWrite > 0 ? { cacheWriteInput: cacheWrite } : {}),
      status: 'complete',
    };
  }

  return {
    ...(resultText !== undefined ? { result: resultText } : {}),
    isError,
    ...(errorMessage !== undefined ? { errorMessage } : {}),
    tokenUsage,
    model: resolvedModel,
  };
}

function parseRetryAfterMsFromText(text: string): number | undefined {
  const retryAfterMatch = text.match(
    /retry[-_\s]?after(?:([-_\s]?ms))?[:=\s]+(\d+(?:\.\d+)?)\s*(ms|milliseconds?|s|sec|seconds?|m|min|minutes?)?/i,
  );
  if (retryAfterMatch) {
    const isMsKey = Boolean(retryAfterMatch[1]);
    const numeric = Number(retryAfterMatch[2]);
    const unit = retryAfterMatch[3]?.toLowerCase();
    if (Number.isFinite(numeric) && numeric > 0) {
      if (isMsKey || unit === 'ms' || unit?.startsWith('millisecond')) return Math.round(numeric);
      if (unit === 'm' || unit?.startsWith('min')) return Math.round(numeric * 60_000);
      return Math.round(numeric * 1_000);
    }
  }

  const tryAgainMatch = text.match(
    /try again in\s+(\d+(?:\.\d+)?)\s*(ms|milliseconds?|s|sec|seconds?|m|min|minutes?)/i,
  );
  if (tryAgainMatch) {
    const numeric = Number(tryAgainMatch[1]);
    const unit = tryAgainMatch[2].toLowerCase();
    if (Number.isFinite(numeric) && numeric > 0) {
      if (unit === 'ms' || unit.startsWith('millisecond')) return Math.round(numeric);
      if (unit === 'm' || unit.startsWith('min')) return Math.round(numeric * 60_000);
      return Math.round(numeric * 1_000);
    }
  }

  return undefined;
}

function classifyTransientFailure(
  stderr: string,
  sessionErrors: readonly CopilotSessionError[] = [],
  extraText = '',
): { failureKind?: 'rate-limit' | 'transport'; retryAfterMs?: number } {
  const RATE_LIMIT_RE = /\b429\b|rate[\s_-]?limit|too many requests|quota exceeded|throttl/i;
  const TRANSPORT_RE =
    /\b(?:502|503|504|529)\b|econnreset|econnrefused|etimedout|epipe|enotfound|eai_again|socket hang up|fetch failed|network error|connection reset|connection refused|bad gateway|service unavailable|gateway timeout|overloaded|transport/i;
  const TRANSPORT_STATUS_CODES = new Set([500, 502, 503, 504, 520, 522, 524, 529]);

  let failureKind: 'rate-limit' | 'transport' | undefined;
  let retryAfterMs: number | undefined;

  for (const err of sessionErrors) {
    if (retryAfterMs === undefined && err.data) {
      const msVal = readFiniteNumber(err.data, ['retryAfterMs', 'retry_after_ms']);
      if (msVal !== undefined && msVal > 0) {
        retryAfterMs = Math.round(msVal);
      } else {
        const secVal = readFiniteNumber(err.data, ['retryAfter', 'retry_after']);
        if (secVal !== undefined && secVal > 0) {
          retryAfterMs = Math.round(secVal * 1_000);
        }
      }
    }

    const combinedErrText = [err.errorType, err.message].filter(Boolean).join(' ');
    if (retryAfterMs === undefined && combinedErrText) {
      retryAfterMs = parseRetryAfterMsFromText(combinedErrText);
    }

    if (err.statusCode === 429 || (combinedErrText && RATE_LIMIT_RE.test(combinedErrText))) {
      failureKind = 'rate-limit';
    } else if (
      failureKind === undefined
      && (
        (err.statusCode !== undefined && TRANSPORT_STATUS_CODES.has(err.statusCode))
        || (combinedErrText && TRANSPORT_RE.test(combinedErrText))
      )
    ) {
      failureKind = 'transport';
    }
  }

  const combinedText = [stderr, extraText].filter(Boolean).join('\n');
  if (combinedText) {
    if (retryAfterMs === undefined) {
      retryAfterMs = parseRetryAfterMsFromText(combinedText);
    }
    if (failureKind !== 'rate-limit' && RATE_LIMIT_RE.test(combinedText)) {
      failureKind = 'rate-limit';
    } else if (failureKind === undefined && TRANSPORT_RE.test(combinedText)) {
      failureKind = 'transport';
    }
  }

  return {
    ...(failureKind !== undefined ? { failureKind } : {}),
    ...(retryAfterMs !== undefined ? { retryAfterMs } : {}),
  };
}

/**
 * Shared helper: parse token usage from agent output.
 * Supports single-JSON output (Claude CLI), JSONL streams (Copilot CLI),
 * and plain text regex patterns as a fallback.
 */
function parseTokenUsage(result: ProcessResult, model?: string): TokenUsageDetail | number {
  const claudeEnvelope = parseClaudeJsonEnvelope(result.stdout, model);
  if (claudeEnvelope?.tokenUsage) {
    return claudeEnvelope.tokenUsage;
  }

  const jsonl = parseCopilotJsonl(result.stdout, model);
  if (jsonl.tokenUsage) {
    return jsonl.tokenUsage;
  }

  const combined = result.stdout + result.stderr;
  const patterns = [
    /total[_\s]?tokens?[:\s]+(\d[\d,]*)/i,
    /tokens?[_\s]?used[:\s]+(\d[\d,]*)/i,
    /usage[:\s]+(\d[\d,]*)\s*tokens?/i,
  ];

  for (const pattern of patterns) {
    const match = combined.match(pattern);
    if (match) {
      return parseInt(match[1].replace(/,/g, ''), 10);
    }
  }

  return 0;
}

/**
 * Write a structured log file for an agent invocation.
 *
 * Exported as a convenience utility — consumers can call this after `invoke()`
 * to persist raw agent output to disk. The framework invoke pipeline itself
 * does not write logs; this is opt-in.
 */
export async function writeAgentLog(
  logDir: string,
  invocation: AgentInvocation,
  result: AgentResult,
): Promise<void> {
  try {
    await ensureDir(logDir);
    const sessionSuffix = invocation.sessionId ? `-${invocation.sessionId}` : '';
    const logFile = join(logDir, `${invocation.agent}${sessionSuffix}-${Date.now()}.log`);
    const logContent = [
      `=== Agent: ${invocation.agent} ===`,
      `=== Work Item: ${invocation.workItemId} ===`,
      `=== Phase: ${invocation.phase} ===`,
      invocation.sessionId ? `=== Session: ${invocation.sessionId} ===` : '',
      `=== Duration: ${result.duration}ms ===`,
      `=== Exit Code: ${result.exitCode} ===`,
      `=== Timed Out: ${result.timedOut} ===`,
      '',
      '--- STDOUT ---',
      result.stdout,
      '',
      '--- STDERR ---',
      result.stderr,
    ]
      .filter(Boolean)
      .join('\n');
    await writeFile(logFile, logContent, 'utf-8');
  } catch {
    // Best-effort log writing
  }
}

/**
 * Shared CLI invocation helper for agent backends.
 *
 * Handles environment sanitization (`stripVSCodeEnv`), subprocess spawning,
 * process tracking, timeout/abort forwarding, optional Copilot usage-file read
 * & cleanup, output existence check, and structured lifecycle logging.
 */
export async function runCliInvocation(params: CliInvocationParams): Promise<AgentResult> {
  const {
    cliCommand,
    args,
    invocation,
    worktreePath,
    config,
    logger,
    backendName,
    timeout,
    options,
    effectiveModel,
    usageFilePath,
    parseResult,
  } = params;

  const startTime = Date.now();

  logger.info(`Launching agent (${backendName}): ${invocation.agent}`, {
    workItemId: invocation.workItemId,
    phase: invocation.phase,
    sessionId: invocation.sessionId,
  });

  const env = buildEnv(invocation, worktreePath, config);
  const { promise, process: child } = spawnProcess(cliCommand, args, {
    cwd: worktreePath,
    env,
    timeout,
    onData: options?.onData,
    signal: options?.signal,
  });

  trackProcess(child);
  const processResult = await promise;

  let usageFileResult: ParsedCopilotUsageFile | null = null;
  if (usageFilePath) {
    try {
      const usageJson = await readFile(usageFilePath, 'utf-8');
      usageFileResult = parseCopilotUsageFile(usageJson, effectiveModel);
    } catch {
      // Usage file may not exist on older CLIs, mocked spawns, or hard kills
    } finally {
      try {
        await unlink(usageFilePath);
      } catch {
        // Best-effort cleanup
      }
    }
  }

  const parsed = parseResult
    ? parseResult(processResult, usageFileResult)
    : {
        success: processResult.exitCode === 0 && !processResult.timedOut,
        tokenUsage: usageFileResult?.tokenUsage ?? parseTokenUsage(processResult, effectiveModel),
        premiumRequests: usageFileResult?.premiumRequests,
        error:
          processResult.exitCode === 0 && !processResult.timedOut
            ? undefined
            : processResult.stderr || `Exit code: ${processResult.exitCode}`,
      };

  const stdout = parsed.stdout ?? processResult.stdout;
  const rawStdout = parsed.rawStdout;
  const tokenUsage = parsed.tokenUsage !== undefined
    ? parsed.tokenUsage
    : (usageFileResult?.tokenUsage ?? parseTokenUsage(processResult, effectiveModel));
  const premiumRequests = parsed.premiumRequests;
  const outputExists = await fsExists(invocation.outputPath);
  const duration = Date.now() - startTime;

  if (parsed.success) {
    logger.info(`Agent ${invocation.agent} completed in ${duration}ms`, {
      workItemId: invocation.workItemId,
      phase: invocation.phase,
      sessionId: invocation.sessionId,
      data: { tokenUsage, outputExists, ...(premiumRequests !== undefined ? { premiumRequests } : {}) },
    });
  } else {
    logger.error(
      parsed.failureMessage ?? `Agent ${invocation.agent} failed (exit: ${processResult.exitCode}, timeout: ${processResult.timedOut})`,
      {
        workItemId: invocation.workItemId,
        phase: invocation.phase,
        sessionId: invocation.sessionId,
        data: {
          stderr: processResult.stderr.slice(0, 500),
          ...(parsed.failureKind !== undefined ? { failureKind: parsed.failureKind } : {}),
          ...(parsed.retryAfterMs !== undefined ? { retryAfterMs: parsed.retryAfterMs } : {}),
        },
      },
    );
  }

  return {
    agent: invocation.agent,
    success: parsed.success,
    exitCode: processResult.exitCode,
    timedOut: processResult.timedOut,
    duration,
    stdout,
    ...(rawStdout !== undefined ? { rawStdout } : {}),
    stderr: processResult.stderr,
    tokenUsage,
    ...(premiumRequests !== undefined ? { premiumRequests } : {}),
    outputPath: invocation.outputPath,
    outputExists,
    error: parsed.error,
    ...(parsed.failureKind !== undefined ? { failureKind: parsed.failureKind } : {}),
    ...(parsed.retryAfterMs !== undefined ? { retryAfterMs: parsed.retryAfterMs } : {}),
  };
}

export function isCopilotCliInvocationError(stderr: string): boolean {
  const text = stderr.toLowerCase();
  return (
    text.includes('no such agent:')
    || text.includes('error: option')
    || text.includes('is invalid. allowed choices are')
    || text.includes('unknown option')
  );
}

/**
 * Backend that invokes agents via the GitHub Copilot CLI.
 */
export class CopilotBackend implements AgentBackend {
  readonly name = 'copilot';

  private readonly cliCommand: string;
  private readonly agentDir: string;
  private readonly defaultTimeout: number;
  private readonly defaultModel: string | undefined;
  private readonly effort: CopilotEffortLevel | undefined;
  private readonly allowAllTools: boolean;
  private readonly allowAllPaths: boolean;
  private readonly noCustomInstructions: boolean;
  private readonly disableBuiltinMcps: boolean;
  private readonly contextTier: CopilotContextTier | undefined;
  private supportsUsageOutputFile = true;

  constructor(
    private readonly config: BackendRuntimeConfig,
    private readonly logger: LoggerLike,
  ) {
    const options = getAgentBackendOptions<CopilotBackendOptions>(config, this.name);
    this.cliCommand = options?.cliCommand?.trim() || 'copilot';
    this.agentDir = options?.agentDir?.trim() || '.github/agents';
    this.defaultTimeout = config.agent.timeout ?? 120_000;
    this.defaultModel = config.agent.model;
    this.effort = options?.effort;
    this.allowAllTools = options?.allowAllTools ?? false;
    this.allowAllPaths = options?.allowAllPaths ?? false;
    this.noCustomInstructions = options?.noCustomInstructions ?? false;
    this.disableBuiltinMcps = options?.disableBuiltinMcps ?? false;
    this.contextTier = options?.context;
  }

  async init(): Promise<void> {
    this.logger.debug(`CopilotBackend initialized (cli: ${this.cliCommand})`);
  }

  private buildCopilotArgs(invocation: AgentInvocation, model: string | undefined, usageFilePath?: string): string[] {
    const args: string[] = [];

    if (invocation.prompt !== undefined) {
      const effectivePrompt = invocation.systemPrompt
        ? `${invocation.systemPrompt}\n\n${invocation.prompt}`
        : invocation.prompt;
      args.push('-p', effectivePrompt);
    } else {
      const prompt = `Read your context file at: ${invocation.contextPath}`;
      args.push('--agent', invocation.agent, '-p', prompt);
    }

    args.push('--no-ask-user', '--output-format', 'json');

    if (usageFilePath) {
      args.push('--usage-output-file', usageFilePath);
    }
    if (this.allowAllTools) args.push('--allow-all-tools');
    if (this.allowAllPaths) args.push('--allow-all-paths');
    if (this.noCustomInstructions) args.push('--no-custom-instructions');
    if (this.disableBuiltinMcps) args.push('--disable-builtin-mcps');
    if (this.contextTier) {
      args.push('--context', this.contextTier);
    }
    if (this.effort) {
      args.push('--effort', this.effort);
    }
    if (model) {
      args.push('--model', model);
    }
    if (invocation.excludedTools && invocation.excludedTools.length > 0) {
      for (const tool of invocation.excludedTools) {
        args.push(`--excluded-tools=${tool}`);
      }
    }
    if (invocation.denyTools && invocation.denyTools.length > 0) {
      for (const tool of invocation.denyTools) {
        args.push(`--deny-tool=${tool}`);
      }
    }
    // Forward MCP server configs to agent subprocess
    if (invocation.mcpServers) {
      for (const [name, cfg] of Object.entries(invocation.mcpServers)) {
        args.push('--additional-mcp-config', JSON.stringify({ mcpServers: { [name]: cfg } }));
      }
    }
    return args;
  }

  async invoke(
    invocation: AgentInvocation,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult> {
    const model = invocation.modelOverride ?? this.defaultModel;
    const timeout = invocation.timeout ?? this.defaultTimeout;
    const usageFilePath = this.supportsUsageOutputFile
      ? join(tmpdir(), `cadre-copilot-usage-${randomUUID()}.json`)
      : undefined;

    const runWith = (uPath?: string): Promise<AgentResult> =>
      runCliInvocation({
        cliCommand: this.cliCommand,
        args: this.buildCopilotArgs(invocation, model, uPath),
        invocation,
        worktreePath,
        config: this.config,
        logger: this.logger,
        backendName: 'copilot',
        timeout,
        options,
        effectiveModel: model,
        usageFilePath: uPath,
        parseResult: (r, usageFileResult) => {
          const jsonl = parseCopilotJsonl(r.stdout, model);
          let stdout = r.stdout;
          let rawStdout: string | undefined;
          let tokenUsage: TokenUsageDetail | number;
          let premiumRequests: number | undefined;

          if (jsonl.isJsonl) {
            rawStdout = r.stdout;
            stdout = jsonl.textContent;
            premiumRequests = usageFileResult?.premiumRequests ?? jsonl.premiumRequests;
            tokenUsage = usageFileResult?.tokenUsage
              ?? jsonl.tokenUsage
              ?? parseTokenUsage({ ...r, stdout }, model);
          } else {
            premiumRequests = usageFileResult?.premiumRequests;
            tokenUsage = usageFileResult?.tokenUsage ?? parseTokenUsage(r, model);
          }

          const invocationError = isCopilotCliInvocationError(r.stderr);
          const success = r.exitCode === 0 && !r.timedOut && !invocationError;
          const transient = success ? {} : classifyTransientFailure(r.stderr, jsonl.sessionErrors);
          const sessionErrorMsg = jsonl.sessionErrors
            .map((e) => e.message)
            .filter(Boolean)
            .join('; ');

          return {
            success,
            stdout,
            ...(rawStdout !== undefined ? { rawStdout } : {}),
            tokenUsage,
            ...(premiumRequests !== undefined ? { premiumRequests } : {}),
            error: success
              ? undefined
              : (r.stderr.trim() || sessionErrorMsg || `Exit code: ${r.exitCode}`),
            failureMessage: r.stderr.includes('No such agent:')
              ? `Agent ${invocation.agent} not found in Copilot agent directory — run 'cadre agents scaffold' or check agentDir config`
              : undefined,
            ...transient,
          };
        },
      });

    const result = await runWith(usageFilePath);
    if (
      usageFilePath &&
      !result.success &&
      result.stderr.toLowerCase().includes('--usage-output-file') &&
      isCopilotCliInvocationError(result.stderr)
    ) {
      this.supportsUsageOutputFile = false;
      this.logger.warn('Copilot CLI does not support --usage-output-file; retrying without it');
      return runWith(undefined);
    }
    return result;
  }
}

/**
 * Backend that invokes agents via the Anthropic Claude CLI.
 */
export class ClaudeBackend implements AgentBackend {
  readonly name = 'claude';

  private readonly cliCommand: string;
  private readonly defaultTimeout: number;
  private readonly defaultModel: string | undefined;
  private readonly allowedTools: string | undefined;
  private readonly strictMcpConfig: boolean;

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
  }

  async init(): Promise<void> {
    this.logger.debug(`ClaudeBackend initialized (cli: ${this.cliCommand})`);
  }

  async invoke(
    invocation: AgentInvocation,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult> {
    const prompt = invocation.prompt ?? `Read your context file at: ${invocation.contextPath}`;
    const args = ['-p', prompt];

    if (invocation.systemPrompt) {
      args.push('--append-system-prompt', invocation.systemPrompt);
    }
    if (invocation.allowedTools && invocation.allowedTools.length > 0) {
      args.push('--allowedTools', invocation.allowedTools.join(','));
    } else if (this.allowedTools) {
      args.push('--allowedTools', this.allowedTools);
    }
    if (invocation.disallowedTools && invocation.disallowedTools.length > 0) {
      args.push('--disallowedTools', invocation.disallowedTools.join(','));
    }
    if (this.strictMcpConfig) {
      args.push('--strict-mcp-config');
    }

    args.push('--output-format', 'json');
    const model = invocation.modelOverride ?? this.defaultModel;
    if (model) {
      args.push('--model', model);
    }
    // Forward MCP server configs to agent subprocess
    if (invocation.mcpServers) {
      for (const [name, cfg] of Object.entries(invocation.mcpServers)) {
        args.push('--mcp-config', JSON.stringify({ [name]: cfg }));
      }
    }
    const timeout = invocation.timeout ?? this.defaultTimeout;

    return runCliInvocation({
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
          return {
            success,
            stdout: envelope.result ?? r.stdout,
            rawStdout: r.stdout,
            tokenUsage: envelope.tokenUsage ?? parseTokenUsage(r, model),
            error,
            ...transient,
          };
        }

        const success = r.exitCode === 0 && !r.timedOut;
        const transient = success ? {} : classifyTransientFailure(r.stderr);
        return {
          success,
          tokenUsage: parseTokenUsage(r, model),
          error: success ? undefined : (r.stderr || `Exit code: ${r.exitCode}`),
          ...transient,
        };
      },
    });
  }
}
