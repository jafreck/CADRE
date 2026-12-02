import { join } from 'node:path';
import { writeFile } from 'node:fs/promises';
import { mkdir, access } from 'node:fs/promises';
import { constants } from 'node:fs';
import type { AgentInvocation, AgentResult, TokenUsageDetail } from '../context/types.js';
import { spawnProcess, stripVSCodeEnv, trackProcess, type ProcessResult } from '../commands/exec.js';
import {
  getAgentBackendOptions,
  type AgentInvocationOptions,
  type BackendLoggerLike,
  type BackendRuntimeConfig,
  type AgentBackend,
  type CopilotEffortLevel,
} from './contract.js';

export type { AgentBackend, AgentInvocationOptions, BackendLoggerLike, BackendRuntimeConfig } from './contract.js';

interface CopilotBackendOptions {
  cliCommand?: string;
  agentDir?: string;
  effort?: CopilotEffortLevel;
  allowAllTools?: boolean;
  allowAllPaths?: boolean;
}

interface ClaudeBackendOptions {
  cliCommand?: string;
  allowedTools?: string;
}

async function fsExists(path: string): Promise<boolean> {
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

interface ParsedCopilotJsonl {
  isJsonl: boolean;
  reconstructedStdout: string;
  tokenUsage: TokenUsageDetail | null;
  premiumRequests?: number;
}

function readNumericField(record: Record<string, unknown>, keys: string[]): number | undefined {
  for (const key of keys) {
    const value = record[key];
    if (typeof value === 'number' && Number.isFinite(value)) {
      return value;
    }
  }
  return undefined;
}

/**
 * Parse Copilot CLI JSONL output (`--output-format json`).
 *
 * Extracts:
 * - `assistant.message` events: accumulates `data.outputTokens` and concatenates `data.content`
 * - `result` events: extracts `usage.premiumRequests` and any structured token fields
 * - Non-JSON lines: preserved in reconstructed stdout for backward compatibility
 */
function parseCopilotJsonl(stdout: string, model?: string): ParsedCopilotJsonl {
  const lines = stdout.split(/\r?\n/);
  let jsonEventCount = 0;
  let accumulatedOutputTokens = 0;
  let resultInput: number | undefined;
  let resultOutput: number | undefined;
  let resultCachedInput: number | undefined;
  let premiumRequests: number | undefined;
  const contentParts: string[] = [];

  for (const line of lines) {
    const trimmed = line.trim();
    if (!trimmed) continue;

    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      contentParts.push(line);
      continue;
    }

    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      contentParts.push(line);
      continue;
    }

    const event = parsed as Record<string, unknown>;
    if (typeof event['type'] !== 'string') {
      continue;
    }

    jsonEventCount++;
    const eventType = event['type'];

    if (eventType === 'assistant.message') {
      const data = event['data'];
      if (data && typeof data === 'object' && !Array.isArray(data)) {
        const dataRec = data as Record<string, unknown>;
        if (typeof dataRec['content'] === 'string' && dataRec['content'].length > 0) {
          contentParts.push(dataRec['content']);
        }
        const outTokens = readNumericField(dataRec, ['outputTokens', 'output_tokens']);
        if (outTokens !== undefined && outTokens > 0) {
          accumulatedOutputTokens += outTokens;
        }
      }
    } else if (eventType === 'result') {
      const usageSource =
        (event['usage'] && typeof event['usage'] === 'object' && !Array.isArray(event['usage'])
          ? (event['usage'] as Record<string, unknown>)
          : undefined) ??
        (event['data'] &&
        typeof event['data'] === 'object' &&
        !Array.isArray(event['data']) &&
        (event['data'] as Record<string, unknown>)['usage'] &&
        typeof (event['data'] as Record<string, unknown>)['usage'] === 'object'
          ? ((event['data'] as Record<string, unknown>)['usage'] as Record<string, unknown>)
          : undefined);

      if (usageSource) {
        const prem = readNumericField(usageSource, ['premiumRequests', 'premium_requests']);
        if (prem !== undefined) {
          premiumRequests = prem;
        }
        const inp = readNumericField(usageSource, ['input', 'inputTokens', 'input_tokens']);
        const out = readNumericField(usageSource, ['output', 'outputTokens', 'output_tokens']);
        const cached = readNumericField(usageSource, ['cachedInput', 'cachedInputTokens', 'cached_input_tokens', 'cache_read_input_tokens']);
        if (inp !== undefined) resultInput = inp;
        if (out !== undefined) resultOutput = out;
        if (cached !== undefined) resultCachedInput = cached;
      }
    }
  }

  if (jsonEventCount === 0) {
    return { isJsonl: false, reconstructedStdout: stdout, tokenUsage: null };
  }

  let tokenUsage: TokenUsageDetail | null = null;
  if (resultInput !== undefined || resultOutput !== undefined) {
    tokenUsage = {
      input: resultInput ?? 0,
      output: resultOutput ?? accumulatedOutputTokens,
      model: model ?? 'unknown',
      ...(resultCachedInput !== undefined ? { cachedInput: resultCachedInput } : {}),
    };
  } else if (accumulatedOutputTokens > 0) {
    tokenUsage = {
      input: 0,
      output: accumulatedOutputTokens,
      model: model ?? 'unknown',
    };
  }

  return {
    isJsonl: true,
    reconstructedStdout: contentParts.join('\n'),
    tokenUsage,
    ...(premiumRequests !== undefined ? { premiumRequests } : {}),
  };
}

