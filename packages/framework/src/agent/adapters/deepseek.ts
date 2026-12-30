/**
 * DeepSeek Harness (`dsh`) CLI adapter (`dsh --profile headless --json -`).
 *
 * Translates semantic `ToolPolicy`, `McpServerSpec`, and model overrides into an
 * ephemeral `--patch` file mounted read-only in the sandbox.
 *
 * @module agent/adapters/deepseek
 */

import { createHash } from 'node:crypto';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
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
} from '../types.js';

export type DeepSeekApprovalPolicy = 'ask' | 'never';

export interface DeepSeekAdapterOptions {
  readonly cliCommand?: string;
  readonly profile?: string;
  readonly permissionMode?: string;
  readonly approvalPolicy?: DeepSeekApprovalPolicy;
  readonly provider?: string;
  readonly model?: string;
  readonly effort?: AgentEffort;
  readonly timeoutMs?: number;
  readonly structuredUsageOnly?: boolean;
  readonly extraArgs?: readonly string[];
  /** Default environment variables merged onto `DEEPSEEK_API_KEY` (`undefined` unsets); overridden by `request.env`. */
  readonly env?: Readonly<Record<string, string | undefined>>;
}

const DSH_SHELL_PLUGINS = ['tool-bash', 'tool-pwsh', 'tool-jobs'] as const;
const DSH_DELEGATE_PLUGINS = [
  'tool-subagent',
  'tool-subagent-fork',
  'tool-subagent-control',
  'tool-agent-team',
  'tool-workflow',
] as const;

function normalizeDshServerName(name: string): string {
  if (/^[A-Za-z0-9_-]{1,32}$/.test(name)) return name;
  const cleaned = name.replace(/[^A-Za-z0-9_-]/g, '-').replace(/^-+|-+$/g, '');
  const hash = createHash('sha256').update(name).digest('hex').slice(0, 8);
  return `${(cleaned || 'server').slice(0, 23)}-${hash}`;
}

function readCount(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : undefined;
}

function mapMcpServer(name: string, spec: McpServerSpec): Record<string, unknown> {
  const serverName = normalizeDshServerName(name);
  const config = spec.transport === 'stdio'
    ? {
        serverName,
        transport: 'stdio',
        command: spec.command,
        ...(spec.args ? { args: [...spec.args] } : {}),
        ...(spec.env ? { env: { ...spec.env } } : {}),
        ...(spec.cwd ? { cwd: spec.cwd } : {}),
      }
    : {
        serverName,
        transport: 'streamable-http',
        url: spec.url,
        ...(spec.headers ? { headers: { ...spec.headers } } : {}),
      };
  return {
    id: `cadre-mcp-${serverName}`,
    name: '@deepseek-ai/dsh-mcp-client',
    config,
  };
}

function mapRawWorkspaceMcp(name: string, raw: Record<string, unknown>): McpServerSpec | undefined {
  if (typeof raw['command'] === 'string' && raw['command'].trim()) {
    return {
      transport: 'stdio',
      command: raw['command'],
      ...(Array.isArray(raw['args']) ? { args: raw['args'].filter((a): a is string => typeof a === 'string') } : {}),
      ...(typeof raw['cwd'] === 'string' ? { cwd: raw['cwd'] } : {}),
    };
  }
  if (typeof raw['url'] === 'string' && raw['url'].trim()) {
    return { transport: 'http', url: raw['url'] };
  }
  return undefined;
}

