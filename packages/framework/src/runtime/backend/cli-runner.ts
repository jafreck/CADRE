import { isAbsolute, join, resolve } from 'node:path';
import { readFile, unlink, access } from 'node:fs/promises';
import { constants } from 'node:fs';
import type { AgentInvocation, AgentResult, AgentTerminal, TokenUsageDetail } from '../context/types.js';
import type { SandboxExecutor } from '../sandbox/types.js';
import type { CommandExecRequest, CommandExecResult, CommandExecutor } from '../types.js';
import { spawnProcess, stripVSCodeEnv, trackProcess, type ProcessResult } from '../commands/exec.js';
import {
  ThreeAxisTimeoutController,
  type MonotonicTimeoutAxis,
} from '../process/three-axis-timeout.js';
import { isRecord, readFiniteNumber } from '../../internal/guards.js';
import {
  classifyTransientFailure,
  parseRetryAfterMs,
  type TransientFailureDetail,
} from './transient-errors.js';
import type {
  AgentInvocationOptions,
  BackendRuntimeConfig,
  InvocationFallback,
  LoggerLike,
  PhysicalInvocationEvent,
} from './contract.js';

export { isRecord, readFiniteNumber, classifyTransientFailure, parseRetryAfterMs, type TransientFailureDetail };

/** Normalized result fields returned by a backend-specific CLI output parser. */
export interface ParsedCliInvocationResult {
  success: boolean;
  terminal?: AgentTerminal;
  observedModel?: string;
  providerCostUsd?: number;
  stdout?: string;
  rawStdout?: string;
  tokenUsage?: TokenUsageDetail | null;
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
export interface CliInvocationParams<TUsage = unknown, TAgent extends string = string> {
  cliCommand: string;
  args: string[];
  stdin?: string;
  invocation: AgentInvocation<TAgent>;
  worktreePath: string;
  config: BackendRuntimeConfig;
  logger: LoggerLike;
  backendName: string;
  timeout: number;
  options?: AgentInvocationOptions;
  effectiveModel?: string;
  /** Prefix for injected invocation metadata env vars (defaults to `'CADRE'`). Pass `''` to disable. */
  envPrefix?: string;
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

async function fsExists(path: string): Promise<boolean> {
  if (!path) return false;
  try {
    await access(path, constants.F_OK);
    return true;
  } catch {
    return false;
  }
}

function buildEnv(
  overrides: Record<string, string | undefined>,
  config: BackendRuntimeConfig,
): Record<string, string | undefined> {
  const env = stripVSCodeEnv({ ...process.env, ...overrides });

  if (config.environment.extraPath.length > 0) {
    const separator = process.platform === 'win32' ? ';' : ':';
    env['PATH'] = [...config.environment.extraPath, env['PATH'] ?? ''].join(separator);
  }

  return env;
}

function buildAgentEnvOverrides(
  invocation: AgentInvocation,
  worktreePath: string,
  envPrefix = 'CADRE',
): Record<string, string> {
  if (!envPrefix) return {};
  const prefix = envPrefix.endsWith('_') ? envPrefix : `${envPrefix}_`;
  const env: Record<string, string> = {
    [`${prefix}WORK_ITEM_ID`]: invocation.workItemId,
    [`${prefix}WORKTREE_PATH`]: worktreePath,
    [`${prefix}PHASE`]: String(invocation.phase),
  };
  if (invocation.sessionId) {
    env[`${prefix}SESSION_ID`] = invocation.sessionId;
  }
  return env;
}

/**
 * Adapt a {@link SandboxExecutor} into a unified {@link CommandExecutor} using
 * the `'online-agent'` profile.
 */
function adaptSandboxExecutor(
  sandbox: SandboxExecutor,
  sandboxOverrides?: {
    allowLocalLoopback?: boolean;
    scratchHomeFiles?: Readonly<Record<string, string>>;
  },
): CommandExecutor {
  return {
    confined: sandbox.confined,
    supportsWritableRoots: true,
    async run(request: CommandExecRequest): Promise<CommandExecResult> {
      const res = await sandbox.exec({
        command: request.command,
        args: request.args,
        cwd: request.cwd ?? process.cwd(),
        profile: 'online-agent',
        env: request.env,
        ...(request.stdin !== undefined ? { stdin: request.stdin } : {}),
        ...(request.writableRoots !== undefined ? { writableRoots: request.writableRoots } : {}),
        ...(request.readableRoots !== undefined ? { readableRoots: request.readableRoots } : {}),
        ...(sandboxOverrides?.allowLocalLoopback ? { allowLocalLoopback: true } : {}),
        ...(sandboxOverrides?.scratchHomeFiles !== undefined
          ? { scratchHomeFiles: sandboxOverrides.scratchHomeFiles }
          : {}),
        timeoutMs: request.timeoutMs,
        ...(request.inactivityTimeoutMs !== undefined ? { inactivityTimeoutMs: request.inactivityTimeoutMs } : {}),
        ...(request.progressTimeoutMs !== undefined ? { progressTimeoutMs: request.progressTimeoutMs } : {}),
        ...(request.isProgressChunk !== undefined ? { isProgressChunk: request.isProgressChunk } : {}),
        ...(request.onData !== undefined ? { onOutputChunk: request.onData } : {}),
        ...(request.signal !== undefined ? { signal: request.signal } : {}),
      });
      return {
        exitCode: res.exitCode,
        stdout: res.stdout,
        stderr: res.stderr,
        durationMs: res.durationMs,
        timedOut: res.timedOut,
        ...(res.timeoutAxis !== undefined ? { timeoutAxis: res.timeoutAxis } : {}),
        ...(res.cancelled !== undefined ? { cancelled: res.cancelled } : {}),
        ...(res.signal !== undefined ? { signal: res.signal } : {}),
      };
    },
  };
}

/** Default unconfined host {@link CommandExecutor} backed by `spawnProcess` + `trackProcess`. */
function createDirectHostExecutor(config: BackendRuntimeConfig, logger: LoggerLike): CommandExecutor {
  return {
    confined: false,
    supportsWritableRoots: false,
    async run(request: CommandExecRequest): Promise<CommandExecResult> {
      if (request.signal?.aborted) {
        return {
          exitCode: null,
          stdout: '',
          stderr: 'Aborted before start',
          durationMs: 0,
          timedOut: false,
          cancelled: true,
        };
      }
      const env = buildEnv({ ...(request.env ?? {}) }, config);
      const useThreeAxis =
        request.inactivityTimeoutMs !== undefined || request.progressTimeoutMs !== undefined;

      if (!useThreeAxis) {
        const { promise, process: child } = spawnProcess(
          request.command,
          [...(request.args ?? [])],
          {
            cwd: request.cwd,
            env,
            ...(request.shell !== undefined ? { shell: request.shell } : {}),
            timeout: request.timeoutMs,
            exitCloseGraceMs: 1200,
            onData: request.onData,
            signal: request.signal,
          },
        );
        trackProcess(child);
        child.stdin?.on('error', (error) => logger.debug(`Agent input stream closed: ${error.message}`));
        if (request.stdin !== undefined) {
          child.stdin?.end(request.stdin, 'utf8');
        } else {
          child.stdin?.end();
        }
        const res = await promise;
        return {
          exitCode: res.exitCode,
          stdout: res.stdout,
          stderr: res.stderr,
          durationMs: res.duration,
          timedOut: res.timedOut,
          ...(res.cancelled !== undefined ? { cancelled: res.cancelled } : {}),
          ...(res.signal ? { signal: res.signal } : {}),
        };
      }

      const controller = new AbortController();
      let timedOut = false;
      let timeoutAxis: MonotonicTimeoutAxis | undefined;
      let timeoutController: ThreeAxisTimeoutController | undefined;

      const onParentAbort = (): void => {
        timeoutController?.dispose();
        if (!controller.signal.aborted) {
          controller.abort(request.signal?.reason);
        }
      };
      request.signal?.addEventListener('abort', onParentAbort, { once: true });

      timeoutController = new ThreeAxisTimeoutController({
        inactivityTimeoutMs: request.inactivityTimeoutMs,
        progressTimeoutMs: request.progressTimeoutMs,
        totalTimeoutMs: request.timeoutMs,
        onTimeout: (axis) => {
          if (controller.signal.aborted) return;
          timedOut = true;
          timeoutAxis = axis;
          controller.abort(new Error(`Agent timed out on ${axis} axis`));
        },
      });

      try {
        const { promise, process: child } = spawnProcess(
          request.command,
          [...(request.args ?? [])],
          {
            cwd: request.cwd,
            env,
            ...(request.shell !== undefined ? { shell: request.shell } : {}),
            exitCloseGraceMs: 1200,
            onData: (chunk, stream) => {
              timeoutController!.noteActivity();
              if (request.isProgressChunk?.(chunk, stream)) {
                timeoutController!.noteProgress();
              }
              request.onData?.(chunk, stream);
            },
            signal: controller.signal,
          },
        );
        trackProcess(child);
        child.stdin?.on('error', (error) => logger.debug(`Agent input stream closed: ${error.message}`));
        if (request.stdin !== undefined) {
          child.stdin?.end(request.stdin, 'utf8');
        } else {
          child.stdin?.end();
        }
        const res = await promise;
        const cancelled = !timedOut && (res.cancelled === true || request.signal?.aborted === true);
        return {
          exitCode: res.exitCode,
          stdout: res.stdout,
          stderr: res.stderr,
          durationMs: res.duration,
          timedOut: timedOut || res.timedOut,
          ...(timeoutAxis !== undefined ? { timeoutAxis } : {}),
          ...(cancelled ? { cancelled: true } : {}),
          ...(res.signal ? { signal: res.signal } : {}),
        };
      } finally {
        timeoutController.dispose();
        request.signal?.removeEventListener('abort', onParentAbort);
      }
    },
  };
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
    // Agent files are optional for generic framework consumers.
  }
  const task = invocation.prompt ?? `Read your context file at: ${invocation.contextPath}`;
  const separator = invocation.promptSeparator ?? '\n\n';
  return [agentInstructions, invocation.systemPrompt?.trim(), task]
    .filter((part): part is string => part !== undefined && part.length > 0)
    .join(separator);
}

/**
 * Backend-agnostic plain-text regex fallback for extracting an estimated token usage detail.
 * When `structuredUsageOnly` is true or no usage pattern matches, returns `{ tokenUsage: null, source: 'none' }`.
 */
export function parsePlainTextTokenUsage(
  result: Pick<ProcessResult, 'stdout' | 'stderr'>,
  structuredUsageOnly = false,
  model?: string,
): { tokenUsage: TokenUsageDetail | null; source: 'text' | 'none' } {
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
      if (Number.isSafeInteger(count)) {
        return {
          tokenUsage: {
            input: 0,
            output: 0,
            total: count,
            model: model ?? 'unknown',
            status: 'estimated',
          },
          source: 'text',
        };
      }
    }
  }

  return { tokenUsage: null, source: 'none' };
}

