import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { randomUUID } from 'node:crypto';
import type { AgentInvocation, AgentResult, TokenUsageDetail } from '../context/types.js';
import { reconcileTokenUsage } from './reconcile-usage.js';
import { withCopilotUsageReceipt, type CopilotUsageReceipt } from './usage-receipt.js';
import {
  getAgentBackendOptions,
  type AgentBackend,
  type AgentBackendDescriptor,
  type AgentInvocationOptions,
  type AgentOutputEventFormatter,
  type AgentOutputMessageSegment,
  type BackendRuntimeConfig,
  type CopilotBackendOptions,
  type CopilotContextTier,
  type CopilotEffortLevel,
  type InvocationFallback,
  type LoggerLike,
} from './contract.js';
import {
  isCopilotProgressEvent,
  parseCopilotJsonl,
  parseCopilotUsageFile,
  type ParsedCopilotUsageFile,
} from './copilot-jsonl.js';
import {
  classifyTransientFailure,
  isRecord,
  parsePlainTextTokenUsage,
  runPhysicalInvocation,
} from './cli-runner.js';
import { extractErrorMessage, summarizeToolArgs } from './log-formatter.js';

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
 * Format Copilot CLI JSONL events into human-readable log segments with
 * `messageId`-aware deduplication of streamed message deltas.
 */
export const formatCopilotOutputEvent: AgentOutputEventFormatter = (parsed, rawLine, context) => {
  const type = typeof parsed['type'] === 'string' ? parsed['type'] : '';
  const data = isRecord(parsed['data']) ? parsed['data'] : parsed;

  if (type === 'assistant.message_delta') {
    const delta =
      typeof data['deltaContent'] === 'string'
        ? data['deltaContent']
        : typeof data['content'] === 'string'
          ? data['content']
          : '';
    if (!delta) return true;

    const messageId =
      typeof data['messageId'] === 'string'
        ? data['messageId']
        : typeof parsed['messageId'] === 'string'
          ? parsed['messageId']
          : undefined;

    if (messageId) {
      let seg = context.messageSegmentsById.get(messageId);
      if (!seg) {
        seg = { kind: 'message', messageId, deltaText: '' };
        context.messageSegmentsById.set(messageId, seg);
        context.segments.push(seg);
      }
      seg.deltaText += delta;
    } else {
      const last = context.segments.at(-1);
      if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
        last.deltaText += delta;
      } else {
        context.segments.push({ kind: 'message', deltaText: delta });
      }
    }
    return true;
  }

  if (type === 'assistant.message') {
    const content = typeof data['content'] === 'string' ? data['content'] : '';
    if (!content) return true;

    const messageId =
      typeof data['messageId'] === 'string'
        ? data['messageId']
        : typeof parsed['messageId'] === 'string'
          ? parsed['messageId']
          : undefined;

    if (messageId) {
      const existing = context.messageSegmentsById.get(messageId);
      if (existing) {
        existing.finalText = content;
      } else {
        const last = context.segments.at(-1);
        if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
          last.messageId = messageId;
          last.finalText = content;
          context.messageSegmentsById.set(messageId, last);
        } else {
          const seg: AgentOutputMessageSegment = {
            kind: 'message',
            messageId,
            deltaText: '',
            finalText: content,
          };
          context.messageSegmentsById.set(messageId, seg);
          context.segments.push(seg);
        }
      }
    } else {
      const last = context.segments.at(-1);
      if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
        last.finalText = content;
      } else {
        context.segments.push({ kind: 'message', deltaText: '', finalText: content });
      }
    }
    return true;
  }

  if (type === 'tool.execution_start') {
    const toolName =
      typeof data['toolName'] === 'string' && data['toolName'].length > 0
        ? data['toolName']
        : 'tool';
    const toolCallId =
      typeof data['toolCallId'] === 'string' && data['toolCallId'].length > 0
        ? data['toolCallId']
        : undefined;
    if (toolCallId) {
      context.toolCallNameById.set(toolCallId, toolName);
    }
    const detail = summarizeToolArgs(data['arguments']);
    context.segments.push({
      kind: 'line',
      text: `[tool → ${toolName}]${detail ? ` ${detail}` : ''}`,
    });
    return true;
  }

  if (type === 'tool.execution_complete') {
    const toolCallId =
      typeof data['toolCallId'] === 'string' && data['toolCallId'].length > 0
        ? data['toolCallId']
        : undefined;
    const toolName =
      (typeof data['toolName'] === 'string' && data['toolName'].length > 0
        ? data['toolName']
        : undefined) ??
      (toolCallId ? context.toolCallNameById.get(toolCallId) : undefined) ??
      'tool';
    const ok = data['success'] !== false;
    const errMsg = !ok ? extractErrorMessage(data['error']) : undefined;
    context.segments.push({
      kind: 'line',
      text: `[tool ${ok ? '✓' : '✕'} ${toolName}]${errMsg ? `: ${errMsg}` : ''}`,
    });
    return true;
  }

  if (type === 'session.error') {
    const msg =
      extractErrorMessage(data['message']) ??
      extractErrorMessage(parsed['message']) ??
      extractErrorMessage(data['error']) ??
      extractErrorMessage(parsed['error']) ??
      rawLine;
    context.segments.push({ kind: 'line', text: `[error] ${msg}` });
    return true;
  }

  return false;
};

