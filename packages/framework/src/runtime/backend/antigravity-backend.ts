import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import type { AgentInvocation, AgentResult, TokenUsageDetail } from '../context/types.js';
import {
  getAgentBackendOptions,
  type AgentBackend,
  type AgentBackendDescriptor,
  type AgentInvocationOptions,
  type AgentOutputEventFormatter,
  type AntigravityBackendOptions,
  type AntigravityEffortLevel,
  type AntigravityMode,
  type AntigravityOutputFormat,
  type BackendRuntimeConfig,
  type LoggerLike,
} from './contract.js';
import {
  parseAntigravityJsonEnvelope,
  parseAntigravityStreamJson,
} from './antigravity-json.js';
import {
  classifyTransientFailure,
  isRecord,
  parsePlainTextTokenUsage,
  readInlineAgentPrompt,
  runCliInvocation,
} from './cli-runner.js';
import { extractErrorMessage, summarizeToolArgs } from './log-formatter.js';
import { resolveToolRestrictions } from './tool-policy.js';

const ANTIGRAVITY_PROGRESS_STEP_TYPES = new Set(['agent_response', 'tool']);
const ANTIGRAVITY_SCRATCH_MCP_CONFIG_REL = '.gemini/config/mcp_config.json';
const ANTIGRAVITY_SCRATCH_HOOKS_CONFIG_REL = '.gemini/config/hooks.json';
const ANTIGRAVITY_SHELL_TOOLS = [
  'run_command',
  'shell_exec',
  'send_command_input',
  'command_status',
  'manage_task',
  'execute_notebook',
] as const;
const ANTIGRAVITY_WRITE_TOOLS = [
  'write_file',
  'edit_file',
  'multi_replace_file_content',
  'replace_file_content',
  'delete_file',
  'delete_directory',
  'edit_notebook',
  'file_change',
  'code_action',
  'move',
] as const;
const ANTIGRAVITY_DELEGATE_TOOLS = [
  'invoke_subagent',
  'define_subagent',
  'manage_subagents',
  'send_message',
  'run_workflow',
  'swarm',
] as const;

function denyHookCommand(reason: string): string {
  const payload = JSON.stringify({ decision: 'deny', reason });
  return process.platform === 'win32'
    ? `echo ${payload}`
    : `printf '%s\\n' '${payload.replaceAll("'", "'\\''")}'`;
}

function stringRecord(value: unknown): Record<string, string> | undefined {
  if (!isRecord(value)) return undefined;
  const entries = Object.entries(value).filter((entry): entry is [string, string] => typeof entry[1] === 'string');
  return entries.length > 0 ? Object.fromEntries(entries) : undefined;
}

export function isAntigravityProgressEvent(parsed: Record<string, unknown>): boolean {
  if (parsed['event'] !== 'step_update') return false;
  const update = isRecord(parsed['step_update']) ? parsed['step_update'] : undefined;
  return typeof update?.['step_type'] === 'string' && ANTIGRAVITY_PROGRESS_STEP_TYPES.has(update['step_type']);
}

/**
 * Format Google Antigravity CLI (`agy --output-format stream-json`) events
 * into human-readable log segments.
 */