function createDshStreamParser(
  fallbackModel: string | undefined,
  structuredUsageOnly: boolean,
): AgentStreamParser {
  let lineBuffer = '';
  let eventCount = 0;
  const textSegments: string[] = [];
  const toolCalls: AgentToolCallSummary[] = [];
  const toolNameById = new Map<string, string>();
  const errorEvents: string[] = [];
  let finalText: string | undefined;
  let observedModel: string | undefined;
  let sawFinal = false;
  let turnKind: string | undefined;
  let turnErrorMsg: string | undefined;
  let retryAfterMs: number | undefined;
  let stepEnds = 0;
  let usageSteps = 0;
  let usageComplete = true;
  let input = 0;
  let output = 0;
  let cacheRead = 0;
  let cacheWrite = 0;
  let reasoning = 0;
  let cacheObserved = false;
  let reasoningObserved = false;

  const handleLine = (rawLine: string): AgentEvent[] => {
    const trimmed = rawLine.trim();
    if (!trimmed) return [];
    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      return [{ type: 'raw', stream: 'stdout', text: `${rawLine}\n` }];
    }
    if (!isRecord(parsed) || typeof parsed['type'] !== 'string') {
      return [{ type: 'raw', stream: 'stdout', text: `${rawLine}\n` }];
    }
    eventCount += 1;
    const type = parsed['type'];
    const out: AgentEvent[] = [];

    switch (type) {
      case 'session': {
        if (typeof parsed['model'] === 'string' && parsed['model'].trim()) {
          observedModel = parsed['model'].trim();
        }
        break;
      }
      case 'text': {
        if (typeof parsed['text'] === 'string' && parsed['text'].length > 0) {
          textSegments.push(parsed['text']);
          out.push({ type: 'text', text: parsed['text'] });
        }
        break;
      }
      case 'thinking': {
        if (typeof parsed['text'] === 'string' && parsed['text'].length > 0) {
          out.push({ type: 'thinking', text: parsed['text'] });
        }
        break;
      }
      case 'tool_call': {
        const name = typeof parsed['tool'] === 'string' ? parsed['tool'] : undefined;
        const callId = typeof parsed['callId'] === 'string' ? parsed['callId'] : undefined;
        if (name) {
          if (callId) toolNameById.set(callId, name);
          out.push({ type: 'tool_start', name, ...(callId ? { callId } : {}), args: parsed['input'] });
        }
        break;
      }
      case 'tool_result': {
        const callId = typeof parsed['callId'] === 'string' ? parsed['callId'] : undefined;
        const name = (callId ? toolNameById.get(callId) : undefined) ?? 'tool';
        const ok = parsed['status'] !== 'error';
        const err = !ok && typeof parsed['error'] === 'string' ? parsed['error'] : undefined;
        toolCalls.push({ name, ok });
        out.push({ type: 'tool_end', name, ok, ...(callId ? { callId } : {}), ...(err ? { error: err } : {}) });
        break;
      }
      case 'status': {
        if (parsed['phase'] !== 'step_end') break;
        stepEnds += 1;
        const u = isRecord(parsed['usage']) ? parsed['usage'] : undefined;
        const inp = u ? readCount(u['inputTokens']) : undefined;
        const outTok = u ? readCount(u['outputTokens']) : undefined;
        if (inp === undefined || outTok === undefined) {
          usageComplete = false;
          break;
        }
        usageSteps += 1;
        input += inp;
        output += outTok;
        const cr = readCount(u!['cacheReadTokens']);
        const cw = readCount(u!['cacheWriteTokens']);
        const rs = readCount(u!['reasoningTokens']);
        if (cr !== undefined || cw !== undefined) {
          cacheObserved = true;
          cacheRead += cr ?? 0;
          cacheWrite += cw ?? 0;
        }
        if (rs !== undefined) {
          reasoningObserved = true;
          reasoning += rs;
        }
        break;
      }
      case 'final': {
        sawFinal = true;
        if (typeof parsed['model'] === 'string' && parsed['model'].trim()) {
          observedModel = parsed['model'].trim();
        }
        if (typeof parsed['text'] === 'string') {
          finalText = parsed['text'];
          if (parsed['text'].length > 0 && textSegments.length === 0) {
            out.push({ type: 'text', text: parsed['text'] });
          }
        }
        const reason = isRecord(parsed['reason']) ? parsed['reason'] : undefined;
        turnKind = typeof reason?.['kind'] === 'string' ? reason['kind'] : undefined;
        const reasonErr = isRecord(reason?.['error']) ? reason['error'] : undefined;
        if (turnKind && turnKind !== 'completed') {
          const code = typeof reasonErr?.['code'] === 'string' ? `${reasonErr['code']}: ` : '';
          const msg = typeof reasonErr?.['message'] === 'string' ? reasonErr['message'] : undefined;
          turnErrorMsg = turnKind === 'error'
            ? `DSH turn failed (${code}${msg ?? 'no error message'})`
            : `DSH turn ended without completing (${turnKind})`;
          const retry = readCount(reasonErr?.['providerRetryAfterMs']);
          if (retry !== undefined) retryAfterMs = retry;
          out.push({ type: 'error', message: turnErrorMsg, ...(retry !== undefined ? { retryAfterMs: retry } : {}) });
        }
        break;
      }
      case 'error': {
        const message = typeof parsed['message'] === 'string' ? parsed['message'] : 'DSH error';
        errorEvents.push(message);
        const retry = readCount(parsed['retryAfterMs']);
        if (retry !== undefined) retryAfterMs = retry;
        out.push({ type: 'error', message, ...(retry !== undefined ? { retryAfterMs: retry } : {}) });
        break;
      }
    }
    return out;
  };

  return {
    feed(chunk: string, stream: 'stdout' | 'stderr'): readonly AgentEvent[] {
      if (stream === 'stderr') return [{ type: 'raw', stream: 'stderr', text: chunk }];
      const events: AgentEvent[] = [];
      lineBuffer += chunk;
      const lines = lineBuffer.split(/\r?\n/);
      lineBuffer = lines.pop() ?? '';
      for (const line of lines) events.push(...handleLine(line));
      return events;
    },
    finalize(exec: SandboxExecResult): AgentParsedOutput {
      if (lineBuffer.trim().length > 0) {
        handleLine(lineBuffer);
        lineBuffer = '';
      }
      if (eventCount === 0) {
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
      }

      const ok = exec.exitCode === 0
        && !exec.timedOut
        && sawFinal
        && turnKind === 'completed'
        && errorEvents.length === 0;

      const resolvedModel = observedModel ?? fallbackModel;
      const usage: TokenUsage | null = usageSteps > 0
        ? {
            input: input + cacheRead + cacheWrite,
            freshInput: input,
            output,
            ...(cacheObserved ? { cachedInput: cacheRead, cacheWriteInput: cacheWrite } : {}),
            ...(reasoningObserved ? { reasoning } : {}),
            model: resolvedModel?.trim() || 'unknown',
            status: usageComplete && usageSteps === stepEnds ? 'complete' : 'partial',
          }
        : null;

      const errMsg = turnErrorMsg
        || errorEvents.join('; ')
        || (!sawFinal ? 'DSH event stream ended without a final event' : '')
        || exec.stderr.trim()
        || `Exit code: ${exec.exitCode}`;
      const classified = ok ? undefined : classifyErrorKind(exec.stderr, undefined, [turnErrorMsg, ...errorEvents].filter(Boolean).join('\n'));
      const effectiveRetry = retryAfterMs ?? classified?.retryAfterMs;

      return {
        ok,
        text: finalText ?? textSegments.join('\n'),
        rawStdout: exec.stdout,
        ...(observedModel ? { model: observedModel } : {}),
        usage,
        toolCalls,
        ...(!ok
          ? {
              error: {
                message: errMsg,
                kind: classified!.kind,
                ...(effectiveRetry !== undefined ? { retryAfterMs: effectiveRetry } : {}),
              },
            }
          : {}),
      };
    },
  };
}

