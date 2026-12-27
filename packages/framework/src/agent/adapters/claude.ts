/**
 * Anthropic Claude CLI adapter (`claude -p ... --output-format stream-json --verbose`).
 *
 * @module agent/adapters/claude
 */

import { isRecord, readFiniteNumber } from '../../internal/guards.js';
import type { SandboxExecResult } from '../../sandbox/types.js';
import { classifyErrorKind, parsePlainTextTokenUsage } from '../internal/transient.js';
import {
  buildTokenUsage,
  hasCounters,
  readCounters,
  readFreshAggregate,
  type Evidence,
} from '../internal/usage.js';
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

export type ClaudeOutputFormat = 'stream-json' | 'json';

export interface ClaudeAdapterOptions {
  readonly cliCommand?: string;
  readonly model?: string;
  readonly effort?: AgentEffort;
  readonly outputFormat?: ClaudeOutputFormat;
  readonly promptTransport?: 'auto' | 'argv' | 'stdin';
  readonly timeoutMs?: number;
  /** Restrict built-in tools loaded into Claude's tool schema (`--tools`). Pass `[]` to disable all built-ins. */
  readonly builtInTools?: readonly string[];
  readonly allowedTools?: readonly string[];
  readonly strictMcpConfig?: boolean;
  readonly mcpConfigFormat?: 'bare' | 'wrapped';
  readonly structuredUsageOnly?: boolean;
  readonly extraArgs?: readonly string[];
  /** Default environment variables merged onto auth env vars (`undefined` unsets); overridden by `request.env`. */
  readonly env?: Readonly<Record<string, string | undefined>>;
}

const LONG_PROMPT_STDIN_THRESHOLD = 16_384;
const CLAUDE_AUTH_ENV_KEYS = ['ANTHROPIC_API_KEY', 'CLAUDE_CODE_OAUTH_TOKEN'] as const;

function mapMcpServer(spec: McpServerSpec): Record<string, unknown> {
  if (spec.transport === 'stdio') {
    return {
      command: spec.command,
      ...(spec.args ? { args: [...spec.args] } : {}),
      ...(spec.env ? { env: { ...spec.env } } : {}),
      ...(spec.cwd ? { cwd: spec.cwd } : {}),
    };
  }
  return {
    type: 'http',
    url: spec.url,
    ...(spec.headers ? { headers: { ...spec.headers } } : {}),
  };
}

function collectDisallowedTools(policy: ToolPolicy | undefined): string[] {
  if (!policy) return [];
  const denied = new Set<string>(policy.deny ?? []);
  if (policy.shell === false) denied.add('Bash');
  if (policy.write === false) {
    denied.add('Edit');
    denied.add('Write');
    denied.add('NotebookEdit');
  }
  if (policy.delegate === false) {
    denied.add('Task');
    denied.add('Agent');
  }
  return [...denied];
}

export interface ParsedClaudeEnvelope {
  readonly ok: boolean;
  readonly text?: string;
  readonly model?: string;
  readonly costUsd?: number;
  readonly usage: TokenUsage | null;
  readonly errorMessage?: string;
}

function parseClaudeResultRecord(
  parsed: Record<string, unknown>,
  fallbackModel?: string,
): ParsedClaudeEnvelope | null {
  const hasEnvelope =
    'result' in parsed
    || 'usage' in parsed
    || 'modelUsage' in parsed
    || 'is_error' in parsed
    || 'subtype' in parsed
    || parsed['type'] === 'result';
  if (!hasEnvelope) return null;

  const isError =
    parsed['is_error'] === true
    || parsed['subtype'] === 'error'
    || (typeof parsed['subtype'] === 'string' && parsed['subtype'].startsWith('error_'));
  const text = typeof parsed['result'] === 'string' ? parsed['result'] : undefined;
  const costUsd = readFiniteNumber(parsed, ['total_cost_usd']);
  const errorMessage = isError
    ? (text?.trim() || (typeof parsed['error'] === 'string' ? parsed['error'].trim() : undefined) || 'Claude CLI error')
    : undefined;

  const models = new Map<string, Evidence>();
  if (isRecord(parsed['modelUsage'])) {
    for (const [name, usage] of Object.entries(parsed['modelUsage'])) {
      models.set(name || 'unknown', readCounters(usage, true));
    }
  }
  const reportedModel = typeof parsed['model'] === 'string' && parsed['model'].trim()
    ? parsed['model'].trim()
    : undefined;
  const measuredModels = [...models].filter(([, row]) => hasCounters(row));
  const resolvedModel = reportedModel
    ?? (measuredModels.length > 1 ? 'mixed' : measuredModels[0]?.[0])
    ?? fallbackModel
    ?? 'unknown';
  const usage = buildTokenUsage(readFreshAggregate(parsed['usage'], models, true), models, resolvedModel, true);

  return {
    ok: !isError && !parsed['error'],
    ...(text !== undefined ? { text } : {}),
    ...(reportedModel ? { model: reportedModel } : {}),
    ...(costUsd !== undefined && costUsd >= 0 ? { costUsd } : {}),
    usage,
    ...(errorMessage !== undefined ? { errorMessage } : {}),
  };
}

