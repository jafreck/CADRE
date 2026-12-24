import { isAbsolute, join, resolve } from 'node:path';
import { tmpdir } from 'node:os';
import { createHash, randomUUID } from 'node:crypto';
import { writeFile, readFile, unlink, mkdir, access, mkdtemp, rm } from 'node:fs/promises';
import { constants } from 'node:fs';
import type { AgentInvocation, AgentResult, AgentTerminal, TokenUsageDetail } from '../context/types.js';
import type { TimeoutAxis } from '../sandbox/types.js';
import { hasCounters, readCounters, readFreshAggregate, usageDetail, type Evidence } from './usage-counters.js';
import { reconcileTokenUsage } from './reconcile-usage.js';
import { withCopilotUsageReceipt, type CopilotUsageReceipt } from './usage-receipt.js';
import { spawnProcess, stripVSCodeEnv, trackProcess, type ProcessResult } from '../commands/exec.js';
import {
  getAgentBackendOptions,
  type AgentInvocationOptions,
  type BackendLoggerLike,
  type BackendRuntimeConfig,
  type AgentBackend,
  type AntigravityBackendOptions,
  type AntigravityEffortLevel,
  type AntigravityMode,
  type AntigravityOutputFormat,
  type CopilotBackendOptions,
  type ClaudeBackendOptions,
  type DeepSeekHarnessBackendOptions,
  type DeepSeekHarnessApprovalPolicy,
  type CopilotContextTier,
  type CopilotEffortLevel,
  type InvocationFallback,
  type PhysicalInvocationEvent,
  type LoggerLike,
} from './contract.js';
import {
  parseCopilotJsonl,
  parseCopilotUsageFile,
  type CopilotSessionError,
  type ParsedCopilotUsageFile,
} from './copilot-jsonl.js';
import { parseDshJsonl } from './dsh-jsonl.js';
import {
  parseAntigravityJsonEnvelope,
  parseAntigravityStreamJson,
} from './antigravity-json.js';