export class DeepSeekAdapter implements AgentAdapter {
  readonly name = 'deepseek';
  readonly defaultModel?: string;

  private readonly cliCommand: string;
  private readonly profile: string;
  private readonly permissionMode?: string;
  private readonly approvalPolicy: DeepSeekApprovalPolicy;
  private readonly provider?: string;
  private readonly effort?: AgentEffort;
  private readonly defaultTimeoutMs: number;
  private readonly structuredUsageOnly: boolean;
  private readonly extraArgs: readonly string[];
  private readonly defaultEnv?: Readonly<Record<string, string | undefined>>;

  constructor(options: DeepSeekAdapterOptions = {}) {
    this.cliCommand = options.cliCommand?.trim() || 'dsh';
    this.profile = options.profile?.trim() || 'headless';
    this.permissionMode = options.permissionMode === undefined
      ? 'workspace-write'
      : options.permissionMode.trim() || undefined;
    this.approvalPolicy = options.approvalPolicy ?? 'never';
    this.provider = options.provider?.trim() || undefined;
    this.defaultModel = options.model?.trim() || undefined;
    this.effort = options.effort;
    this.defaultTimeoutMs = options.timeoutMs ?? 120_000;
    this.structuredUsageOnly = options.structuredUsageOnly ?? false;
    this.extraArgs = options.extraArgs ?? [];
    this.defaultEnv = options.env ? { ...options.env } : undefined;
  }

