import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { createHash } from 'node:crypto';
import { writeFile, readFile, mkdtemp, rm } from 'node:fs/promises';
import type { AgentInvocation, AgentResult } from '../context/types.js';
import {
  getAgentBackendOptions,
  type AgentBackend,
  type AgentBackendDescriptor,
  type AgentInvocationOptions,
  type AgentOutputEventFormatter,
  type BackendRuntimeConfig,
  type DeepSeekHarnessApprovalPolicy,
  type DeepSeekHarnessBackendOptions,
  type LoggerLike,
} from './contract.js';
import { parseDshJsonl } from './dsh-jsonl.js';
import {
  classifyTransientFailure,
  isRecord,
  parsePlainTextTokenUsage,
  readInlineAgentPrompt,
  runCliInvocation,
} from './cli-runner.js';
import { extractErrorMessage, summarizeToolArgs } from './log-formatter.js';
import { resolveToolRestrictions } from './tool-policy.js';

const DSH_TEXT_SEEN_KEY = 'dshTextSeen';
const DSH_PROGRESS_EVENTS = new Set(['text', 'thinking', 'tool_call', 'tool_result']);
const DSH_SHELL_PLUGINS = ['tool-bash', 'tool-pwsh', 'tool-jobs'] as const;
const DSH_DELEGATE_PLUGINS = [
  'tool-subagent',
  'tool-subagent-fork',
  'tool-subagent-control',
  'tool-agent-team',
  'tool-workflow',
] as const;

export function isDshProgressEvent(parsed: Record<string, unknown>): boolean {
  return typeof parsed['type'] === 'string' && DSH_PROGRESS_EVENTS.has(parsed['type']);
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
 * Format DeepSeek Harness (`dsh --profile headless --json`) events into
 * human-readable log segments.
 */
export const formatDshOutputEvent: AgentOutputEventFormatter = (parsed, _rawLine, context) => {
  const type = typeof parsed['type'] === 'string' ? parsed['type'] : '';

  if (type === 'text') {
    const text = typeof parsed['text'] === 'string' ? parsed['text'] : '';
    if (text.trim()) {
      context.state.set(DSH_TEXT_SEEN_KEY, true);
      context.segments.push({ kind: 'line', text });
    }
    return true;
  }

  if (type === 'thinking') {
    const text = typeof parsed['text'] === 'string' ? parsed['text'] : '';
    if (text.trim()) context.segments.push({ kind: 'line', text: `[thinking] ${text}` });
    return true;
  }

  if (type === 'tool_call') {
    const toolName =
      typeof parsed['tool'] === 'string' && parsed['tool'].length > 0 ? parsed['tool'] : 'tool';
    const callId =
      typeof parsed['callId'] === 'string' && parsed['callId'].length > 0
        ? parsed['callId']
        : undefined;
    if (callId) context.toolCallNameById.set(callId, toolName);
    const detail = summarizeToolArgs(parsed['input']);
    context.segments.push({
      kind: 'line',
      text: `[tool → ${toolName}]${detail ? ` ${detail}` : ''}`,
    });
    return true;
  }

  if (type === 'tool_result') {
    const callId =
      typeof parsed['callId'] === 'string' && parsed['callId'].length > 0
        ? parsed['callId']
        : undefined;
    const toolName = (callId ? context.toolCallNameById.get(callId) : undefined) ?? 'tool';
    const ok = parsed['status'] !== 'error';
    const errMsg = !ok
      ? extractErrorMessage(parsed['error']) ?? extractErrorMessage(parsed['result'])
      : undefined;
    context.segments.push({
      kind: 'line',
      text: `[tool ${ok ? '✓' : '✕'} ${toolName}]${errMsg ? `: ${errMsg}` : ''}`,
    });
    return true;
  }

  if (type === 'final') {
    const text = typeof parsed['text'] === 'string' ? parsed['text'] : '';
    if (text.trim() && context.state.get(DSH_TEXT_SEEN_KEY) !== true) {
      context.segments.push({ kind: 'line', text });
    }
    const reason = isRecord(parsed['reason']) ? parsed['reason'] : undefined;
    if (reason && reason['kind'] !== 'completed') {
      const errMsg = extractErrorMessage(reason['error']);
      context.segments.push({
        kind: 'line',
        text: `[error] ${errMsg ?? (typeof reason['kind'] === 'string' ? reason['kind'] : 'DSH turn failed')}`,
      });
    }
    return true;
  }

  if (type === 'session' || type === 'status') {
    return true;
  }

  return false;
};

/** Descriptor encapsulating DeepSeek Harness (`dsh`) conventions and log formatting. */
export const deepseekBackendDescriptor: AgentBackendDescriptor = {
  name: 'deepseek',
  defaultCliCommand: 'dsh',
  defaultAgentDir: 'agents',
  usesGenericModel: false,
  resolveConfiguredModel: (config) =>
    getAgentBackendOptions<DeepSeekHarnessBackendOptions>(config, 'deepseek')?.model?.trim() || undefined,
  resolveCliCommand: (config) =>
    getAgentBackendOptions<DeepSeekHarnessBackendOptions>(config, 'deepseek')?.cliCommand?.trim() || 'dsh',
  resolveAgentDir: (config) =>
    getAgentBackendOptions<DeepSeekHarnessBackendOptions>(config, 'deepseek')?.agentDir,
  workspace: {
    excludeDirs: ['.dsh/'],
    // DSH reads plain role files directly through its backend; no worktree agent-file sync.
    mcpConfig: {
      relPath: '.dsh/mcp.json',
    },
  },
  formatOutputEvent: formatDshOutputEvent,
  isProgressEvent: isDshProgressEvent,
};

/**
 * Backend that invokes CADRE agents through the DeepSeek Harness (`dsh`)
 * headless profile's one-shot JSON event stream.
 */
export class DeepSeekHarnessBackend implements AgentBackend {
  readonly name = 'deepseek';
  readonly descriptor = deepseekBackendDescriptor;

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

  getDefaultModel(): string | undefined {
    return this.model;
  }

  async init(): Promise<void> {
    this.logger.debug(`DeepSeekHarnessBackend initialized (cli: ${this.cliCommand}, profile: ${this.profile})`);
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
      const relPath = this.descriptor.workspace?.mcpConfig?.relPath ?? '.dsh/mcp.json';
      const raw = JSON.parse(await readFile(join(worktreePath, relPath), 'utf-8')) as unknown;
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

    const restrictions = resolveToolRestrictions(invocation);
    if (restrictions.denyShell) {
      for (const id of DSH_SHELL_PLUGINS) entries.push({ id, disabled: true });
    }
    if (restrictions.denyWrite) {
      entries.push({
        id: 'tool-fs',
        config: { read: true, readImage: true, write: false, edit: false, applyPatch: false },
      });
    }
    if (restrictions.denyDelegate) {
      for (const id of DSH_DELEGATE_PLUGINS) entries.push({ id, disabled: true });
    }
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
    const stdin = await readInlineAgentPrompt(this.agentDir, invocation, worktreePath);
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
            const usage = parsePlainTextTokenUsage(r, this.structuredUsageOnly);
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
