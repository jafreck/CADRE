/**
 * Google Antigravity CLI adapter (`agy -p ... --output-format stream-json|json`).
 *
 * Encapsulates Antigravity OAuth/Keychain auth seeding into sandbox scratch HOME,
 * `PreToolUse` deny hooks for `ToolPolicy`, `mcp_config.json` injection, loopback
 * enablement for embedded language servers, and final-step `agent_response`
 * extraction.
 *
 * @module agent/adapters/antigravity
 */

import { execFile } from 'node:child_process';
import { mkdir, mkdtemp, readFile, rm, stat, writeFile } from 'node:fs/promises';
import { homedir, tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { promisify } from 'node:util';
import { isRecord } from '../../internal/guards.js';
import type { SandboxExecResult } from '../../sandbox/types.js';
import { classifyErrorKind, parsePlainTextTokenUsage } from '../internal/transient.js';
import type {
  AdapterExecutionContext,
  AgentAdapter,
  AgentEffort,
  AgentEvent,
  AgentParsedOutput,
  AgentRequest,
  AgentResponse,
  AgentStreamParser,
  AgentToolCallSummary,
  McpServerSpec,
  TokenUsage,
  ToolPolicy,
} from '../types.js';

export type AntigravityMode = 'accept-edits' | 'auto' | 'plan';
export type AntigravityOutputFormat = 'json' | 'stream-json';

export interface AntigravityAdapterOptions {
  readonly cliCommand?: string;
  readonly outputFormat?: AntigravityOutputFormat;
  readonly mode?: AntigravityMode;
  readonly model?: string;
  readonly effort?: AgentEffort;
  readonly useCliSandbox?: boolean;
  readonly dangerouslySkipPermissions?: boolean;
  readonly disableSlashCommands?: boolean;
  readonly noServer?: boolean;
  readonly printTimeout?: string;
  readonly timeoutMs?: number;
  readonly structuredUsageOnly?: boolean;
  readonly extraArgs?: readonly string[];
  /** Default environment variables merged onto `GEMINI_API_KEY` (`undefined` unsets); overridden by `request.env`. */
  readonly env?: Readonly<Record<string, string | undefined>>;
  /** Optional auth resolver override for deterministic testing. */
  readonly resolveAuth?: () => Promise<AntigravityAuthSeed | undefined>;
}

export interface AntigravityAuthSeed {
  readonly unifiedSession: boolean;
  readonly tokenJson: string;
}

const ANTIGRAVITY_UNIFIED_SESSION_REL = '.gemini/antigravity-unified-session';
const ANTIGRAVITY_UNIFIED_TOKEN_REL = '.gemini/antigravity-cli/antigravity-oauth-token-unified';
const ANTIGRAVITY_LEGACY_TOKEN_REL = '.gemini/antigravity-cli/antigravity-oauth-token';
const ANTIGRAVITY_MCP_CONFIG_REL = '.gemini/config/mcp_config.json';
const ANTIGRAVITY_HOOKS_CONFIG_REL = '.gemini/config/hooks.json';
const GO_KEYRING_BASE64_PREFIX = 'go-keyring-base64:';

const ANTIGRAVITY_SHELL_TOOLS = [
  'run_command', 'shell_exec', 'send_command_input', 'command_status', 'manage_task', 'execute_notebook',
] as const;
const ANTIGRAVITY_WRITE_TOOLS = [
  'write_file', 'edit_file', 'multi_replace_file_content', 'replace_file_content',
  'delete_file', 'delete_directory', 'edit_notebook', 'file_change', 'code_action', 'move',
] as const;
const ANTIGRAVITY_DELEGATE_TOOLS = [
  'invoke_subagent', 'define_subagent', 'manage_subagents', 'send_message', 'run_workflow', 'swarm',
] as const;

function denyHookCommand(reason: string): string {
  const payload = JSON.stringify({ decision: 'deny', reason });
  return process.platform === 'win32'
    ? `echo ${payload}`
    : `printf '%s\\n' '${payload.replaceAll("'", "'\\''")}'`;
}

function readCount(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : undefined;
}

function isSuccessStatus(status: string | undefined): boolean {
  if (!status) return false;
  const n = status.trim().toLowerCase();
  return n === 'success' || n === 'ok' || n === 'completed' || n === 'complete';
}

function extractError(record: Record<string, unknown>): string | undefined {
  const err = record['error'];
  if (typeof err === 'string' && err.trim()) return err.trim();
  if (isRecord(err) && typeof err['message'] === 'string' && err['message'].trim()) return err['message'].trim();
  if (typeof record['message'] === 'string' && record['message'].trim()) return record['message'].trim();
  return undefined;
}

function parseAntigravityUsage(
  value: unknown,
  fallbackModel?: string,
): { readonly usage: TokenUsage | null; readonly costUsd?: number } {
  if (!isRecord(value)) return { usage: null };
  const inputRaw = readCount(value['input_tokens'] ?? value['inputTokens']);
  const outputRaw = readCount(value['output_tokens'] ?? value['outputTokens']);
  const costUsd = readCount(value['total_cost_usd'] ?? value['totalCostUsd']);
  if (inputRaw === undefined && outputRaw === undefined) {
    return { usage: null, ...(costUsd !== undefined ? { costUsd } : {}) };
  }
  const thinkingRaw = readCount(value['thinking_tokens'] ?? value['thinkingTokens'] ?? value['reasoning_tokens']);
  const cacheReadRaw = readCount(value['cache_read_tokens'] ?? value['cacheReadTokens'] ?? value['cached_input_tokens']);
  const totalRaw = readCount(value['total_tokens'] ?? value['totalTokens']);
  const reportedInput = inputRaw ?? 0;
  const output = outputRaw ?? 0;
  const cacheRead = cacheReadRaw ?? 0;
  const inputAlreadyIncludesCache =
    cacheReadRaw !== undefined
    && cacheRead > 0
    && cacheRead <= reportedInput
    && totalRaw !== undefined
    && totalRaw === reportedInput + output
    && value['input_includes_cache'] === true;
  const input = inputAlreadyIncludesCache ? reportedInput : reportedInput + cacheRead;
  const freshInput = inputAlreadyIncludesCache ? reportedInput - cacheRead : reportedInput;
  return {
    usage: {
      input,
      output,
      model: fallbackModel?.trim() || 'unknown',
      status: inputRaw !== undefined && outputRaw !== undefined ? 'complete' : 'partial',
      ...(cacheReadRaw !== undefined ? { freshInput, cachedInput: Math.min(input, cacheRead) } : {}),
      ...(thinkingRaw !== undefined ? { reasoning: thinkingRaw } : {}),
    },
    ...(costUsd !== undefined ? { costUsd } : {}),
  };
}

function skipWhitespace(value: string, start: number): number {
  let cursor = start;
  while (cursor < value.length && /\s/.test(value[cursor]!)) cursor += 1;
  return cursor;
}

function isConcatenationOfSteps(response: string, trimmedSteps: readonly string[]): boolean {
  const normalized = response.replaceAll('\r\n', '\n');
  let cursor = 0;
  for (const segment of trimmedSteps) {
    cursor = skipWhitespace(normalized, cursor);
    if (!normalized.startsWith(segment, cursor)) return false;
    cursor += segment.length;
  }
  return skipWhitespace(normalized, cursor) === normalized.length;
}

function decodeGoKeyringSecret(raw: string): string {
  const trimmed = raw.trim();
  if (trimmed.startsWith(GO_KEYRING_BASE64_PREFIX)) {
    return Buffer.from(trimmed.slice(GO_KEYRING_BASE64_PREFIX.length), 'base64').toString('utf-8');
  }
  return trimmed;
}

async function readNonEmptyFile(filePath: string): Promise<string | undefined> {
  try {
    const text = (await readFile(filePath, 'utf-8')).trim();
    return text.length > 0 ? text : undefined;
  } catch {
    return undefined;
  }
}

function mapMcpServer(spec: McpServerSpec): Record<string, unknown> {
  if (spec.transport === 'stdio') {
    return {
      command: spec.command,
      ...(spec.args && spec.args.length > 0 ? { args: [...spec.args] } : {}),
      ...(spec.env ? { env: { ...spec.env } } : {}),
      ...(spec.cwd ? { cwd: spec.cwd } : {}),
      disabled: false,
    };
  }
  return {
    url: spec.url,
    ...(spec.headers ? { headers: { ...spec.headers } } : {}),
    disabled: false,
  };
}

function createAntigravityParser(
  outputFormat: AntigravityOutputFormat,
  fallbackModel: string | undefined,
  structuredUsageOnly: boolean,
): AgentStreamParser {
  let lineBuffer = '';
  let eventCount = 0;
  const textSegments: string[] = [];
  const agentResponseByStep = new Map<number, string>();
  let hasUnindexedAgentResponse = false;
  const toolCalls: AgentToolCallSummary[] = [];
  const toolDoneByStep = new Set<string>();
  const errorEvents: string[] = [];
  let observedModel: string | undefined;
  let providerCostUsd: number | undefined;
  let sawResult = false;
  let resultStatus: string | undefined;
  let resultResponse: string | undefined;
  let usage: TokenUsage | null = null;

  const handleStreamLine = (rawLine: string): AgentEvent[] => {
    const trimmed = rawLine.trim();
    if (!trimmed) return [];
    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      return [{ type: 'raw', stream: 'stdout', text: `${rawLine}\n` }];
    }
    if (!isRecord(parsed) || typeof parsed['event'] !== 'string') {
      return [{ type: 'raw', stream: 'stdout', text: `${rawLine}\n` }];
    }
    eventCount += 1;
    const eventName = parsed['event'];
    const out: AgentEvent[] = [];

    switch (eventName) {
      case 'init': {
        const init = isRecord(parsed['init']) ? parsed['init'] : undefined;
        if (init && typeof init['model'] === 'string' && init['model'].trim()) {
          observedModel = init['model'].trim();
        }
        break;
      }
      case 'step_update': {
        const update = isRecord(parsed['step_update']) ? parsed['step_update'] : undefined;
        if (!update) break;
        const stepType = typeof update['step_type'] === 'string' ? update['step_type'] : undefined;
        const state = typeof update['state'] === 'string' ? update['state'].trim().toUpperCase() : undefined;

        if (stepType === 'agent_response') {
          const delta = update['text_delta'];
          if (typeof delta === 'string' && delta.length > 0) {
            textSegments.push(delta);
            const rawIdx = update['step_index'];
            const idx = typeof rawIdx === 'number' && Number.isInteger(rawIdx) && rawIdx >= 0 ? rawIdx : undefined;
            if (idx !== undefined) {
              agentResponseByStep.set(idx, (agentResponseByStep.get(idx) ?? '') + delta);
            } else if (delta.trim().length > 0) {
              hasUnindexedAgentResponse = true;
            }
            out.push({ type: 'text', text: delta, delta: true });
          }
        } else if (stepType === 'tool') {
          const toolInfo = isRecord(update['tool_info']) ? update['tool_info'] : undefined;
          const name = (typeof update['tool_name'] === 'string' && update['tool_name'])
            || (toolInfo && typeof toolInfo['name'] === 'string' && toolInfo['name'])
            || 'tool';
          const stepKey = typeof update['step_index'] === 'number' ? `step-${update['step_index']}` : undefined;
          if (state === 'ACTIVE') {
            out.push({ type: 'tool_start', name, ...(stepKey ? { callId: stepKey } : {}), args: toolInfo?.['parameters'] });
          } else if (state === 'DONE' || state === 'ERROR' || state === 'FAILED') {
            const ok = state === 'DONE';
            if (!stepKey || !toolDoneByStep.has(stepKey)) {
              if (stepKey) toolDoneByStep.add(stepKey);
              toolCalls.push({ name, ok });
            }
            const errMsg = !ok && typeof toolInfo?.['output'] === 'string' ? toolInfo['output'] : undefined;
            out.push({ type: 'tool_end', name, ok, ...(stepKey ? { callId: stepKey } : {}), ...(errMsg ? { error: errMsg } : {}) });
          }
        }
        break;
      }
      case 'result': {
        sawResult = true;
        const result = isRecord(parsed['result']) ? parsed['result'] : parsed;
        if (typeof result['status'] === 'string') resultStatus = result['status'];
        if (typeof result['response'] === 'string') resultResponse = result['response'];
        const parsedUsage = parseAntigravityUsage(result['usage'] ?? result['stats'], observedModel ?? fallbackModel);
        if (parsedUsage.usage) {
          usage = parsedUsage.usage;
          out.push({ type: 'usage', usage });
        }
        const topCost = readCount(result['total_cost_usd'] ?? result['totalCostUsd']);
        if (topCost !== undefined || parsedUsage.costUsd !== undefined) {
          providerCostUsd = topCost ?? parsedUsage.costUsd;
        }
        const errMsg = extractError(result);
        if (errMsg) {
          errorEvents.push(errMsg);
          out.push({ type: 'error', message: errMsg });
        }
        break;
      }
      case 'error': {
        const errPayload = isRecord(parsed['error']) ? parsed['error'] : parsed;
        const errMsg = extractError(errPayload) ?? 'Antigravity CLI reported an error';
        errorEvents.push(errMsg);
        out.push({ type: 'error', message: errMsg });
        break;
      }
    }
    return out;
  };

  return {
    feed(chunk: string, stream: 'stdout' | 'stderr'): readonly AgentEvent[] {
      if (stream === 'stderr') return [{ type: 'raw', stream: 'stderr', text: chunk }];
      if (outputFormat !== 'stream-json') {
        return [{ type: 'raw', stream: 'stdout', text: chunk }];
      }
      const events: AgentEvent[] = [];
      lineBuffer += chunk;
      const lines = lineBuffer.split(/\r?\n/);
      lineBuffer = lines.pop() ?? '';
      for (const line of lines) events.push(...handleStreamLine(line));
      return events;
    },
    finalize(exec: SandboxExecResult): AgentParsedOutput {
      if (outputFormat === 'stream-json') {
        if (lineBuffer.trim().length > 0) {
          handleStreamLine(lineBuffer);
          lineBuffer = '';
        }
        if (eventCount > 0) {
          const resultFailed = sawResult && resultStatus !== undefined && !isSuccessStatus(resultStatus);
          const isComplete = errorEvents.length === 0 && !resultFailed && sawResult && isSuccessStatus(resultStatus ?? 'SUCCESS');
          const ok = exec.exitCode === 0 && !exec.timedOut && isComplete;

          let text = resultResponse ?? textSegments.join('');
          if (isComplete && !hasUnindexedAgentResponse) {
            const nonEmptySteps = [...agentResponseByStep.entries()]
              .sort(([a], [b]) => a - b)
              .map(([, raw]) => ({ raw, trimmed: raw.trim().replaceAll('\r\n', '\n') }))
              .filter((s) => s.trimmed.length > 0);
            const finalStep = nonEmptySteps.at(-1);
            if (nonEmptySteps.length > 1 && finalStep !== undefined) {
              if (
                resultResponse === undefined
                || isConcatenationOfSteps(resultResponse, nonEmptySteps.map((s) => s.trimmed))
              ) {
                text = finalStep.raw;
              }
            }
          }

          const errMsg = errorEvents.join('; ')
            || (resultFailed ? `Antigravity CLI finished with status: ${resultStatus}` : '')
            || (!sawResult ? 'Antigravity CLI event stream ended without a result event' : '')
            || exec.stderr.trim()
            || `Exit code: ${exec.exitCode}`;
          const classified = ok ? undefined : classifyErrorKind(exec.stderr, undefined, errorEvents.join('\n'));
          return {
            ok,
            text,
            rawStdout: exec.stdout,
            ...(observedModel ? { model: observedModel } : {}),
            usage,
            ...(providerCostUsd !== undefined ? { costUsd: providerCostUsd } : {}),
            toolCalls,
            ...(!ok
              ? {
                  error: {
                    message: errMsg,
                    kind: classified!.kind,
                    ...(classified!.retryAfterMs !== undefined ? { retryAfterMs: classified!.retryAfterMs } : {}),
                  },
                }
              : {}),
          };
        }
      } else {
        // Parse single `--output-format json` envelope
        try {
          const parsed = JSON.parse(exec.stdout.trim()) as unknown;
          if (isRecord(parsed) && ('conversation_id' in parsed || 'response' in parsed || 'status' in parsed)) {
            const status = typeof parsed['status'] === 'string' ? parsed['status'] : undefined;
            const response = typeof parsed['response'] === 'string' ? parsed['response'] : undefined;
            const jsonObservedModel = typeof parsed['model'] === 'string' && parsed['model'].trim()
              ? parsed['model'].trim()
              : undefined;
            const reportedErr = extractError(parsed);
            const isError = Boolean(parsed['error']) || (status !== undefined && !isSuccessStatus(status));
            const ok = exec.exitCode === 0 && !exec.timedOut && !isError;
            const u = parseAntigravityUsage(parsed['usage'] ?? parsed['stats'], jsonObservedModel ?? fallbackModel);
            const topCost = readCount(parsed['total_cost_usd'] ?? parsed['totalCostUsd']);
            const costUsd = topCost ?? u.costUsd;
            const errMsg = reportedErr || (status && !isSuccessStatus(status) ? `Antigravity CLI finished with status: ${status}` : undefined) || exec.stderr.trim() || `Exit code: ${exec.exitCode}`;
            const classified = ok ? undefined : classifyErrorKind(exec.stderr, undefined, errMsg);
            return {
              ok,
              text: response ?? exec.stdout,
              rawStdout: exec.stdout,
              ...(jsonObservedModel ? { model: jsonObservedModel } : {}),
              usage: u.usage ?? parsePlainTextTokenUsage(exec.stdout, exec.stderr, jsonObservedModel ?? fallbackModel, structuredUsageOnly),
              ...(costUsd !== undefined ? { costUsd } : {}),
              toolCalls: [],
              ...(!ok
                ? {
                    error: {
                      message: errMsg,
                      kind: classified!.kind,
                      ...(classified!.retryAfterMs !== undefined ? { retryAfterMs: classified!.retryAfterMs } : {}),
                    },
                  }
                : {}),
            };
          }
        } catch {
          // Fall through to plain-text fallback
        }
      }

      const ok = exec.exitCode === 0 && !exec.timedOut;
      const classified = ok ? undefined : classifyErrorKind(exec.stderr);
      return {
        ok,
        text: exec.stdout,
        usage: parsePlainTextTokenUsage(exec.stdout, exec.stderr, fallbackModel, structuredUsageOnly),
        toolCalls,
        ...(!ok
          ? {
              error: {
                message: exec.stderr.trim() || `Exit code: ${exec.exitCode}`,
                kind: classified!.kind,
                ...(classified!.retryAfterMs !== undefined ? { retryAfterMs: classified!.retryAfterMs } : {}),
              },
            }
          : {}),
      };
    },
  };
}