export const formatAntigravityOutputEvent: AgentOutputEventFormatter = (parsed, _rawLine, context) => {
  const eventName = typeof parsed['event'] === 'string' ? parsed['event'] : '';
  if (eventName === 'init') return true;

  if (eventName === 'step_update') {
    const update = isRecord(parsed['step_update']) ? parsed['step_update'] : undefined;
    if (!update) return true;
    const stepType = typeof update['step_type'] === 'string' ? update['step_type'] : '';
    const state = typeof update['state'] === 'string' ? update['state'].trim().toUpperCase() : '';
    if (stepType === 'agent_response') {
      const delta = typeof update['text_delta'] === 'string' ? update['text_delta'] : '';
      if (delta) {
        const last = context.segments.at(-1);
        if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
          last.deltaText += delta;
        } else {
          context.segments.push({ kind: 'message', deltaText: delta });
        }
      }
    } else if (stepType === 'tool') {
      const toolInfo = isRecord(update['tool_info']) ? update['tool_info'] : undefined;
      const toolName =
        typeof update['tool_name'] === 'string' && update['tool_name'].length > 0
          ? update['tool_name']
          : toolInfo && typeof toolInfo['name'] === 'string' && toolInfo['name'].length > 0
            ? toolInfo['name']
            : 'tool';
      if (state === 'ACTIVE') {
        const detail = summarizeToolArgs(toolInfo?.['parameters']);
        context.segments.push({
          kind: 'line',
          text: `[tool → ${toolName}]${detail ? ` ${detail}` : ''}`,
        });
      } else if (state === 'DONE' || state === 'ERROR' || state === 'FAILED') {
        const ok = state === 'DONE';
        const errMsg = !ok ? extractErrorMessage(toolInfo?.['output']) : undefined;
        context.segments.push({
          kind: 'line',
          text: `[tool ${ok ? '✓' : '✕'} ${toolName}]${errMsg ? `: ${errMsg}` : ''}`,
        });
      }
    }
    return true;
  }

  if (eventName === 'result') {
    const res = isRecord(parsed['result']) ? parsed['result'] : parsed;
    const status = typeof res['status'] === 'string' ? res['status'].trim().toLowerCase() : '';
    const ok = !status || ['success', 'ok', 'completed', 'complete'].includes(status);
    if (!ok) {
      const errMsg = extractErrorMessage(res['error']) ?? `status: ${res['status']}`;
      context.segments.push({ kind: 'line', text: `[error] ${errMsg}` });
    }
    return true;
  }

  return false;
};

/** Descriptor encapsulating Google Antigravity CLI (`agy`) conventions and log formatting. */
export const antigravityBackendDescriptor: AgentBackendDescriptor = {
  name: 'antigravity',
  defaultCliCommand: 'agy',
  defaultAgentDir: 'agents',
  usesGenericModel: false,
  resolveConfiguredModel: (config) =>
    getAgentBackendOptions<AntigravityBackendOptions>(config, 'antigravity')?.model?.trim() || undefined,
  resolveCliCommand: (config) =>
    getAgentBackendOptions<AntigravityBackendOptions>(config, 'antigravity')?.cliCommand?.trim() || 'agy',
  resolveAgentDir: (config) =>
    getAgentBackendOptions<AntigravityBackendOptions>(config, 'antigravity')?.agentDir,
  workspace: {
    excludeDirs: ['.agents/'],
    agentFiles: {
      destRelDir: '.agents/agents',
      formatFile: ({ agentName, description, body }) => {
        const frontmatter = [
          '---',
          `name: ${agentName}`,
          `description: "${description.replace(/"/g, '\\"')}"`,
          'mainAgent: true',
          'subagent: true',
          '---',
          '',
        ].join('\n');
        return {
          fileName: `${agentName}.md`,
          content: frontmatter + body,
        };
      },
    },
    mcpConfig: {
      relPath: '.agents/mcp_config.json',
    },
  },
  formatOutputEvent: formatAntigravityOutputEvent,
  isProgressEvent: isAntigravityProgressEvent,
};

/**
 * Backend that invokes CADRE agents via Google's Antigravity CLI (`agy`).
 */
export class AntigravityBackend implements AgentBackend {
  readonly name = 'antigravity';
  readonly descriptor = antigravityBackendDescriptor;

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

  getDefaultModel(): string | undefined {
    return this.model;
  }