/**
 * Shared CLI invocation helper for agent backends.
 *
 * Routes execution through a single unified {@link CommandExecutor} contract
 * (explicit `options.executor`, adapted `options.sandbox`, or direct host
 * execution), handles usage receipts, output existence checks, and lifecycle logging.
 */
export async function runCliInvocation<TUsage = unknown, TAgent extends string = string>(
  params: CliInvocationParams<TUsage, TAgent>,
): Promise<AgentResult<TAgent>> {
  return (await runPhysicalInvocation(params)).result;
}

export async function runPhysicalInvocation<TUsage = unknown, TAgent extends string = string>(
  params: CliInvocationParams<TUsage, TAgent>,
  reason: PhysicalInvocationEvent['reason'] = 'initial',
  fallbackFor?: (result: AgentResult<TAgent>) => InvocationFallback | undefined,
): Promise<{ result: AgentResult<TAgent>; fallback: InvocationFallback | undefined }> {
  const { onInvocation, signal } = params.options ?? {};
  const isConfined = params.options?.executor
    ? params.options.executor.confined
    : Boolean(params.options?.sandbox?.confined);
  if (isConfined && params.usageFilePath && !params.readUsageReceipt) {
    throw new Error('Confined usage receipts require a secured readUsageReceipt callback');
  }
  if (onInvocation) {
    signal?.throwIfAborted();
    await onInvocation({ phase: 'before', reason });
  }
  let result: AgentResult<TAgent>;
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

async function executeCliInvocation<TUsage, TAgent extends string>(
  params: CliInvocationParams<TUsage, TAgent>,
): Promise<AgentResult<TAgent>> {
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
    envPrefix,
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

  const overrides = {
    ...options?.env,
    ...buildAgentEnvOverrides(invocation, worktreePath, envPrefix),
  };

  const executor: CommandExecutor = options?.executor
    ? options.executor
    : options?.sandbox
      ? adaptSandboxExecutor(options.sandbox, {
          allowLocalLoopback: params.allowLocalLoopback || options.allowLocalLoopback,
          scratchHomeFiles: params.scratchHomeFiles,
        })
      : createDirectHostExecutor(config, logger);

  const execEnv =
    options?.executor && !options.executor.confined
      ? buildEnv(overrides, config)
      : overrides;

  const execResult = await executor.run({
    command: cliCommand,
    args,
    cwd: worktreePath,
    env: execEnv,
    ...(stdin !== undefined ? { stdin } : {}),
    ...(options?.writableRoots !== undefined ? { writableRoots: options.writableRoots } : {}),
    ...(options?.readableRoots !== undefined ? { readableRoots: options.readableRoots } : {}),
    timeoutMs: timeout,
    ...(options?.inactivityTimeoutMs !== undefined ? { inactivityTimeoutMs: options.inactivityTimeoutMs } : {}),
    ...(options?.progressTimeoutMs !== undefined ? { progressTimeoutMs: options.progressTimeoutMs } : {}),
    ...(options?.isProgressChunk !== undefined ? { isProgressChunk: options.isProgressChunk } : {}),
    ...(options?.onData !== undefined ? { onData: options.onData } : {}),
    ...(options?.signal !== undefined ? { signal: options.signal } : {}),
  });

  const timeoutAxis = execResult.timeoutAxis;
  const processResult: ProcessResult = {
    exitCode: execResult.exitCode,
    stdout: execResult.stdout,
    stderr: execResult.stderr,
    signal: (execResult.signal ?? null) as NodeJS.Signals | null,
    timedOut: execResult.timedOut,
    ...(execResult.cancelled !== undefined ? { cancelled: execResult.cancelled } : {}),
    duration: execResult.durationMs,
  };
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
        const output = parsePlainTextTokenUsage(processResult, false, params.effectiveModel);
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
  const error = cancelled ? 'Agent invocation cancelled' : parsed.error;
  const stdout = parsed.stdout ?? processResult.stdout;
  const rawStdout = parsed.rawStdout;
  const tokenUsage =
    parsed.tokenUsage !== undefined
      ? parsed.tokenUsage
      : parsePlainTextTokenUsage(processResult, false, params.effectiveModel).tokenUsage;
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
      parsed.failureMessage ??
        `Agent ${invocation.agent} failed (exit: ${processResult.exitCode}, timeout: ${processResult.timedOut}${cancelled ? ', cancelled: true' : ''})`,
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