export function parseClaudeJsonEnvelope(
  stdout: string,
  fallbackModel?: string,
): ParsedClaudeEnvelope | null {
  const trimmed = stdout.trim();
  if (!trimmed) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return null;
  }
  if (!isRecord(parsed)) return null;
  return parseClaudeResultRecord(parsed, fallbackModel);
}

function createClaudeParser(
  fallbackModel: string | undefined,
  structuredUsageOnly: boolean,
): AgentStreamParser {
  let lineBuffer = '';
  let observedModel: string | undefined;
  let resultEnvelope: ParsedClaudeEnvelope | null = null;
  const textSegments: string[] = [];
  const toolCalls: AgentToolCallSummary[] = [];
  const toolNameById = new Map<string, string>();

  const handleLine = (raw: string): AgentEvent[] => {
    const trimmed = raw.trim();
    if (!trimmed) return [];
    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      return [{ type: 'raw', stream: 'stdout', text: `${raw}\n` }];
    }
    if (!isRecord(parsed) || typeof parsed['type'] !== 'string') {
      return [{ type: 'raw', stream: 'stdout', text: `${raw}\n` }];
    }

    const events: AgentEvent[] = [];
    const type = parsed['type'];

    if (type === 'system') {
      if (typeof parsed['model'] === 'string' && parsed['model'].trim()) {
        observedModel = parsed['model'].trim();
      }
      return events;
    }

    if (type === 'assistant') {
      const message = isRecord(parsed['message']) ? parsed['message'] : undefined;
      if (message && typeof message['model'] === 'string' && message['model'].trim()) {
        observedModel = message['model'].trim();
      }
      const content = message && Array.isArray(message['content']) ? message['content'] : [];
      for (const block of content) {
        if (!isRecord(block) || typeof block['type'] !== 'string') continue;
        if (block['type'] === 'text' && typeof block['text'] === 'string' && block['text']) {
          textSegments.push(block['text']);
          events.push({ type: 'text', text: block['text'] });
        } else if (block['type'] === 'thinking' && typeof block['thinking'] === 'string' && block['thinking']) {
          events.push({ type: 'thinking', text: block['thinking'] });
        } else if (block['type'] === 'tool_use' && typeof block['name'] === 'string') {
          const callId = typeof block['id'] === 'string' ? block['id'] : undefined;
          if (callId) toolNameById.set(callId, block['name']);
          events.push({
            type: 'tool_start',
            name: block['name'],
            ...(callId ? { callId } : {}),
            args: block['input'],
          });
        }
      }
      return events;
    }

    if (type === 'user') {
      const message = isRecord(parsed['message']) ? parsed['message'] : undefined;
      const content = message && Array.isArray(message['content']) ? message['content'] : [];
      for (const block of content) {
        if (!isRecord(block) || block['type'] !== 'tool_result') continue;
        const callId = typeof block['tool_use_id'] === 'string' ? block['tool_use_id'] : undefined;
        const name = (callId ? toolNameById.get(callId) : undefined) ?? 'tool';
        const ok = block['is_error'] !== true;
        const errMsg = !ok && typeof block['content'] === 'string' ? block['content'] : undefined;
        toolCalls.push({ name, ok });
        events.push({
          type: 'tool_end',
          name,
          ok,
          ...(callId ? { callId } : {}),
          ...(errMsg ? { error: errMsg } : {}),
        });
      }
      return events;
    }

    if (type === 'result') {
      const env = parseClaudeResultRecord(parsed, observedModel ?? fallbackModel);
      if (env) {
        resultEnvelope = env;
        if (env.usage) events.push({ type: 'usage', usage: env.usage });
        if (env.text && textSegments.length === 0) {
          events.push({ type: 'text', text: env.text });
        }
        if (!env.ok) {
          events.push({ type: 'error', message: env.errorMessage ?? 'Claude CLI error' });
        }
      }
      return events;
    }

    return [{ type: 'raw', stream: 'stdout', text: `${raw}\n` }];
  };

  return {
    feed(chunk: string, stream: 'stdout' | 'stderr'): readonly AgentEvent[] {
      if (stream === 'stderr') {
        return [{ type: 'raw', stream: 'stderr', text: chunk }];
      }
      const events: AgentEvent[] = [];
      lineBuffer += chunk;
      const lines = lineBuffer.split(/\r?\n/);
      lineBuffer = lines.pop() ?? '';
      for (const raw of lines) {
        events.push(...handleLine(raw));
      }
      return events;
    },
    finalize(exec: SandboxExecResult): AgentParsedOutput {
      if (lineBuffer.trim().length > 0) {
        handleLine(lineBuffer);
        lineBuffer = '';
      }
      const envelope = resultEnvelope ?? parseClaudeJsonEnvelope(exec.stdout, observedModel ?? fallbackModel);
      if (envelope) {
        const ok = exec.exitCode === 0 && !exec.timedOut && envelope.ok;
        const finalObservedModel = envelope.model ?? observedModel;
        const usage = envelope.usage
          ?? parsePlainTextTokenUsage(exec.stdout, exec.stderr, finalObservedModel ?? fallbackModel, structuredUsageOnly);
        const classified = ok ? undefined : classifyErrorKind(exec.stderr, undefined, envelope.errorMessage);
        return {
          ok,
          text: envelope.text ?? (textSegments.length > 0 ? textSegments.join('\n') : exec.stdout),
          rawStdout: exec.stdout,
          ...(finalObservedModel ? { model: finalObservedModel } : {}),
          usage,
          ...(envelope.costUsd !== undefined ? { costUsd: envelope.costUsd } : {}),
          toolCalls,
          ...(!ok
            ? {
                error: {
                  message: envelope.errorMessage || exec.stderr.trim() || `Exit code: ${exec.exitCode}`,
                  kind: classified!.kind,
                  ...(classified!.retryAfterMs !== undefined ? { retryAfterMs: classified!.retryAfterMs } : {}),
                },
              }
            : {}),
        };
      }

      const ok = exec.exitCode === 0 && !exec.timedOut;
      const classified = ok ? undefined : classifyErrorKind(exec.stderr);
      return {
        ok,
        text: textSegments.length > 0 ? textSegments.join('\n') : exec.stdout,
        ...(observedModel ? { model: observedModel } : {}),
        usage: parsePlainTextTokenUsage(exec.stdout, exec.stderr, observedModel ?? fallbackModel, structuredUsageOnly),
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

export class ClaudeAdapter implements AgentAdapter {
  readonly name = 'claude';
  readonly defaultModel?: string;

  private readonly cliCommand: string;
  private readonly effort?: AgentEffort;
  private readonly outputFormat: ClaudeOutputFormat;
  private readonly promptTransport: 'auto' | 'argv' | 'stdin';
  private readonly defaultTimeoutMs: number;
  private readonly defaultBuiltInTools?: readonly string[];
  private readonly defaultAllowedTools?: readonly string[];
  private readonly strictMcpConfig: boolean;
  private readonly mcpConfigFormat: 'bare' | 'wrapped';
  private readonly structuredUsageOnly: boolean;
  private readonly extraArgs: readonly string[];
  private readonly defaultEnv?: Readonly<Record<string, string | undefined>>;

  constructor(options: ClaudeAdapterOptions = {}) {
    this.cliCommand = options.cliCommand?.trim() || 'claude';
    this.defaultModel = options.model?.trim() || undefined;
    this.effort = options.effort;
    this.outputFormat = options.outputFormat ?? 'stream-json';
    this.promptTransport = options.promptTransport ?? 'auto';
    this.defaultTimeoutMs = options.timeoutMs ?? 120_000;
    this.defaultBuiltInTools = options.builtInTools;
    this.defaultAllowedTools = options.allowedTools;
    this.strictMcpConfig = options.strictMcpConfig ?? false;
    this.mcpConfigFormat = options.mcpConfigFormat ?? 'bare';
    this.structuredUsageOnly = options.structuredUsageOnly ?? false;
    this.extraArgs = options.extraArgs ?? [];
    this.defaultEnv = options.env ? { ...options.env } : undefined;
  }

  private buildEnv(request: AgentRequest): Record<string, string | undefined> {
    const env: Record<string, string | undefined> = {};
    for (const key of CLAUDE_AUTH_ENV_KEYS) {
      if (process.env[key]) env[key] = process.env[key];
    }
    if (this.defaultEnv) Object.assign(env, this.defaultEnv);
    if (request.env) Object.assign(env, request.env);
    return env;
  }

  async invoke(request: AgentRequest, runtime: AdapterExecutionContext): Promise<AgentResponse> {
    const model = request.model ?? this.defaultModel;
    const useStdin = this.promptTransport === 'stdin'
      || (this.promptTransport === 'auto' && request.prompt.length > LONG_PROMPT_STDIN_THRESHOLD);
    const args: string[] = [...this.extraArgs, '-p'];
    if (!useStdin) args.push(request.prompt);

    if (request.systemPrompt) {
      args.push('--append-system-prompt', request.systemPrompt);
    }
    const effort = request.effort ?? this.effort;
    if (effort) {
      args.push('--effort', effort);
    }
    for (const dir of request.filesystem?.addDirs ?? []) {
      args.push('--add-dir', dir);
    }

    const rawBuiltInTools = request.providerOptions?.['builtInTools'];
    const builtInTools =
      Array.isArray(rawBuiltInTools) && rawBuiltInTools.every((v): v is string => typeof v === 'string')
        ? rawBuiltInTools
        : this.defaultBuiltInTools;
    if (builtInTools !== undefined) {
      args.push('--tools', builtInTools.join(','));
    }

    const allowed = request.tools?.allow ?? this.defaultAllowedTools;
    if (allowed && allowed.length > 0) {
      args.push('--allowedTools', allowed.join(','));
    }
    const disallowed = collectDisallowedTools(request.tools);
    if (disallowed.length > 0) {
      args.push('--disallowedTools', disallowed.join(','));
    }

    const strictMcp = typeof request.providerOptions?.['strictMcpConfig'] === 'boolean'
      ? (request.providerOptions['strictMcpConfig'] as boolean)
      : this.strictMcpConfig;
    if (strictMcp) args.push('--strict-mcp-config');

    args.push('--output-format', this.outputFormat);
    if (this.outputFormat === 'stream-json') {
      args.push('--verbose');
    }
    if (model) args.push('--model', model);

    if (request.mcpServers && Object.keys(request.mcpServers).length > 0) {
      const mapped = Object.fromEntries(
        Object.entries(request.mcpServers).map(([name, spec]) => [name, mapMcpServer(spec)]),
      );
      if (this.mcpConfigFormat === 'wrapped') {
        args.push('--mcp-config', JSON.stringify({ mcpServers: mapped }));
      } else {
        for (const [name, cfg] of Object.entries(mapped)) {
          args.push('--mcp-config', JSON.stringify({ [name]: cfg }));
        }
      }
    }

    const timeout = request.timeout ?? { totalMs: this.defaultTimeoutMs };
    const { response } = await runtime.exec(
      {
        command: this.cliCommand,
        args,
        ...(useStdin ? { stdin: request.prompt } : {}),
        env: this.buildEnv(request),
        timeout,
      },
      createClaudeParser(model, this.structuredUsageOnly),
    );
    return response;
  }
}

export function claude(options?: ClaudeAdapterOptions): ClaudeAdapter {
  return new ClaudeAdapter(options);
}