  async init(): Promise<void> {
    this.logger.debug(`AntigravityBackend initialized (cli: ${this.cliCommand}, outputFormat: ${this.outputFormat})`);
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

  private mapMcpServer(name: string, raw: Record<string, unknown>): Record<string, unknown> {
    const disabled = typeof raw['disabled'] === 'boolean' ? raw['disabled'] : false;
    if (typeof raw['command'] === 'string' && raw['command'].trim().length > 0) {
      const args = Array.isArray(raw['args'])
        ? raw['args'].filter((arg): arg is string => typeof arg === 'string')
        : undefined;
      const env = stringRecord(raw['env']);
      return {
        command: raw['command'],
        ...(args && args.length > 0 ? { args } : {}),
        ...(env ? { env } : {}),
        ...(typeof raw['cwd'] === 'string' && raw['cwd'].trim().length > 0 ? { cwd: raw['cwd'] } : {}),
        disabled,
      };
    }
    const url =
      typeof raw['url'] === 'string' && raw['url'].trim().length > 0
        ? raw['url']
        : typeof raw['serverUrl'] === 'string' && raw['serverUrl'].trim().length > 0
          ? raw['serverUrl']
          : undefined;
    if (url !== undefined) {
      const headers = stringRecord(raw['headers']);
      return {
        url,
        ...(headers ? { headers } : {}),
        disabled,
      };
    }
    throw new Error(
      `Antigravity backend cannot map MCP server "${name}" to mcp_config.json `
      + '(expected a string command or url/serverUrl)',
    );
  }

  private async readWorkspaceMcpServers(worktreePath: string): Promise<Record<string, unknown>> {
    try {
      const relPath = this.descriptor.workspace?.mcpConfig?.relPath ?? '.agents/mcp_config.json';
      const raw = JSON.parse(await readFile(join(worktreePath, relPath), 'utf-8')) as unknown;
      if (!isRecord(raw) || !isRecord(raw['mcpServers'])) return {};
      return raw['mcpServers'];
    } catch {
      return {};
    }
  }

  private async buildMcpConfigJson(
    invocation: AgentInvocation,
    worktreePath: string,
  ): Promise<string | undefined> {
    const workspaceServers = await this.readWorkspaceMcpServers(worktreePath);
    const merged: Record<string, unknown> = {
      ...workspaceServers,
      ...(invocation.mcpServers ?? {}),
    };
    const entries = Object.entries(merged);
    if (entries.length === 0) return undefined;
    const mcpServers: Record<string, Record<string, unknown>> = {};
    for (const [name, raw] of entries) {
      if (!isRecord(raw)) {
        throw new Error(`Antigravity backend MCP server "${name}" config must be an object`);
      }
      mcpServers[name] = this.mapMcpServer(name, raw);
    }
    return JSON.stringify({ mcpServers }, null, 2);
  }

  private buildHooksConfigJson(invocation: AgentInvocation): string | undefined {
    const restrictions = resolveToolRestrictions(invocation);
    const blocked: string[] = [];
    if (restrictions.denyShell) blocked.push(...ANTIGRAVITY_SHELL_TOOLS);
    if (restrictions.denyWrite) blocked.push(...ANTIGRAVITY_WRITE_TOOLS);
    if (restrictions.denyDelegate) blocked.push(...ANTIGRAVITY_DELEGATE_TOOLS);
    if (blocked.length === 0) return undefined;
    return JSON.stringify({
      'cadre-tool-policy': {
        PreToolUse: [
          {
            matcher: blocked.join('|'),
            hooks: [
              {
                type: 'command',
                command: denyHookCommand('Tool disabled by invocation policy'),
              },
            ],
          },
        ],
      },
    }, null, 2);
  }

  async invoke(
    invocation: AgentInvocation,
    worktreePath: string,
    options?: AgentInvocationOptions,
  ): Promise<AgentResult> {
    const prompt = await readInlineAgentPrompt(this.agentDir, invocation, worktreePath);
    const model = invocation.modelOverride ?? this.model;
    const timeout = invocation.timeout ?? this.defaultTimeout;
    const args = this.buildArgs(prompt, invocation, model);
    const mcpConfigJson = await this.buildMcpConfigJson(invocation, worktreePath);
    const hooksConfigJson = this.buildHooksConfigJson(invocation);
    if (mcpConfigJson && !options?.sandbox?.confined) {
      this.logger.warn(
        'AntigravityBackend received mcpServers without OS confinement; skipping scratch HOME mcp_config.json injection',
      );
    }
    if (hooksConfigJson && !options?.sandbox?.confined) {
      this.logger.warn(
        'AntigravityBackend received tool restrictions without OS confinement; skipping scratch HOME hooks.json injection',
      );
    }
    const scratchHomeFiles: Record<string, string> = {};
    if (options?.sandbox?.confined) {
      if (mcpConfigJson) scratchHomeFiles[ANTIGRAVITY_SCRATCH_MCP_CONFIG_REL] = mcpConfigJson;
      if (hooksConfigJson) scratchHomeFiles[ANTIGRAVITY_SCRATCH_HOOKS_CONFIG_REL] = hooksConfigJson;
    }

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
      allowLocalLoopback: options?.allowLocalLoopback ?? true,
      ...(Object.keys(scratchHomeFiles).length > 0 ? { scratchHomeFiles } : {}),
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
              : parsePlainTextTokenUsage(r, this.structuredUsageOnly);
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
        const usageParsed = parsePlainTextTokenUsage(r, this.structuredUsageOnly);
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
