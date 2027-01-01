import { native } from '@cadre-dev/native';
import { rethrowAgentError } from './errors.js';
import type {
  AgentAdapter,
  AgentAdapterKind,
  AgentEffort,
  AgentRequest,
  PreparedLaunch,
} from './types.js';

export interface GenericAcpOptions {
  readonly name?: string;
  readonly command: string;
  readonly args?: readonly string[];
  readonly model?: string;
  readonly effort?: AgentEffort;
  readonly timeoutMs?: number;
  readonly env?: Readonly<Record<string, string | null>>;
  readonly extraReadableRoots?: readonly string[];
  readonly allowLocalLoopback?: boolean;
  readonly sessionMeta?: Readonly<Record<string, unknown>>;
  readonly structuredUsageOnly?: boolean;
}

export interface CopilotAdapterOptions {
  readonly cliCommand?: string;
  readonly model?: string;
  readonly effort?: AgentEffort;
  readonly contextTier?: string;
  readonly timeoutMs?: number;
  readonly noCustomInstructions?: boolean;
  readonly disableBuiltinMcps?: boolean;
  readonly tools?: readonly string[];
  readonly structuredUsageOnly?: boolean;
  readonly extraArgs?: readonly string[];
  /** Optional static auth token override (for tests or pre-resolved tokens). */
  readonly authToken?: string;
}

export interface AntigravityAuthSeed {
  readonly unifiedSession: boolean;
  readonly tokenJson: string;
}

export interface AntigravityAdapterOptions {
  readonly cliCommand?: string;
  readonly model?: string;
  readonly effort?: AgentEffort;
  readonly contextTier?: string;
  readonly timeoutMs?: number;
  readonly structuredUsageOnly?: boolean;
  readonly extraArgs?: readonly string[];
  /** Optional pre-resolved auth seed override (for deterministic testing). */
  readonly authSeed?: AntigravityAuthSeed;
}

export interface DeepSeekAdapterOptions {
  readonly cliCommand?: string;
  readonly profile?: string;
  readonly patchPath?: string;
  readonly model?: string;
  readonly effort?: AgentEffort;
  readonly timeoutMs?: number;
  readonly structuredUsageOnly?: boolean;
  readonly extraArgs?: readonly string[];
}

export type ClaudeOutputFormat = 'stream-json' | 'json';
export type ClaudePromptTransport = 'stdin' | 'auto' | 'argv';
export type ClaudeMcpConfigFormat = 'bare' | 'wrapped';

export interface ClaudeAdapterOptions {
  readonly cliCommand?: string;
  readonly model?: string;
  readonly effort?: AgentEffort;
  readonly outputFormat?: ClaudeOutputFormat;
  readonly promptTransport?: ClaudePromptTransport;
  readonly timeoutMs?: number;
  readonly builtInTools?: readonly string[];
  readonly allowedTools?: readonly string[];
  readonly strictMcpConfig?: boolean;
  readonly mcpConfigFormat?: ClaudeMcpConfigFormat;
  readonly structuredUsageOnly?: boolean;
  readonly extraArgs?: readonly string[];
}

/** @internal Serialize an `AgentRequest` to the Rust wire JSON shape. */
export function serializeAgentRequest(request: AgentRequest): Record<string, unknown> {
  const env: Record<string, string | null> | undefined = request.env
    ? Object.fromEntries(
        Object.entries(request.env).map(([k, v]) => [k, v === undefined ? null : v]),
      )
    : undefined;

  return {
    ...(request.adapter !== undefined ? { adapter: request.adapter } : {}),
    ...(request.invocationId !== undefined ? { invocationId: request.invocationId } : {}),
    prompt: request.prompt,
    ...(request.systemPrompt !== undefined ? { systemPrompt: request.systemPrompt } : {}),
    cwd: request.cwd,
    ...(request.model !== undefined ? { model: request.model } : {}),
    ...(request.effort !== undefined ? { effort: request.effort } : {}),
    ...(request.tools !== undefined ? { tools: request.tools } : {}),
    ...(request.mcpServers !== undefined ? { mcpServers: request.mcpServers } : {}),
    ...(request.filesystem !== undefined ? { filesystem: request.filesystem } : {}),
    ...(request.timeout !== undefined ? { timeout: request.timeout } : {}),
    ...(env !== undefined ? { env } : {}),
    ...(request.tags !== undefined ? { tags: request.tags } : {}),
    ...(request.providerOptions !== undefined ? { providerOptions: request.providerOptions } : {}),
    ...(request.structuredUsageOnly !== undefined
      ? { structuredUsageOnly: request.structuredUsageOnly }
      : {}),
  };
}

function makeAdapter(
  name: string,
  kind: AgentAdapterKind,
  defaultModel: string | undefined,
  options: Record<string, unknown>,
): AgentAdapter {
  return Object.freeze({
    name,
    kind,
    ...(defaultModel ? { defaultModel } : {}),
    options: Object.freeze({ ...options }),
    async prepareLaunch(request: AgentRequest, confined = true): Promise<PreparedLaunch> {
      try {
        const res = await native.prepareAgentLaunch(
          { name, kind, options },
          serializeAgentRequest(request),
          confined,
        );
        return res as unknown as PreparedLaunch;
      } catch (err) {
        rethrowAgentError(err);
      }
    },
  });
}

/** Create a generic ACP v1 adapter for any ACP-compliant command (`gemini --acp`, `claude-agent-acp`, etc.). */
export function acp(options: GenericAcpOptions): AgentAdapter {
  const name = options.name?.trim() || 'acp';
  return makeAdapter(name, 'acp', options.model?.trim() || undefined, { ...options, name });
}

/** Create the built-in GitHub Copilot ACP adapter (`copilot --acp --stdio`). */
export function copilot(options: CopilotAdapterOptions = {}): AgentAdapter {
  return makeAdapter('copilot', 'copilot', options.model?.trim() || undefined, { ...options });
}

/** Create the built-in Google Antigravity ACP adapter (`agy acp --stdio`). */
export function antigravity(options: AntigravityAdapterOptions = {}): AgentAdapter {
  return makeAdapter('antigravity', 'antigravity', options.model?.trim() || undefined, {
    ...options,
  });
}

/** Create the built-in DeepSeek Harness ACP adapter (`dsh --profile acp`). */
export function deepseek(options: DeepSeekAdapterOptions = {}): AgentAdapter {
  return makeAdapter('deepseek', 'deepseek', options.model?.trim() || undefined, { ...options });
}

/** Create the built-in Claude CLI `stream-json` fallback adapter (`claude -p --output-format stream-json --verbose`). */
export function claude(options: ClaudeAdapterOptions = {}): AgentAdapter {
  return makeAdapter('claude', 'claude', options.model?.trim() || undefined, { ...options });
}
