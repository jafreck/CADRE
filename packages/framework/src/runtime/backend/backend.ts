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
  type CopilotEffortLevel,
} from './contract.js';
import { parseCopilotJsonl, parseCopilotUsageFile } from './copilot-jsonl.js';

export type { AgentBackend, AgentInvocationOptions, BackendLoggerLike, BackendRuntimeConfig } from './contract.js';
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
  usageFilePath?: string,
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

  let usageFileResult: ReturnType<typeof parseCopilotUsageFile> = null;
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

  if (parseJsonlStdout) {
    const jsonl = parseCopilotJsonl(processResult.stdout, effectiveModel);
    if (jsonl.isJsonl) {
      rawStdout = processResult.stdout;
      stdout = jsonl.textContent;
      premiumRequests = usageFileResult?.premiumRequests ?? jsonl.premiumRequests;
      tokenUsage = usageFileResult?.tokenUsage
        ?? jsonl.tokenUsage
        ?? parseTokenUsage({ ...processResult, stdout }, effectiveModel);
    } else {
      premiumRequests = usageFileResult?.premiumRequests;
      tokenUsage = usageFileResult?.tokenUsage ?? parseTokenUsage(processResult, effectiveModel);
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
  private supportsUsageOutputFile = true;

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

  private buildCopilotArgs(invocation: AgentInvocation, model: string | undefined, usageFilePath?: string): string[] {
    const prompt = `Read your context file at: ${invocation.contextPath}`;
    const args = [
      '--agent', invocation.agent,
      '-p', prompt,
      '--no-ask-user',
      '--output-format', 'json',
    ];
    if (usageFilePath) {
      args.push('--usage-output-file', usageFilePath);
    }
    if (this.allowAllTools) args.push('--allow-all-tools');
    if (this.allowAllPaths) args.push('--allow-all-paths');
    if (this.effort) {
      args.push('--effort', this.effort);
    }
    if (model) {
      args.push('--model', model);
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
      runInvokePipeline(
        this.cliCommand,
        this.buildCopilotArgs(invocation, model, uPath),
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
        uPath,
      );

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