export class AntigravityAdapter implements AgentAdapter {
  readonly name = 'antigravity';
  readonly defaultModel?: string;

  private readonly cliCommand: string;
  private readonly outputFormat: AntigravityOutputFormat;
  private readonly mode?: AntigravityMode;
  private readonly effort?: AgentEffort;
  private readonly useCliSandbox: boolean;
  private readonly dangerouslySkipPermissions: boolean;
  private readonly disableSlashCommands: boolean;
  private readonly noServer: boolean;
  private readonly printTimeout?: string;
  private readonly defaultTimeoutMs: number;
  private readonly structuredUsageOnly: boolean;
  private readonly extraArgs: readonly string[];
  private readonly defaultEnv?: Readonly<Record<string, string | undefined>>;
  private readonly resolveAuthOverride?: () => Promise<AntigravityAuthSeed | undefined>;
  private cachedKeychainAuthPromise?: Promise<AntigravityAuthSeed | undefined>;

  constructor(options: AntigravityAdapterOptions = {}) {
    this.cliCommand = options.cliCommand?.trim() || 'agy';
    this.outputFormat = options.outputFormat ?? 'stream-json';
    this.mode = options.mode;
    this.defaultModel = options.model?.trim() || undefined;
    this.effort = options.effort;
    this.useCliSandbox = options.useCliSandbox ?? false;
    this.dangerouslySkipPermissions = options.dangerouslySkipPermissions ?? false;
    this.disableSlashCommands = options.disableSlashCommands ?? false;
    this.noServer = options.noServer ?? false;
    this.printTimeout = options.printTimeout?.trim() || undefined;
    this.defaultTimeoutMs = options.timeoutMs ?? 120_000;
    this.structuredUsageOnly = options.structuredUsageOnly ?? false;
    this.extraArgs = options.extraArgs ?? [];
    this.defaultEnv = options.env ? { ...options.env } : undefined;
    this.resolveAuthOverride = options.resolveAuth;
  }