/** Descriptor encapsulating GitHub Copilot CLI conventions and log formatting. */
export const copilotBackendDescriptor: AgentBackendDescriptor = {
  name: 'copilot',
  defaultCliCommand: 'copilot',
  defaultAgentDir: '.github/agents',
  resolveConfiguredModel: (config) => config.agent.model,
  resolveCliCommand: (config) =>
    getAgentBackendOptions<CopilotBackendOptions>(config, 'copilot')?.cliCommand?.trim() || 'copilot',
  resolveAgentDir: (config) =>
    getAgentBackendOptions<CopilotBackendOptions>(config, 'copilot')?.agentDir,
  workspace: {
    excludeDirs: ['.github/agents/'],
    agentFiles: {
      destRelDir: '.github/agents',
      formatFile: ({ agentName, displayName, description, body }) => {
        const frontmatter = [
          '---',
          `name: ${displayName}`,
          `description: "${description.replace(/"/g, '\\"')}"`,
          'tools: ["read", "edit", "search", "execute"]',
          '---',
          '',
        ].join('\n');
        return {
          fileName: `${agentName}.agent.md`,
          content: frontmatter + body,
        };
      },
    },
    mcpConfig: {
      relPath: '.github/copilot/mcp.json',
    },
  },
  formatOutputEvent: formatCopilotOutputEvent,
  isProgressEvent: isCopilotProgressEvent,
};

/**
 * Backend that invokes agents via the GitHub Copilot CLI.
 */
export class CopilotBackend implements AgentBackend {
  readonly name = 'copilot';
  readonly descriptor = copilotBackendDescriptor;

  private readonly cliCommand: string;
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

  getDefaultModel(): string | undefined {
    return this.defaultModel;
  }

  async init(): Promise<void> {
    this.logger.debug(`CopilotBackend initialized (cli: ${this.cliCommand})`);
  }

  private buildCopilotCommand(invocation: AgentInvocation, model: string | undefined, usageFilePath?: string) {
    const args: string[] = [];
    let stdin: string | undefined;
    const copilot = invocation.backendOptions?.copilot;
    const policy = invocation.toolPolicy;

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
    if (policy?.builtIn) {
      if (!policy.builtIn.length) throw new RangeError('toolPolicy.builtIn must not be empty');
      args.push('--available-tools', ...policy.builtIn);
    }
    if (policy?.allow) {
      for (const tool of policy.allow) args.push(`--allow-tool=${tool}`);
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
    if (policy?.exclude && policy.exclude.length > 0) {
      if (this.excludedToolsFormat === 'csv') {
        args.push(`--excluded-tools=${policy.exclude.join(',')}`);
      } else {
        for (const tool of policy.exclude) {
          args.push(`--excluded-tools=${tool}`);
        }
      }
    }
    if (policy?.deny && policy.deny.length > 0) {
      for (const tool of policy.deny) {
        args.push(`--deny-tool=${tool}`);
      }
    }
    if (invocation.mcpServers) {
      for (const [name, cfg] of Object.entries(invocation.mcpServers)) {
        args.push('--additional-mcp-config', JSON.stringify({ mcpServers: { [name]: cfg } }));
      }
    }
    return { args, stdin };
  }

  async invoke<TAgent extends string = string>(
    invocation: AgentInvocation<TAgent>,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult<TAgent>> {
    const model = invocation.modelOverride ?? this.defaultModel;
    const timeout = invocation.timeout ?? this.defaultTimeout;
    const runWith = ({ usageFilePath, receipt, reason }: {
      usageFilePath?: string; receipt?: CopilotUsageReceipt; reason?: InvocationFallback['reason'];
    } = {}) =>
      runPhysicalInvocation<ParsedCopilotUsageFile, TAgent>({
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
        parseUsageFile: (rawJson) => parseCopilotUsageFile(rawJson, model),
        parseResult: (r, usageFileResult) => {
          const jsonl = parseCopilotJsonl(r.stdout, model);
          let stdout = r.stdout;
          let rawStdout: string | undefined;
          let tokenUsage: TokenUsageDetail | null;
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
              const parsed = parsePlainTextTokenUsage({ stdout, stderr: r.stderr }, this.structuredUsageOnly, model);
              tokenUsage = parsed.tokenUsage;
              tokenUsageSource = parsed.source;
            }
          } else {
            premiumRequests = usageFileResult?.premiumRequests;
            if (usageFileResult?.tokenUsage) {
              tokenUsage = usageFileResult.tokenUsage;
              tokenUsageSource = 'usage-file';
            } else {
              const parsed = parsePlainTextTokenUsage(r, this.structuredUsageOnly, model);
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
              ? `Agent ${invocation.agent} not found in Copilot agent directory — verify agent instruction files and agentDir configuration`
              : undefined,
            ...transient,
          };
        },
      }, reason, usageFilePath || receipt ? copilotFallback : undefined);

    const confined = options?.executor
      ? options.executor.confined
      : Boolean(options?.sandbox?.confined);
    const supportsHostReceipt = options?.executor
      ? !options.executor.confined || options.executor.supportsWritableRoots === true
      : true;
    if (
      !this.supportsUsageOutputFile
      || !supportsHostReceipt
      || (confined && process.platform !== 'darwin' && process.platform !== 'linux')
    ) {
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
