import { isAbsolute, join, resolve } from 'node:path';
import { writeFile, readFile, unlink, mkdir, access } from 'node:fs/promises';
import { constants } from 'node:fs';
import type { AgentInvocation, AgentResult, AgentTerminal, TokenUsageDetail } from '../context/types.js';
import type { TimeoutAxis } from '../sandbox/types.js';
import { spawnProcess, stripVSCodeEnv, trackProcess, type ProcessResult } from '../commands/exec.js';
import { isRecord, readFiniteNumber } from '../../internal/guards.js';
import type {
  AgentInvocationOptions,
  BackendRuntimeConfig,
  InvocationFallback,
  LoggerLike,
  PhysicalInvocationEvent,
} from './contract.js';

/** Structured error detail accepted by {@link classifyTransientFailure}. */
export interface TransientFailureDetail {
  errorType?: string;
  message?: string;
  statusCode?: number;
  data?: Record<string, unknown>;
}

/** Normalized result fields returned by a backend-specific CLI output parser. */
export interface ParsedCliInvocationResult {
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
}

/** Parameters for the shared CLI invocation pipeline helper. */
export interface CliInvocationParams<TUsage = unknown> {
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
  /** Allow ephemeral localhost TCP bind/connect inside `online-agent` confinement. */
  allowLocalLoopback?: boolean;
  /** Optional relative-path files seeded into per-invocation scratch `HOME` when confined. */
  scratchHomeFiles?: Readonly<Record<string, string>>;
  /** Existing direct CLI receipt path. Confined processes require a secured reader. */
  usageFilePath?: string;
  readUsageReceipt?: () => Promise<string | undefined>;
  /** Optional parser turning the raw usage receipt JSON string into a backend-specific object. */
  parseUsageFile?: (rawJson: string) => TUsage | null;
  /** Backend-specific parser/classifier turning raw process output into AgentResult fields. */
  parseResult?: (
    processResult: ProcessResult,
    usageFileResult: TUsage | null,
  ) => ParsedCliInvocationResult;
}

export { isRecord, readFiniteNumber };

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
 * Build environment variables for an unconfined agent subprocess.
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
 * Build minimal CADRE environment overrides merged onto a `SandboxExecutor`'s
 * confined baseline without clobbering sandbox `HOME`/`TMPDIR`/`PATH`.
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
 * Read optional plain `{agent}.md` role instructions from `agentDir` and
 * assemble the combined prompt for backends that pass role instructions inline.
 */
export async function readInlineAgentPrompt(
  agentDir: string,
  invocation: AgentInvocation,
  worktreePath: string,
): Promise<string> {
  let agentInstructions = '';
  try {
    const resolvedDir = isAbsolute(agentDir) ? agentDir : resolve(worktreePath, agentDir);
    agentInstructions = (await readFile(join(resolvedDir, `${invocation.agent}.md`), 'utf-8')).trim();
  } catch {
    // Agent files are optional for generic framework consumers; CADRE scaffolds them.
  }
  const task = invocation.prompt ?? `Read your context file at: ${invocation.contextPath}`;
  const separator = invocation.promptSeparator ?? '\n\n';
  return [agentInstructions, invocation.systemPrompt?.trim(), task]
    .filter((part): part is string => part !== undefined && part.length > 0)
    .join(separator);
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
 * Classify a failed agent invocation's stderr / structured errors into a
 * normalized transient failure kind (`'rate-limit' | 'transport'`) and optional
 * server-hinted `retryAfterMs`.
 */
export function classifyTransientFailure(
  stderr: string,
  sessionErrors: readonly TransientFailureDetail[] = [],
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
 * Backend-agnostic plain-text regex fallback for extracting a total token count.
 * When `structuredUsageOnly` is true, returns `{ tokenUsage: null, source: 'none' }`.
 */
export function parsePlainTextTokenUsage(
  result: Pick<ProcessResult, 'stdout' | 'stderr'>,
  structuredUsageOnly = false,
): { tokenUsage: number | null; source: 'text' | 'none' } {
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
 * process tracking, timeout/abort forwarding, optional usage-receipt read &
 * cleanup, output existence check, and structured lifecycle logging.
 */
export async function runCliInvocation<TUsage = unknown>(
  params: CliInvocationParams<TUsage>,
): Promise<AgentResult> {
  return (await runPhysicalInvocation(params)).result;
}

export async function runPhysicalInvocation<TUsage = unknown>(
  params: CliInvocationParams<TUsage>,
  reason: PhysicalInvocationEvent['reason'] = 'initial',
  fallbackFor?: (result: AgentResult) => InvocationFallback | undefined,
): Promise<{ result: AgentResult; fallback: InvocationFallback | undefined }> {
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

async function executeCliInvocation<TUsage>(params: CliInvocationParams<TUsage>): Promise<AgentResult> {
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
    usageFilePath,
    readUsageReceipt,
    parseUsageFile,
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
      ...(params.allowLocalLoopback || options.allowLocalLoopback ? { allowLocalLoopback: true } : {}),
      ...(params.scratchHomeFiles !== undefined ? { scratchHomeFiles: params.scratchHomeFiles } : {}),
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
      child.stdin?.on('error', (error) => logger.debug(`Agent input stream closed: ${error.message}`));
      child.stdin?.end(stdin, 'utf8');
    }
    processResult = await promise;
  }
  const cancelled = processResult.cancelled === true || options?.signal?.aborted === true;

  let usageFileResult: TUsage | null = null;
  if (readUsageReceipt) {
    const usageJson = await readUsageReceipt();
    if (usageJson !== undefined && parseUsageFile) {
      usageFileResult = parseUsageFile(usageJson);
    }
  } else if (usageFilePath) {
    try {
      const usageJson = await readFile(usageFilePath, 'utf-8');
      if (parseUsageFile) {
        usageFileResult = parseUsageFile(usageJson);
      }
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

  const parsed: ParsedCliInvocationResult = parseResult
    ? parseResult(processResult, usageFileResult)
    : (() => {
        const output = parsePlainTextTokenUsage(processResult, false);
        const ok = processResult.exitCode === 0 && !processResult.timedOut && !cancelled;
        return {
          success: ok,
          tokenUsage: output.tokenUsage,
          tokenUsageSource: output.source,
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
    : (parsePlainTextTokenUsage(processResult, false).tokenUsage ?? 0);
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