  private async resolveHostAuth(hostHome: string = homedir()): Promise<AntigravityAuthSeed | undefined> {
    if (this.resolveAuthOverride) return this.resolveAuthOverride();
    const hostUnified = await stat(join(hostHome, ANTIGRAVITY_UNIFIED_SESSION_REL)).then(() => true, () => false);
    const fileCandidates: ReadonlyArray<readonly [string, boolean]> = hostUnified
      ? [[ANTIGRAVITY_UNIFIED_TOKEN_REL, true], [ANTIGRAVITY_LEGACY_TOKEN_REL, false]]
      : [[ANTIGRAVITY_LEGACY_TOKEN_REL, false], [ANTIGRAVITY_UNIFIED_TOKEN_REL, true]];
    for (const [relPath, unifiedSession] of fileCandidates) {
      const tokenJson = await readNonEmptyFile(join(hostHome, relPath));
      if (tokenJson) return { unifiedSession, tokenJson };
    }
    if (process.platform !== 'darwin') return undefined;
    if (!this.cachedKeychainAuthPromise) {
      this.cachedKeychainAuthPromise = (async () => {
        const accounts: ReadonlyArray<readonly [string, boolean]> = hostUnified
          ? [['antigravity-unified', true], ['antigravity', false]]
          : [['antigravity', false], ['antigravity-unified', true]];
        for (const [account, unifiedSession] of accounts) {
          try {
            const res = await promisify(execFile)(
              '/usr/bin/security',
              ['find-generic-password', '-s', 'gemini', '-a', account, '-w'],
              { timeout: 5_000, encoding: 'utf-8' },
            );
            const tokenJson = decodeGoKeyringSecret(res.stdout);
            if (tokenJson) return { unifiedSession, tokenJson };
          } catch {
            // Try next keychain account
          }
        }
        return undefined;
      })();
    }
    const resolved = await this.cachedKeychainAuthPromise;
    if (!resolved) this.cachedKeychainAuthPromise = undefined;
    return resolved;
  }