  private async readWorkspaceMcp(cwd: string): Promise<Record<string, McpServerSpec>> {
    try {
      const raw = JSON.parse(await readFile(join(cwd, '.dsh', 'mcp.json'), 'utf-8')) as unknown;
      if (!isRecord(raw) || !isRecord(raw['mcpServers'])) return {};
      const out: Record<string, McpServerSpec> = {};
      for (const [name, entry] of Object.entries(raw['mcpServers'])) {
        if (!isRecord(entry)) continue;
        const mapped = mapRawWorkspaceMcp(name, entry);
        if (mapped) out[name] = mapped;
      }
      return out;
    } catch {
      return {};
    }
  }

  private async buildPatchEntries(request: AgentRequest, model: string | undefined): Promise<Array<Record<string, unknown>>> {
    const entries: Array<Record<string, unknown>> = [];
    const effort = model === undefined ? undefined : (request.effort ?? this.effort);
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

    const mergedMcp: Record<string, McpServerSpec> = {
      ...(await this.readWorkspaceMcp(request.cwd)),
      ...(request.mcpServers ?? {}),
    };
    const mcpEntries = Object.entries(mergedMcp).map(([name, spec]) => mapMcpServer(name, spec));
    if (mcpEntries.length > 0) entries.push({ insert: mcpEntries });

    const tools = request.tools;
    if (tools?.shell === false) {
      for (const id of DSH_SHELL_PLUGINS) entries.push({ id, disabled: true });
    }
    if (tools?.write === false) {
      entries.push({
        id: 'tool-fs',
        config: { read: true, readImage: true, write: false, edit: false, applyPatch: false },
      });
    }
    if (tools?.delegate === false) {
      for (const id of DSH_DELEGATE_PLUGINS) entries.push({ id, disabled: true });
    }
    for (const id of tools?.deny ?? []) {
      entries.push({ id, disabled: true });
    }
    return entries;
  }

  async invoke(request: AgentRequest, runtime: AdapterExecutionContext): Promise<AgentResponse> {
    const model = request.model ?? this.defaultModel;
    const patchEntries = await this.buildPatchEntries(request, model);
    const stdin = request.systemPrompt?.trim()
      ? `${request.systemPrompt.trim()}\n\n${request.prompt}`
      : request.prompt;
    const timeout = request.timeout ?? { totalMs: this.defaultTimeoutMs };

    const env: Record<string, string | undefined> = {};
    if (process.env['DEEPSEEK_API_KEY']) env['DEEPSEEK_API_KEY'] = process.env['DEEPSEEK_API_KEY'];
    if (this.defaultEnv) Object.assign(env, this.defaultEnv);
    if (request.env) Object.assign(env, request.env);

    let patchDir: string | undefined;
    let patchPath: string | undefined;
    try {
      if (patchEntries.length > 0) {
        patchDir = await mkdtemp(join(tmpdir(), 'cadre-dsh-'));
        patchPath = join(patchDir, 'patch.yml');
        await writeFile(patchPath, JSON.stringify(patchEntries), { encoding: 'utf-8', mode: 0o600 });
      }

      const args: string[] = ['--profile', this.profile];
      if (patchPath) args.push('--patch', patchPath);
      if (this.extraArgs.length > 0) args.push(...this.extraArgs);
      args.push('--json');
      if (this.permissionMode) args.push('--permission-mode', this.permissionMode);
      args.push('--approval-policy', this.approvalPolicy);
      for (const dir of request.filesystem?.addDirs ?? []) args.push('--add-dir', dir);
      args.push('-');

      const { response } = await runtime.exec(
        {
          command: this.cliCommand,
          args,
          stdin,
          env,
          ...(patchDir ? { readableRoots: [patchDir] } : {}),
          timeout,
        },
        createDshStreamParser(model, this.structuredUsageOnly),
      );
      return response;
    } finally {
      if (patchDir) await rm(patchDir, { recursive: true, force: true }).catch(() => undefined);
    }
  }
}

export function deepseek(options?: DeepSeekAdapterOptions): DeepSeekAdapter {
  return new DeepSeekAdapter(options);
}