export type {
  AgentBackend,
  AgentInvocationOptions,
  AntigravityBackendOptions,
  AntigravityEffortLevel,
  AntigravityMode,
  AntigravityOutputFormat,
  BackendLoggerLike,
  BackendRuntimeConfig,
  CopilotBackendOptions,
  ClaudeBackendOptions,
  DeepSeekHarnessBackendOptions,
  DeepSeekHarnessApprovalPolicy,
  DshBackendOptions,
  CopilotContextTier,
  CopilotEffortLevel,
  LoggerLike,
} from './contract.js';
export {
  createCopilotProgressTracker,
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
export {
  parseDshJsonl,
  type DshJsonlEvent,
  type DshToolCall,
  type DshTurnReason,
  type ParsedDshJsonl,
} from './dsh-jsonl.js';
export {
  parseAntigravityJsonEnvelope,
  parseAntigravityStreamJson,
  type AntigravityStreamEvent,
  type AntigravityToolCall,
  type ParsedAntigravityJsonEnvelope,
  type ParsedAntigravityStreamJson,
} from './antigravity-json.js';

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

/** Parameters for the shared CLI invocation pipeline helper. */
export interface CliInvocationParams {
  cliCommand: string;
  args: string[];
  stdin?: string;
  invocation: AgentInvocation;
  worktreePath: string;
  config: BackendRuntimeConfig;
  logger: LoggerLike;
  backendName: string;
  timeout: number;
  options?: AgentInvocationOptions;
  effectiveModel?: string;
  /** Existing direct CLI receipt path. Confined processes require a secured reader. */
  usageFilePath?: string;
  readUsageReceipt?: () => Promise<string | undefined>;
  /** Backend-specific parser/classifier turning raw process output into AgentResult fields. */
  parseResult?: (
    processResult: ProcessResult,
    usageFileResult: ParsedCopilotUsageFile | null,
  ) => {
    success: boolean;
    terminal?: AgentTerminal;
    observedModel?: string;
    providerCostUsd?: number;
    stdout?: string;
    rawStdout?: string;
    tokenUsage?: TokenUsageDetail | number | null;
    tokenUsageSource?: 'usage-file' | 'jsonl' | 'json-envelope' | 'text' | 'none';
    premiumRequests?: number;
    toolCalls?: Array<{ name: string; status: string }>;
    events?: readonly Record<string, unknown>[];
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
  overrides: Record<string, string | undefined>,
  config: BackendRuntimeConfig,
): Record<string, string | undefined> {
  const env = stripVSCodeEnv({ ...process.env, ...overrides });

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
 * Shared helper: build minimal CADRE environment overrides merged onto a
 * `SandboxExecutor`'s confined baseline without clobbering sandbox `HOME`/`TMPDIR`/`PATH`.
 */
function buildAgentEnvOverrides(
  invocation: AgentInvocation,
  worktreePath: string,
): Record<string, string> {
  const env: Record<string, string> = {
    CADRE_WORK_ITEM_ID: invocation.workItemId,
    CADRE_WORKTREE_PATH: worktreePath,
    CADRE_PHASE: String(invocation.phase),
  };
  if (invocation.sessionId) {
    env['CADRE_SESSION_ID'] = invocation.sessionId;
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
 * Parse a retry-after delay in milliseconds from error text or HTTP headers.
 * Supports `retry-after-ms`, `retry-after: <num> [ms|s|m|h]`, HTTP-date values,
 * and natural-language hints like `"try again in 2 hours"`.
 */
export function parseRetryAfterMs(text: string, now: () => number = () => Date.now()): number | undefined {
  const retryAfterMatch = text.match(
    /retry[-_\s]?after(?:([-_\s]?ms))?[:=\s]+(\d+(?:\.\d+)?)\s*(ms|milliseconds?|s|sec|seconds?|m|min|minutes?|h|hr|hrs|hours?)?/i,
  );
  if (retryAfterMatch) {
    const isMsKey = Boolean(retryAfterMatch[1]);
    const numeric = Number(retryAfterMatch[2]);
    const unit = retryAfterMatch[3]?.toLowerCase();
    if (Number.isFinite(numeric) && numeric > 0) {
      if (isMsKey || unit === 'ms' || unit?.startsWith('millisecond')) return Math.round(numeric);
      if (unit === 'h' || unit?.startsWith('hr') || unit?.startsWith('hour')) return Math.round(numeric * 3_600_000);
      if (unit === 'm' || unit?.startsWith('min')) return Math.round(numeric * 60_000);
      return Math.round(numeric * 1_000);
    }
  }

  const httpDateMatch = text.match(/retry[-_\s]?after\s*[:=]\s*([A-Z][a-z]{2},\s+\d{1,2}\s+[A-Z][a-z]{2}\s+\d{4}\s+\d{2}:\d{2}:\d{2}\s+GMT)/i);
  if (httpDateMatch) {
    const targetMs = Date.parse(httpDateMatch[1]);
    if (Number.isFinite(targetMs)) {
      const delta = targetMs - now();
      if (delta > 0) return Math.round(delta);
    }
  }

  const tryAgainMatch = text.match(
    /(?:try again|retry|wait|available)\s+in\s+(?:about\s+|approximately\s+)?(\d+(?:\.\d+)?)\s*(ms|milliseconds?|s|sec|seconds?|m|min|minutes?|h|hr|hrs|hours?)/i,
  );
  if (tryAgainMatch) {
    const numeric = Number(tryAgainMatch[1]);
    const unit = tryAgainMatch[2].toLowerCase();
    if (Number.isFinite(numeric) && numeric > 0) {
      if (unit === 'ms' || unit.startsWith('millisecond')) return Math.round(numeric);
      if (unit === 'h' || unit.startsWith('hr') || unit.startsWith('hour')) return Math.round(numeric * 3_600_000);
      if (unit === 'm' || unit.startsWith('min')) return Math.round(numeric * 60_000);
      return Math.round(numeric * 1_000);
    }
  }

  return undefined;
}

/**
 * Classify a failed agent invocation's stderr / session errors into a
 * normalized transient failure kind (`'rate-limit' | 'transport'`) and optional
 * server-hinted `retryAfterMs`.
 */
export function classifyTransientFailure(
  stderr: string,
  sessionErrors: readonly CopilotSessionError[] = [],
  extraText = '',
): { failureKind?: 'rate-limit' | 'transport'; retryAfterMs?: number } {
  const RATE_LIMIT_RE = /\b429\b|rate[\s_-]?limit|too many requests|quota exceeded|throttl/i;
  const TRANSPORT_RE =
    /\b(?:502|503|504|529)\b|\bgoaway\b|failed to get response from the ai model|econnreset|econnrefused|etimedout|epipe|enotfound|eai_again|socket hang up|fetch failed|network error|connection (?:reset|refused|terminated|closed|error)|bad gateway|service (?:temporarily )?unavailable|gateway timeout|overloaded|transport/i;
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
      retryAfterMs = parseRetryAfterMs(combinedErrText);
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
      retryAfterMs = parseRetryAfterMs(combinedText);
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
function parseTokenUsageWithSource(
  result: ProcessResult,
  model?: string,
  structuredUsageOnly = false,
): { tokenUsage: TokenUsageDetail | number | null; source: 'jsonl' | 'json-envelope' | 'text' | 'none' } {
  const claudeEnvelope = parseClaudeJsonEnvelope(result.stdout, model);
  if (claudeEnvelope?.tokenUsage) {
    return { tokenUsage: claudeEnvelope.tokenUsage, source: 'json-envelope' };
  }

  const jsonl = parseCopilotJsonl(result.stdout, model);
  if (jsonl.tokenUsage) {
    return { tokenUsage: jsonl.tokenUsage, source: 'jsonl' };
  }

  if (structuredUsageOnly) {
    return { tokenUsage: null, source: 'none' };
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
      const count = Number(match[1].replace(/,/g, ''));
      if (Number.isSafeInteger(count)) return { tokenUsage: count, source: 'text' };
    }
  }

  return { tokenUsage: 0, source: 'none' };
}

function parseTokenUsage(result: ProcessResult, model?: string): TokenUsageDetail | number {
  return parseTokenUsageWithSource(result, model, false).tokenUsage ?? 0;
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
  return (await runPhysicalInvocation(params)).result;
}

async function runPhysicalInvocation(
  params: CliInvocationParams,
  reason: PhysicalInvocationEvent['reason'] = 'initial',
  fallbackFor?: (result: AgentResult) => InvocationFallback | undefined,
) {
  const { onInvocation, signal } = params.options ?? {};
  if (params.options?.sandbox?.confined && params.usageFilePath && !params.readUsageReceipt) {
    throw new Error('Confined usage receipts require a secured readUsageReceipt callback');
  }
  if (onInvocation) {
    signal?.throwIfAborted();
    await onInvocation({ phase: 'before', reason });
  }
  let result: AgentResult;
  try {
    if (onInvocation) signal?.throwIfAborted();
    result = await executeCliInvocation(params);
  } catch (cause) {
    await onInvocation?.({ phase: 'error', reason, cause });
    throw cause;
  }
  const fallback = fallbackFor?.(result);
  await onInvocation?.({ phase: 'after', reason, result, fallback });
  return { result, fallback };
}

async function executeCliInvocation(params: CliInvocationParams): Promise<AgentResult> {
  const {
    cliCommand,
    args,
    stdin,
    invocation,
    worktreePath,
    config,
    logger,
    backendName,
    timeout,
    options,
    effectiveModel,
    usageFilePath,
    readUsageReceipt,
    parseResult,
  } = params;

  const startTime = Date.now();

  logger.info(`Launching agent (${backendName}): ${invocation.agent}`, {
    workItemId: invocation.workItemId,
    phase: invocation.phase,
    sessionId: invocation.sessionId,
  });

  let processResult: ProcessResult;
  let timeoutAxis: TimeoutAxis | undefined;
  const overrides = { ...options?.env, ...buildAgentEnvOverrides(invocation, worktreePath) };

  if (options?.sandbox) {
    const sandboxResult = await options.sandbox.exec({
      command: cliCommand,
      args,
      cwd: worktreePath,
      profile: 'online-agent',
      env: overrides,
      ...(stdin !== undefined ? { stdin } : {}),
      ...(options.writableRoots !== undefined ? { writableRoots: options.writableRoots } : {}),
      ...(options.readableRoots !== undefined ? { readableRoots: options.readableRoots } : {}),
      timeoutMs: timeout,
      ...(options.inactivityTimeoutMs !== undefined ? { inactivityTimeoutMs: options.inactivityTimeoutMs } : {}),
      ...(options.progressTimeoutMs !== undefined ? { progressTimeoutMs: options.progressTimeoutMs } : {}),
      ...(options.isProgressChunk !== undefined ? { isProgressChunk: options.isProgressChunk } : {}),
      ...(options.onData !== undefined ? { onOutputChunk: options.onData } : {}),
      ...(options.signal !== undefined ? { signal: options.signal } : {}),
    });
    timeoutAxis = sandboxResult.timeoutAxis;
    processResult = {
      exitCode: sandboxResult.exitCode,
      stdout: sandboxResult.stdout,
      stderr: sandboxResult.stderr,
      signal: (sandboxResult.signal ?? null) as NodeJS.Signals | null,
      timedOut: sandboxResult.timedOut,
      ...(sandboxResult.cancelled !== undefined ? { cancelled: sandboxResult.cancelled } : {}),
      duration: sandboxResult.durationMs,
    };
  } else {
    const env = buildEnv(overrides, config);
    const { promise, process: child } = spawnProcess(cliCommand, args, {
      cwd: worktreePath,
      env,
      timeout,
      exitCloseGraceMs: 1200,
      onData: options?.onData,
      signal: options?.signal,
    });

    trackProcess(child);
    if (stdin !== undefined) {
      child.stdin?.on('error', error => logger.debug(`Agent input stream closed: ${error.message}`));
      child.stdin?.end(stdin, 'utf8');
    }
    processResult = await promise;
  }
  const cancelled = processResult.cancelled === true || options?.signal?.aborted === true;

  let usageFileResult: ParsedCopilotUsageFile | null = null;
  if (readUsageReceipt) {
    const usageJson = await readUsageReceipt();
    if (usageJson !== undefined) usageFileResult = parseCopilotUsageFile(usageJson, effectiveModel);
  } else if (usageFilePath) {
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

  type ParsedCliResult = NonNullable<CliInvocationParams['parseResult']> extends (
    ...a: never[]
  ) => infer R
    ? R
    : never;

  const parsed: ParsedCliResult = parseResult
    ? parseResult(processResult, usageFileResult)
    : (() => {
        const output = parseTokenUsageWithSource(processResult, effectiveModel, false);
        const observed = typeof output.tokenUsage === 'object' ? output.tokenUsage : null;
        const fallback = usageFileResult
          ? {
              tokenUsage: reconcileTokenUsage(usageFileResult.tokenUsage, observed),
              source: usageFileResult.tokenUsage.status !== 'complete' && observed?.status === 'complete' ? output.source : 'usage-file' as const,
            }
          : output;
        const ok = processResult.exitCode === 0 && !processResult.timedOut && !cancelled;
        return {
          success: ok,
          tokenUsage: fallback.tokenUsage,
          tokenUsageSource: fallback.source,
          premiumRequests: usageFileResult?.premiumRequests,
          error: ok
            ? undefined
            : cancelled
              ? 'Agent invocation cancelled'
              : (processResult.stderr || `Exit code: ${processResult.exitCode}`),
        };
      })();

  const success = parsed.success && !cancelled;
  const error = cancelled
    ? 'Agent invocation cancelled'
    : parsed.error;
  const stdout = parsed.stdout ?? processResult.stdout;
  const rawStdout = parsed.rawStdout;
  const tokenUsage = parsed.tokenUsage !== undefined
    ? parsed.tokenUsage
    : (usageFileResult?.tokenUsage ?? parseTokenUsage(processResult, effectiveModel));
  const tokenUsageSource = parsed.tokenUsageSource;
  const premiumRequests = parsed.premiumRequests;
  const outputExists = await fsExists(invocation.outputPath);
  const duration = Date.now() - startTime;

  if (success) {
    logger.info(`Agent ${invocation.agent} completed in ${duration}ms`, {
      workItemId: invocation.workItemId,
      phase: invocation.phase,
      sessionId: invocation.sessionId,
      data: { tokenUsage, outputExists, ...(premiumRequests !== undefined ? { premiumRequests } : {}) },
    });
  } else {
    logger.error(
      parsed.failureMessage ?? `Agent ${invocation.agent} failed (exit: ${processResult.exitCode}, timeout: ${processResult.timedOut}${cancelled ? ', cancelled: true' : ''})`,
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
    success,
    exitCode: processResult.exitCode,
    timedOut: processResult.timedOut,
    ...(timeoutAxis !== undefined ? { timeoutAxis } : {}),
    ...(cancelled ? { cancelled: true } : {}),
    duration,
    stdout,
    ...(parsed.terminal && { terminal: success ? parsed.terminal : { status: 'error' as const } }),
    ...(parsed.observedModel && { observedModel: parsed.observedModel }),
    ...(parsed.providerCostUsd !== undefined && { providerCostUsd: parsed.providerCostUsd }),
    ...(rawStdout !== undefined ? { rawStdout } : {}),
    stderr: processResult.stderr,
    tokenUsage,
    ...(tokenUsageSource !== undefined ? { tokenUsageSource } : {}),
    ...(premiumRequests !== undefined ? { premiumRequests } : {}),
    ...(parsed.toolCalls !== undefined ? { toolCalls: parsed.toolCalls } : {}),
    ...(parsed.events !== undefined ? { events: parsed.events } : {}),
    outputPath: invocation.outputPath,
    outputExists,
    error,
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

function copilotFallback(result: AgentResult): InvocationFallback | undefined {
  if (
    !result.success && !result.timedOut && !result.cancelled && !result.events?.length && result.tokenUsageSource === 'none'
    && /^(?:error:\s*)?(?:unknown|unrecognized|unsupported)\s+(?:option|flag|argument)[:\s]+['"`]?--usage-output-file(?=['"`.\s]|$)/im.test(result.stderr.trim())
  ) {
    return { reason: 'unsupported-usage-output-file', message: 'Copilot CLI rejected --usage-output-file' };
  }
  return undefined;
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
  private readonly excludedToolsFormat: 'repeated' | 'csv';
  private readonly structuredUsageOnly: boolean;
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
    this.excludedToolsFormat = options?.excludedToolsFormat ?? 'repeated';
    this.structuredUsageOnly = options?.structuredUsageOnly ?? false;
  }

  async init(): Promise<void> {
    this.logger.debug(`CopilotBackend initialized (cli: ${this.cliCommand})`);
  }

  private buildCopilotCommand(invocation: AgentInvocation, model: string | undefined, usageFilePath?: string) {
    const args: string[] = [];
    let stdin: string | undefined;
    const { copilot } = invocation;

    if (invocation.prompt !== undefined) {
      const viaStdin = copilot?.promptTransport === 'stdin';
      const system = viaStdin ? invocation.systemPrompt : invocation.systemPrompt || undefined;
      const effectivePrompt = system === undefined ? invocation.prompt
        : `${system}${invocation.promptSeparator ?? '\n\n'}${invocation.prompt}`;
      if (viaStdin) stdin = effectivePrompt;
      else args.push('-p', effectivePrompt);
    } else {
      const prompt = `Read your context file at: ${invocation.contextPath}`;
      args.push('--agent', invocation.agent, '-p', prompt);
    }

    args.push('--no-ask-user', '--output-format', 'json');

    if (usageFilePath) {
      args.push('--usage-output-file', usageFilePath);
    }
    if (copilot?.availableTools) {
      if (!copilot.availableTools.length) throw new RangeError('availableTools must not be empty');
      args.push('--available-tools', ...copilot.availableTools);
    }
    if (copilot?.allowTools) {
      for (const tool of copilot.allowTools) args.push(`--allow-tool=${tool}`);
    } else if (this.allowAllTools) args.push('--allow-all-tools');
    if (this.allowAllPaths) args.push('--allow-all-paths');
    if (this.noCustomInstructions) args.push('--no-custom-instructions');
    if (this.disableBuiltinMcps) args.push('--disable-builtin-mcps');
    const context = copilot?.context ?? this.contextTier;
    if (context) args.push('--context', context);
    if (invocation.effort) {
      args.push('--reasoning-effort', invocation.effort);
    } else if (this.effort) {
      args.push('--effort', this.effort);
    }
    for (const dir of invocation.addDirs ?? []) args.push('--add-dir', dir);
    if (model) {
      args.push('--model', model);
    }
    if (invocation.excludedTools && invocation.excludedTools.length > 0) {
      if (this.excludedToolsFormat === 'csv') {
        args.push(`--excluded-tools=${invocation.excludedTools.join(',')}`);
      } else {
        for (const tool of invocation.excludedTools) {
          args.push(`--excluded-tools=${tool}`);
        }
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
    return { args, stdin };
  }

  async invoke(
    invocation: AgentInvocation,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult> {
    const model = invocation.modelOverride ?? this.defaultModel;
    const timeout = invocation.timeout ?? this.defaultTimeout;
    const runWith = ({ usageFilePath, receipt, reason }: {
      usageFilePath?: string; receipt?: CopilotUsageReceipt; reason?: InvocationFallback['reason'];
    } = {}) =>
      runPhysicalInvocation({
        cliCommand: this.cliCommand,
        ...this.buildCopilotCommand(invocation, model, receipt?.path ?? usageFilePath),
        invocation,
        worktreePath,
        config: this.config,
        logger: this.logger,
        backendName: 'copilot',
        timeout,
        options: receipt ? {
          ...options,
          writableRoots: [...(options?.writableRoots ?? [worktreePath]), receipt.writableRoot],
        } : options,
        effectiveModel: model,
        usageFilePath,
        readUsageReceipt: receipt?.read,
        parseResult: (r, usageFileResult) => {
          const jsonl = parseCopilotJsonl(r.stdout, model);
          let stdout = r.stdout;
          let rawStdout: string | undefined;
          let tokenUsage: TokenUsageDetail | number | null;
          let tokenUsageSource: 'usage-file' | 'jsonl' | 'json-envelope' | 'text' | 'none';
          let premiumRequests: number | undefined;
          let toolCalls: Array<{ name: string; status: string }> | undefined;
          let events: readonly Record<string, unknown>[] | undefined;

          if (jsonl.isJsonl) {
            rawStdout = r.stdout;
            stdout = jsonl.textContent;
            premiumRequests = usageFileResult?.premiumRequests ?? jsonl.premiumRequests;
            toolCalls = jsonl.toolCalls.map((tc) => ({ name: tc.name, status: tc.status }));
            events = jsonl.events;
            const reconciled = reconcileTokenUsage(usageFileResult?.tokenUsage, jsonl.tokenUsage);
            if (reconciled) {
              tokenUsage = reconciled;
              tokenUsageSource = !usageFileResult || (usageFileResult.tokenUsage.status !== 'complete' && jsonl.tokenUsage?.status === 'complete')
                ? 'jsonl' : 'usage-file';
            } else {
              const parsed = parseTokenUsageWithSource({ ...r, stdout }, model, this.structuredUsageOnly);
              tokenUsage = parsed.tokenUsage;
              tokenUsageSource = parsed.source;
            }
          } else {
            premiumRequests = usageFileResult?.premiumRequests;
            if (usageFileResult?.tokenUsage) {
              tokenUsage = usageFileResult.tokenUsage;
              tokenUsageSource = 'usage-file';
            } else {
              const parsed = parseTokenUsageWithSource(r, model, this.structuredUsageOnly);
              tokenUsage = parsed.tokenUsage;
              tokenUsageSource = parsed.source;
            }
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
            terminal: jsonl.terminal,
            observedModel: jsonl.observedModel ?? usageFileResult?.observedModel,
            stdout,
            ...(rawStdout !== undefined ? { rawStdout } : {}),
            tokenUsage,
            tokenUsageSource,
            ...(premiumRequests !== undefined ? { premiumRequests } : {}),
            ...(toolCalls !== undefined ? { toolCalls } : {}),
            ...(events !== undefined ? { events } : {}),
            error: success
              ? undefined
              : (r.stderr.trim() || sessionErrorMsg || `Exit code: ${r.exitCode}`),
            failureMessage: r.stderr.includes('No such agent:')
              ? `Agent ${invocation.agent} not found in Copilot agent directory — run 'cadre agents scaffold' or check agentDir config`
              : undefined,
            ...transient,
          };
        },
      }, reason, usageFilePath || receipt ? copilotFallback : undefined);

    const confined = options?.sandbox?.confined;
    if (!this.supportsUsageOutputFile || (confined && process.platform !== 'darwin' && process.platform !== 'linux')) {
      return (await runWith()).result;
    }
    const { result, fallback } = confined
      ? await withCopilotUsageReceipt((receipt) => runWith({ receipt }))
      : await runWith({ usageFilePath: join(tmpdir(), `cadre-copilot-usage-${randomUUID()}.json`) });
    if (!fallback) return result;
    this.supportsUsageOutputFile = false;
    this.logger.warn('Copilot CLI does not support --usage-output-file; retrying without it');
    return (await runWith({ reason: fallback.reason })).result;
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
    if (invocation.effort) args.push('--effort', invocation.effort);
    for (const dir of invocation.addDirs ?? []) args.push('--add-dir', dir);
    if (invocation.builtInTools && invocation.builtInTools.length > 0) {
      args.push('--tools', invocation.builtInTools.join(','));
    }
    if (invocation.allowedTools && invocation.allowedTools.length > 0) {
      args.push('--allowedTools', invocation.allowedTools.join(','));
    } else if (this.allowedTools) {
      args.push('--allowedTools', this.allowedTools);
    }
    if (invocation.disallowedTools && invocation.disallowedTools.length > 0) {
      args.push('--disallowedTools', invocation.disallowedTools.join(','));
    }
    if (invocation.strictMcpConfig ?? this.strictMcpConfig) {
      args.push('--strict-mcp-config');
    }

    args.push('--output-format', 'json');
    const model = invocation.modelOverride ?? this.defaultModel;
    if (model) {
      args.push('--model', model);
    }
    // Forward MCP server configs to agent subprocess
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
          const usageParsed = envelope.tokenUsage
            ? { tokenUsage: envelope.tokenUsage as TokenUsageDetail | number | null, source: 'json-envelope' as const }
            : parseTokenUsageWithSource(r, model, this.structuredUsageOnly);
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
        const usageParsed = parseTokenUsageWithSource(r, model, this.structuredUsageOnly);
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

function normalizeDshServerName(name: string): string {
  if (/^[A-Za-z0-9_-]{1,32}$/.test(name)) return name;
  const cleaned = name.replace(/[^A-Za-z0-9_-]/g, '-').replace(/^-+|-+$/g, '');
  const hash = createHash('sha256').update(name).digest('hex').slice(0, 8);
  return `${(cleaned || 'server').slice(0, 23)}-${hash}`;
}

function stringRecord(value: unknown): Record<string, string> | undefined {
  if (!isRecord(value)) return undefined;
  const entries = Object.entries(value).filter((entry): entry is [string, string] => typeof entry[1] === 'string');
  return entries.length > 0 ? Object.fromEntries(entries) : undefined;
}

/**
 * Backend that invokes CADRE agents through the DeepSeek Harness (`dsh`)
 * headless profile's one-shot JSON event stream.
 */
export class DeepSeekHarnessBackend implements AgentBackend {
  readonly name = 'deepseek';

  private readonly cliCommand: string;
  private readonly profile: string;
  private readonly agentDir: string;
  private readonly permissionMode: string | undefined;
  private readonly approvalPolicy: DeepSeekHarnessApprovalPolicy;
  private readonly provider: string | undefined;
  private readonly model: string | undefined;
  private readonly reasoningEffort: string | undefined;
  private readonly extraArgs: readonly string[];
  private readonly structuredUsageOnly: boolean;

  constructor(
    private readonly config: BackendRuntimeConfig,
    private readonly logger: LoggerLike,
  ) {
    const options = getAgentBackendOptions<DeepSeekHarnessBackendOptions>(config, this.name);
    this.cliCommand = options?.cliCommand?.trim() || 'dsh';
    this.profile = options?.profile?.trim() || 'headless';
    this.agentDir = options?.agentDir?.trim() || 'agents';
    this.permissionMode = options?.permissionMode === undefined
      ? 'workspace-write'
      : options.permissionMode.trim() || undefined;
    this.approvalPolicy = options?.approvalPolicy ?? 'never';
    this.provider = options?.provider?.trim() || undefined;
    this.model = options?.model?.trim() || undefined;
    this.reasoningEffort = options?.reasoningEffort?.trim() || undefined;
    this.extraArgs = options?.extraArgs ?? [];
    this.structuredUsageOnly = options?.structuredUsageOnly ?? false;
  }

  async init(): Promise<void> {
    this.logger.debug(`DeepSeekHarnessBackend initialized (cli: ${this.cliCommand}, profile: ${this.profile})`);
  }

  private async readAgentInstructions(agent: string, worktreePath: string): Promise<string> {
    try {
      const agentDir = isAbsolute(this.agentDir) ? this.agentDir : resolve(worktreePath, this.agentDir);
      return (await readFile(join(agentDir, `${agent}.md`), 'utf-8')).trim();
    } catch {
      // Agent files are optional for generic framework consumers; CADRE scaffolds them.
      return '';
    }
  }

  private async buildPrompt(invocation: AgentInvocation, worktreePath: string): Promise<string> {
    const agentInstructions = await this.readAgentInstructions(invocation.agent, worktreePath);
    const task = invocation.prompt ?? `Read your context file at: ${invocation.contextPath}`;
    const separator = invocation.promptSeparator ?? '\n\n';
    return [agentInstructions, invocation.systemPrompt?.trim(), task]
      .filter((part): part is string => part !== undefined && part.length > 0)
      .join(separator);
  }

  private mapMcpServer(name: string, raw: Record<string, unknown>): {
    id: string;
    name: string;
    config: Record<string, unknown>;
  } {
    const serverName = normalizeDshServerName(name);
    let config: Record<string, unknown>;
    if (typeof raw['command'] === 'string' && raw['command'].trim().length > 0) {
      config = {
        serverName,
        transport: 'stdio',
        command: raw['command'],
        ...(Array.isArray(raw['args']) ? { args: raw['args'].filter((arg): arg is string => typeof arg === 'string') } : {}),
        ...(stringRecord(raw['env']) ? { env: stringRecord(raw['env']) } : {}),
        ...(typeof raw['cwd'] === 'string' ? { cwd: raw['cwd'] } : {}),
      };
    } else if (typeof raw['url'] === 'string' && raw['url'].trim().length > 0) {
      config = {
        serverName,
        transport: 'streamable-http',
        url: raw['url'],
        ...(stringRecord(raw['headers']) ? { headers: stringRecord(raw['headers']) } : {}),
      };
    } else {
      throw new Error(
        `DeepSeek Harness backend cannot map MCP server "${name}" to a DSH mcp-client config `
        + '(expected a string command or url)',
      );
    }
    return {
      id: `cadre-mcp-${serverName}`,
      name: '@deepseek-ai/dsh-mcp-client',
      config,
    };
  }

  private async readWorkspaceMcpServers(worktreePath: string): Promise<Record<string, unknown>> {
    try {
      const raw = JSON.parse(await readFile(join(worktreePath, '.dsh', 'mcp.json'), 'utf-8')) as unknown;
      if (!isRecord(raw) || !isRecord(raw['mcpServers'])) return {};
      return raw['mcpServers'];
    } catch {
      return {};
    }
  }

  private async buildPatchEntries(
    invocation: AgentInvocation,
    worktreePath: string,
  ): Promise<Array<Record<string, unknown>>> {
    const entries: Array<Record<string, unknown>> = [];
    const model = invocation.modelOverride ?? this.model;
    const effort = model === undefined ? undefined : (invocation.effort ?? this.reasoningEffort);
    if (
      model === undefined
      && (this.provider !== undefined || invocation.effort !== undefined || this.reasoningEffort !== undefined)
    ) {
      this.logger.debug(
        'DeepSeek Harness backend ignored provider/reasoningEffort because no model override was configured',
      );
    }
    if (model !== undefined) {
      entries.push({
        id: 'agent-default-model',
        config: {
          provider: this.provider ?? 'deepseek-official',
          model,
          ...(effort !== undefined ? { reasoningEffort: effort } : {}),
        },
      });
    }

    const workspaceServers = await this.readWorkspaceMcpServers(worktreePath);
    const servers: Record<string, unknown> = {
      ...workspaceServers,
      ...(invocation.mcpServers ?? {}),
    };
    const mcpEntries = Object.entries(servers).map(([name, raw]) => {
      if (!isRecord(raw)) {
        throw new Error(`DeepSeek Harness backend MCP server "${name}" config must be an object`);
      }
      return this.mapMcpServer(name, raw);
    });
    if (mcpEntries.length > 0) entries.push({ insert: mcpEntries });
    return entries;
  }

  private async withPatchFile<T>(
    entries: readonly Record<string, unknown>[],
    options: AgentInvocationOptions | undefined,
    run: (patchPath: string | undefined, options: AgentInvocationOptions | undefined) => Promise<T>,
  ): Promise<T> {
    if (entries.length === 0) return run(undefined, options);
    const dir = await mkdtemp(join(tmpdir(), 'cadre-dsh-'));
    try {
      const patchPath = join(dir, 'patch.yml');
      await writeFile(patchPath, JSON.stringify(entries), { encoding: 'utf-8', mode: 0o600 });
      const nextOptions: AgentInvocationOptions | undefined = options === undefined
        ? { readableRoots: [dir] }
        : { ...options, readableRoots: [...(options.readableRoots ?? []), dir] };
      return await run(patchPath, nextOptions);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  }

  async invoke(
    invocation: AgentInvocation,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult> {
    const patchEntries = await this.buildPatchEntries(invocation, worktreePath);
    const stdin = await this.buildPrompt(invocation, worktreePath);
    const timeout = invocation.timeout ?? this.config.agent.timeout ?? 120_000;
    const effectiveModel = invocation.modelOverride ?? this.model;

    return this.withPatchFile(patchEntries, options, (patchPath, invocationOptions) => {
      const args = ['--profile', this.profile];
      if (patchPath) args.push('--patch', patchPath);
      if (this.extraArgs.length > 0) args.push(...this.extraArgs);
      args.push('--json');
      if (this.permissionMode) args.push('--permission-mode', this.permissionMode);
      args.push('--approval-policy', this.approvalPolicy);
      for (const dir of invocation.addDirs ?? []) args.push('--add-dir', dir);
      args.push('-');

      return runCliInvocation({
        cliCommand: this.cliCommand,
        args,
        stdin,
        invocation,
        worktreePath,
        config: this.config,
        logger: this.logger,
        backendName: this.name,
        timeout,
        options: invocationOptions,
        effectiveModel,
        parseResult: (r) => {
          const parsed = parseDshJsonl(r.stdout, effectiveModel);
          if (!parsed.isJsonl) {
            const success = r.exitCode === 0 && !r.timedOut;
            const usage = parseTokenUsageWithSource(r, effectiveModel, this.structuredUsageOnly);
            const transient = success ? {} : classifyTransientFailure(r.stderr);
            return {
              success,
              terminal: { status: 'incomplete' as const },
              stdout: r.stdout,
              tokenUsage: usage.tokenUsage,
              tokenUsageSource: usage.source,
              error: success ? undefined : (r.stderr.trim() || `Exit code: ${r.exitCode}`),
              ...transient,
            };
          }

          const success = r.exitCode === 0
            && !r.timedOut
            && parsed.terminal.status === 'complete'
            && parsed.errorEvents.length === 0;
          const extraErrorText = [parsed.errorMessage, ...parsed.errorEvents].filter(Boolean).join('\n');
          const transient = success
            ? {}
            : classifyTransientFailure(r.stderr, undefined, extraErrorText);
          return {
            success,
            terminal: parsed.terminal,
            stdout: parsed.textContent,
            rawStdout: r.stdout,
            tokenUsage: parsed.tokenUsage,
            tokenUsageSource: parsed.tokenUsage ? 'jsonl' as const : 'none' as const,
            toolCalls: parsed.toolCalls,
            events: parsed.events,
            error: success
              ? undefined
              : (parsed.errorMessage || parsed.errorEvents.join('; ') || r.stderr.trim() || `Exit code: ${r.exitCode}`),
            ...transient,
            ...(parsed.retryAfterMs !== undefined ? { retryAfterMs: parsed.retryAfterMs } : {}),
          };
        },
      });
    });
  }
}

/**
 * Backend that invokes CADRE agents via Google's Antigravity CLI (`agy`).
 */
export class AntigravityBackend implements AgentBackend {
  readonly name = 'antigravity';

  private readonly cliCommand: string;
  private readonly agentDir: string;
  private readonly outputFormat: AntigravityOutputFormat;
  private readonly mode: AntigravityMode | undefined;
  private readonly model: string | undefined;
  private readonly effort: AntigravityEffortLevel | undefined;
  private readonly useSandbox: boolean;
  private readonly dangerouslySkipPermissions: boolean;
  private readonly disableSlashCommands: boolean;
  private readonly noServer: boolean;
  private readonly printTimeout: string | undefined;
  private readonly extraArgs: readonly string[];
  private readonly defaultTimeout: number;
  private readonly structuredUsageOnly: boolean;

  constructor(
    private readonly config: BackendRuntimeConfig,
    private readonly logger: LoggerLike,
  ) {
    const options = getAgentBackendOptions<AntigravityBackendOptions>(config, this.name);
    this.cliCommand = options?.cliCommand?.trim() || 'agy';
    this.agentDir = options?.agentDir?.trim() || 'agents';
    this.outputFormat = options?.outputFormat ?? 'json';
    this.mode = options?.mode;
    this.model = options?.model?.trim() || undefined;
    this.effort = options?.effort;
    this.useSandbox = options?.sandbox ?? false;
    this.dangerouslySkipPermissions = options?.dangerouslySkipPermissions ?? false;
    this.disableSlashCommands = options?.disableSlashCommands ?? false;
    this.noServer = options?.noServer ?? false;
    this.printTimeout = options?.printTimeout?.trim() || undefined;
    this.extraArgs = options?.extraArgs ?? [];
    this.defaultTimeout = config.agent.timeout ?? 120_000;
    this.structuredUsageOnly = options?.structuredUsageOnly ?? false;
  }

  async init(): Promise<void> {
    this.logger.debug(`AntigravityBackend initialized (cli: ${this.cliCommand}, outputFormat: ${this.outputFormat})`);
  }

  private async readAgentInstructions(agent: string, worktreePath: string): Promise<string> {
    try {
      const agentDir = isAbsolute(this.agentDir) ? this.agentDir : resolve(worktreePath, this.agentDir);
      return (await readFile(join(agentDir, `${agent}.md`), 'utf-8')).trim();
    } catch {
      // Agent files are optional for generic framework consumers; CADRE scaffolds them.
      return '';
    }
  }

  private async buildPrompt(invocation: AgentInvocation, worktreePath: string): Promise<string> {
    const agentInstructions = await this.readAgentInstructions(invocation.agent, worktreePath);
    const task = invocation.prompt ?? `Read your context file at: ${invocation.contextPath}`;
    const separator = invocation.promptSeparator ?? '\n\n';
    return [agentInstructions, invocation.systemPrompt?.trim(), task]
      .filter((part): part is string => part !== undefined && part.length > 0)
      .join(separator);
  }

  private buildArgs(prompt: string, invocation: AgentInvocation, model: string | undefined): string[] {
    const args: string[] = [...this.extraArgs, '-p', prompt, '--output-format', this.outputFormat];

    if (this.mode) {
      args.push('--mode', this.mode);
    }
    if (model) {
      args.push('--model', model);
    }
    const effort = invocation.effort ?? this.effort;
    if (effort) {
      args.push('--effort', effort);
    }
    if (this.useSandbox) {
      args.push('--sandbox');
    }
    if (this.dangerouslySkipPermissions) {
      args.push('--dangerously-skip-permissions');
    }
    if (this.disableSlashCommands) {
      args.push('--disable-slash-commands');
    }
    if (this.noServer) {
      args.push('--no-server');
    }
    if (this.printTimeout) {
      args.push('--print-timeout', this.printTimeout);
    }
    for (const dir of invocation.addDirs ?? []) {
      args.push('--add-dir', dir);
    }
    return args;
  }

  async invoke(
    invocation: AgentInvocation,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult> {
    const prompt = await this.buildPrompt(invocation, worktreePath);
    const model = invocation.modelOverride ?? this.model;
    const timeout = invocation.timeout ?? this.defaultTimeout;
    const args = this.buildArgs(prompt, invocation, model);

    return runCliInvocation({
      cliCommand: this.cliCommand,
      args,
      invocation,
      worktreePath,
      config: this.config,
      logger: this.logger,
      backendName: this.name,
      timeout,
      options,
      effectiveModel: model,
      parseResult: (r) => {
        if (this.outputFormat === 'stream-json') {
          const parsed = parseAntigravityStreamJson(r.stdout, model);
          if (parsed.isStreamJson) {
            const success = r.exitCode === 0
              && !r.timedOut
              && parsed.terminal.status === 'complete'
              && parsed.errorEvents.length === 0;
            const extraErrorText = [parsed.errorMessage, ...parsed.errorEvents].filter(Boolean).join('\n');
            const transient = success
              ? {}
              : classifyTransientFailure(r.stderr, undefined, extraErrorText);
            return {
              success,
              terminal: parsed.terminal,
              ...(parsed.observedModel ? { observedModel: parsed.observedModel } : {}),
              ...(parsed.providerCostUsd !== undefined ? { providerCostUsd: parsed.providerCostUsd } : {}),
              stdout: parsed.textContent,
              rawStdout: r.stdout,
              tokenUsage: parsed.tokenUsage,
              tokenUsageSource: parsed.tokenUsage ? 'jsonl' as const : 'none' as const,
              toolCalls: parsed.toolCalls.map((tc) => ({ name: tc.name, status: tc.status })),
              events: parsed.events,
              error: success
                ? undefined
                : (parsed.errorMessage || r.stderr.trim() || `Exit code: ${r.exitCode}`),
              ...transient,
            };
          }
        } else {
          const envelope = parseAntigravityJsonEnvelope(r.stdout, model);
          if (envelope) {
            const success = r.exitCode === 0 && !r.timedOut && !envelope.isError;
            const error = success
              ? undefined
              : (envelope.errorMessage || r.stderr.trim() || `Exit code: ${r.exitCode}`);
            const transient = success
              ? {}
              : classifyTransientFailure(r.stderr, undefined, envelope.errorMessage);
            const usageParsed = envelope.tokenUsage
              ? { tokenUsage: envelope.tokenUsage as TokenUsageDetail | number | null, source: 'json-envelope' as const }
              : this.structuredUsageOnly
                ? { tokenUsage: null, source: 'none' as const }
                : parseTokenUsageWithSource(r, model, false);
            return {
              success,
              terminal: envelope.terminal,
              ...(envelope.providerCostUsd !== undefined ? { providerCostUsd: envelope.providerCostUsd } : {}),
              stdout: envelope.response ?? r.stdout,
              rawStdout: r.stdout,
              tokenUsage: usageParsed.tokenUsage,
              tokenUsageSource: usageParsed.source,
              error,
              ...transient,
            };
          }
        }

        const success = r.exitCode === 0 && !r.timedOut;
        const transient = success ? {} : classifyTransientFailure(r.stderr);
        const usageParsed = parseTokenUsageWithSource(r, model, this.structuredUsageOnly);
        return {
          success,
          terminal: { status: 'incomplete' as const },
          stdout: r.stdout,
          tokenUsage: usageParsed.tokenUsage,
          tokenUsageSource: usageParsed.source,
          error: success ? undefined : (r.stderr.trim() || `Exit code: ${r.exitCode}`),
          ...transient,
        };
      },
    });
  }
}