  private buildHooksJson(tools: ToolPolicy | undefined): string | undefined {
    if (!tools) return undefined;
    const blocked: string[] = [];
    if (tools.shell === false) blocked.push(...ANTIGRAVITY_SHELL_TOOLS);
    if (tools.write === false) blocked.push(...ANTIGRAVITY_WRITE_TOOLS);
    if (tools.delegate === false) blocked.push(...ANTIGRAVITY_DELEGATE_TOOLS);
    if (tools.deny) blocked.push(...tools.deny);
    if (blocked.length === 0) return undefined;
    return JSON.stringify(
      {
        'cadre-tool-policy': {
          PreToolUse: [
            {
              matcher: [...new Set(blocked)].join('|'),
              hooks: [{ type: 'command', command: denyHookCommand('Tool disabled by invocation policy') }],
            },
          ],
        },
      },
      null,
      2,
    );
  }

  private async buildMcpJson(request: AgentRequest): Promise<string | undefined> {
    let workspaceServers: Record<string, unknown> = {};
    try {
      const raw = JSON.parse(await readFile(join(request.cwd, '.agents', 'mcp_config.json'), 'utf-8')) as unknown;
      if (isRecord(raw) && isRecord(raw['mcpServers'])) workspaceServers = raw['mcpServers'];
    } catch {
      // Optional workspace MCP config absent
    }
    const merged: Record<string, Record<string, unknown>> = {};
    for (const [name, raw] of Object.entries(workspaceServers)) {
      if (isRecord(raw)) merged[name] = raw;
    }
    for (const [name, spec] of Object.entries(request.mcpServers ?? {})) {
      merged[name] = mapMcpServer(spec);
    }
    if (Object.keys(merged).length === 0) return undefined;
    return JSON.stringify({ mcpServers: merged }, null, 2);
  }