/**
 * Shared helper: parse token usage from agent output.
 * Supports single-JSON output (Claude CLI), JSONL streams (Copilot CLI),
 * and plain text regex patterns as a fallback.
 */
function parseTokenUsage(result: ProcessResult, model?: string): TokenUsageDetail | number {
  // Try single JSON object output (Claude CLI --output-format json)
  try {
    const parsed = JSON.parse(result.stdout) as Record<string, unknown>;
    if (parsed['usage'] && typeof parsed['usage'] === 'object') {
      const usage = parsed['usage'] as Record<string, unknown>;
      const input = typeof usage['input_tokens'] === 'number' ? usage['input_tokens'] : 0;
      const output = typeof usage['output_tokens'] === 'number' ? usage['output_tokens'] : 0;
      const cacheRead = typeof usage['cache_read_input_tokens'] === 'number' ? usage['cache_read_input_tokens'] : 0;
      const cacheCreate = typeof usage['cache_creation_input_tokens'] === 'number' ? usage['cache_creation_input_tokens'] : 0;
      return input + output + cacheRead + cacheCreate;
    }
  } catch {
    // Not a single JSON object — try JSONL before text patterns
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
 * Shared invoke pipeline: handles process spawn, token parsing, and result
 * construction. Backend-specific arg building and success detection are
 * injected as parameters.
 *
 * @param detectSuccess - Returns `{ success, error, failureMessage? }` where
 *   `failureMessage` overrides the default logger message on failure.
 */
async function runInvokePipeline(
  cliCommand: string,
  args: string[],
  invocation: AgentInvocation,
  worktreePath: string,
  config: BackendRuntimeConfig,
  logger: BackendLoggerLike,
  backendName: string,
  timeout: number,
  detectSuccess: (r: ProcessResult) => { success: boolean; error?: string; failureMessage?: string },
  options?: AgentInvocationOptions,
  effectiveModel?: string,
  parseJsonlStdout = false,
): Promise<AgentResult> {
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

  let stdout = processResult.stdout;
  let rawStdout: string | undefined;
  let tokenUsage: TokenUsageDetail | number;
  let premiumRequests: number | undefined;

  if (parseJsonlStdout) {
    const jsonl = parseCopilotJsonl(processResult.stdout, effectiveModel);
    if (jsonl.isJsonl) {
      rawStdout = processResult.stdout;
      stdout = jsonl.reconstructedStdout;
      premiumRequests = jsonl.premiumRequests;
      tokenUsage = jsonl.tokenUsage ?? parseTokenUsage({ ...processResult, stdout }, effectiveModel);
    } else {
      tokenUsage = parseTokenUsage(processResult, effectiveModel);
    }
  } else {
    tokenUsage = parseTokenUsage(processResult, effectiveModel);
  }

  const outputExists = await fsExists(invocation.outputPath);
  const duration = Date.now() - startTime;
  const { success, error, failureMessage } = detectSuccess(processResult);

  if (success) {
    logger.info(`Agent ${invocation.agent} completed in ${duration}ms`, {
      workItemId: invocation.workItemId,
      phase: invocation.phase,
      sessionId: invocation.sessionId,
      data: { tokenUsage, outputExists, ...(premiumRequests !== undefined ? { premiumRequests } : {}) },
    });
  } else {
    logger.error(
      failureMessage ?? `Agent ${invocation.agent} failed (exit: ${processResult.exitCode}, timeout: ${processResult.timedOut})`,
      {
        workItemId: invocation.workItemId,
        phase: invocation.phase,
        sessionId: invocation.sessionId,
        data: { stderr: processResult.stderr.slice(0, 500) },
      },
    );
  }

  return {
    agent: invocation.agent,
    success,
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
    error,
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

  constructor(
    private readonly config: BackendRuntimeConfig,
    private readonly logger: BackendLoggerLike,
  ) {
    const options = getAgentBackendOptions<CopilotBackendOptions>(config, this.name);
    this.cliCommand = options?.cliCommand?.trim() || 'copilot';
    this.agentDir = options?.agentDir?.trim() || '.github/agents';
    this.defaultTimeout = config.agent.timeout ?? 120_000;
    this.defaultModel = config.agent.model;
    this.effort = options?.effort;
    this.allowAllTools = options?.allowAllTools ?? false;
    this.allowAllPaths = options?.allowAllPaths ?? false;
  }

  async init(): Promise<void> {
    this.logger.debug(`CopilotBackend initialized (cli: ${this.cliCommand})`);
  }

  async invoke(
    invocation: AgentInvocation,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult> {
    const prompt = `Read your context file at: ${invocation.contextPath}`;
    const args = [
      '--agent', invocation.agent,
      '-p', prompt,
      '--no-ask-user',
      '--output-format', 'json',
    ];
    if (this.allowAllTools) args.push('--allow-all-tools');
    if (this.allowAllPaths) args.push('--allow-all-paths');
    if (this.effort) {
      args.push('--effort', this.effort);
    }
    const model = invocation.modelOverride ?? this.defaultModel;
    if (model) {
      args.push('--model', model);
    }
    // Forward MCP server configs to agent subprocess
    if (invocation.mcpServers) {
      for (const [name, cfg] of Object.entries(invocation.mcpServers)) {
        args.push('--additional-mcp-config', JSON.stringify({ mcpServers: { [name]: cfg } }));
      }
    }
    const timeout = invocation.timeout ?? this.defaultTimeout;
    return runInvokePipeline(
      this.cliCommand,
      args,
      invocation,
      worktreePath,
      this.config,
      this.logger,
      'copilot',
      timeout,
      (r) => {
        const invocationError = isCopilotCliInvocationError(r.stderr);
        const success = r.exitCode === 0 && !r.timedOut && !invocationError;
        return {
          success,
          error: success ? undefined : r.stderr.trim() || `Exit code: ${r.exitCode}`,
          failureMessage: r.stderr.includes('No such agent:')
            ? `Agent ${invocation.agent} not found in Copilot agent directory — run 'cadre agents scaffold' or check agentDir config`
            : undefined,
        };
      },
      options,
      model,
      true,
    );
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

  constructor(
    private readonly config: BackendRuntimeConfig,
    private readonly logger: BackendLoggerLike,
  ) {
    const options = getAgentBackendOptions<ClaudeBackendOptions>(config, this.name);
    this.cliCommand = options?.cliCommand?.trim() || 'claude';
    this.defaultTimeout = config.agent.timeout ?? 120_000;
    this.defaultModel = config.agent.model;
    this.allowedTools = options?.allowedTools;
  }

  async init(): Promise<void> {
    this.logger.debug(`ClaudeBackend initialized (cli: ${this.cliCommand})`);
  }

  async invoke(
    invocation: AgentInvocation,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult> {
    const prompt = `Read your context file at: ${invocation.contextPath}`;
    const args = [
      '-p', prompt,
    ];
    if (this.allowedTools) {
      args.push('--allowedTools', this.allowedTools);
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
    return runInvokePipeline(
      this.cliCommand,
      args,
      invocation,
      worktreePath,
      this.config,
      this.logger,
      'claude',
      timeout,
      (r) => {
        const success = r.exitCode === 0 && !r.timedOut;
        return {
          success,
          error: success ? undefined : r.stderr || `Exit code: ${r.exitCode}`,
        };
      },
      options,
      model,
      false,
    );
  }
}