  async invoke(request: AgentRequest, runtime: AdapterExecutionContext): Promise<AgentResponse> {
    const model = request.model ?? this.defaultModel;
    const timeout = request.timeout ?? { totalMs: this.defaultTimeoutMs };
    const prompt = request.systemPrompt?.trim()
      ? `${request.systemPrompt.trim()}\n\n${request.prompt}`
      : request.prompt;

    const args: string[] = [...this.extraArgs, '-p', prompt, '--output-format', this.outputFormat];
    if (this.mode) args.push('--mode', this.mode);
    if (model) args.push('--model', model);
    const effort = request.effort ?? this.effort;
    if (effort) args.push('--effort', effort);
    if (this.useCliSandbox) args.push('--sandbox');
    if (this.dangerouslySkipPermissions) args.push('--dangerously-skip-permissions');
    if (this.disableSlashCommands) args.push('--disable-slash-commands');
    if (this.noServer) args.push('--no-server');
    if (this.printTimeout) args.push('--print-timeout', this.printTimeout);
    for (const dir of request.filesystem?.addDirs ?? []) args.push('--add-dir', dir);

    const env: Record<string, string | undefined> = {};
    if (process.env['GEMINI_API_KEY']) env['GEMINI_API_KEY'] = process.env['GEMINI_API_KEY'];
    if (this.defaultEnv) Object.assign(env, this.defaultEnv);
    if (request.env) Object.assign(env, request.env);

    const scratchFiles: Record<string, string> = {};
    const mcpJson = await this.buildMcpJson(request);
    const hooksJson = this.buildHooksJson(request.tools);
    const hasExplicitMcp = request.mcpServers !== undefined && Object.keys(request.mcpServers).length > 0;
    const needsEphemeralHome = !runtime.confined && (Boolean(hooksJson) || hasExplicitMcp);

    if (runtime.confined || needsEphemeralHome) {
      if (mcpJson) scratchFiles[ANTIGRAVITY_MCP_CONFIG_REL] = mcpJson;
      if (hooksJson) scratchFiles[ANTIGRAVITY_HOOKS_CONFIG_REL] = hooksJson;
      if (!env['GEMINI_API_KEY']) {
        const auth = await this.resolveHostAuth();
        if (auth) {
          if (auth.unifiedSession) {
            scratchFiles[ANTIGRAVITY_UNIFIED_SESSION_REL] = '';
            scratchFiles[ANTIGRAVITY_UNIFIED_TOKEN_REL] = auth.tokenJson;
          } else {
            scratchFiles[ANTIGRAVITY_LEGACY_TOKEN_REL] = auth.tokenJson;
          }
        }
      }
    }

    let ephemeralHome: string | undefined;
    try {
      if (needsEphemeralHome) {
        ephemeralHome = await mkdtemp(join(tmpdir(), 'cadre-agy-home-'));
        for (const [relPath, content] of Object.entries(scratchFiles)) {
          const destPath = join(ephemeralHome, relPath);
          await mkdir(dirname(destPath), { recursive: true, mode: 0o700 });
          await writeFile(destPath, content, { encoding: 'utf-8', mode: 0o600 });
        }
        env['HOME'] = ephemeralHome;
        if (process.platform === 'win32') {
          env['USERPROFILE'] = ephemeralHome;
        }
      }

      const { response } = await runtime.exec(
        {
          command: this.cliCommand,
          args,
          env,
          allowLocalLoopback: true,
          ...(runtime.confined && Object.keys(scratchFiles).length > 0 ? { scratchFiles } : {}),
          timeout,
        },
        createAntigravityParser(this.outputFormat, model, this.structuredUsageOnly),
      );
      if (!response.ok && response.error?.kind === 'auth') {
        this.cachedKeychainAuthPromise = undefined;
      }
      return response;
    } finally {
      if (ephemeralHome) {
        await rm(ephemeralHome, { recursive: true, force: true }).catch(() => undefined);
      }
    }
  }
}

export function antigravity(options?: AntigravityAdapterOptions): AntigravityAdapter {
  return new AntigravityAdapter(options);
}
