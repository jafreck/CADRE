/**
 * GitHub Copilot CLI adapter (`copilot --output-format json`).
 *
 * Encapsulates `gh auth token` resolution, automatic `stdin` transport for long
 * prompts, secure `--usage-output-file` receipt collection with fallback, and
 * incremental JSONL event streaming.
 *
 * @module agent/adapters/copilot
 */

import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { readFile, unlink } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { isRecord, readFiniteNumber } from '../../internal/guards.js';
import type { SandboxExecResult } from '../../sandbox/types.js';
import {
  callAliases,
  CopilotCallUsage,
  withCopilotUsageReceipt,
  type CopilotUsageReceipt,
} from '../internal/copilot-usage.js';
import {
  classifyErrorKind,
  parsePlainTextTokenUsage,
  type TransientFailureDetail,
} from '../internal/transient.js';
import {
  accumulate,
  buildTokenUsage,
  complete,
  hasCounters,
  readCounters,
  readFreshAggregate,
  reconcileTokenUsage,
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

export interface CopilotAdapterOptions {
  readonly cliCommand?: string;
  readonly model?: string;
  readonly timeoutMs?: number;
  readonly effort?: AgentEffort;
  readonly allowAllTools?: boolean;
  readonly allowAllPaths?: boolean;
  readonly noCustomInstructions?: boolean;
  readonly disableBuiltinMcps?: boolean;
  readonly contextTier?: string;
  readonly promptTransport?: 'auto' | 'argv' | 'stdin';
  readonly excludedToolsFormat?: 'repeated' | 'csv';
  readonly structuredUsageOnly?: boolean;
  readonly extraArgs?: readonly string[];
  /** Default environment variables merged onto resolved auth env (`undefined` unsets); overridden by `request.env`. */
  readonly env?: Readonly<Record<string, string | undefined>>;
  /** Optional auth token resolver override (defaults to `COPILOT_GITHUB_TOKEN` -> `gh auth token`). */
  readonly resolveAuthToken?: () => Promise<string | undefined>;
}

const LONG_PROMPT_STDIN_THRESHOLD = 16_384;

function isCopilotCliInvocationError(stderr: string): boolean {
  const text = stderr.toLowerCase();
  return (
    text.includes('no such agent:')
    || text.includes('error: option')
    || text.includes('is invalid. allowed choices are')
    || text.includes('unknown option')
  );
}

function isUnsupportedUsageFileFallback(result: AgentResponse, sawJsonl: boolean): boolean {
  return (
    !result.ok
    && result.status === 'failed'
    && !sawJsonl
    && result.usage === null
    && /^(?:error:\s*)?(?:unknown|unrecognized|unsupported)\s+(?:option|flag|argument)[:\s]+['"`]?--usage-output-file(?=['"`.\s]|$)/im.test(
      result.stderr.trim(),
    )
  );
}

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

function parseCumulativeUsage(
  parsed: Record<string, unknown>,
  fallbackModel?: string,
): { readonly usage: TokenUsage; readonly observedModel?: string; readonly premiumRequests?: number } | null {
  const currentModel = typeof parsed['currentModel'] === 'string' && parsed['currentModel'].trim()
    ? parsed['currentModel'].trim()
    : undefined;
  const models = new Map<string, Evidence>();
  let firstMetricModel: string | undefined;

  if (isRecord(parsed['modelMetrics'])) {
    for (const [modelName, entry] of Object.entries(parsed['modelMetrics'])) {
      const row = readCounters(isRecord(entry) ? entry['usage'] : undefined);
      models.set(modelName || 'unknown', row);
      if (hasCounters(row)) firstMetricModel ??= modelName;
    }
  }
  const providerModels = new Map<string, Evidence>();
  if (Array.isArray(parsed['providerModelMetrics'])) {
    for (const entry of parsed['providerModelMetrics']) {
      if (!isRecord(entry)) continue;
      const name = (typeof entry['modelId'] === 'string' && entry['modelId']) || 'unknown';
      const row = readCounters(isRecord(entry['metrics']) ? entry['metrics']['usage'] : undefined);
      const total = providerModels.get(name) ?? {};
      if (providerModels.has(name) && (!complete(total) || !complete(row))) total.suspect = true;
      accumulate(total, row);
      providerModels.set(name, total);
      if (hasCounters(row)) firstMetricModel ??= name;
    }
  }
  const details = isRecord(parsed['tokenDetails'])
    ? Object.fromEntries(
        Object.entries(parsed['tokenDetails']).map(([key, bucket]) => [
          key,
          isRecord(bucket) ? bucket['tokenCount'] : undefined,
        ]),
      )
    : undefined;
  const resolvedModel = currentModel ?? firstMetricModel ?? fallbackModel ?? 'unknown';
  const metricUsage = buildTokenUsage(readFreshAggregate(details, models), models, resolvedModel, true);
  const providerUsage = buildTokenUsage({}, providerModels, resolvedModel, true);
  const usage = providerUsage ? reconcileTokenUsage(metricUsage, providerUsage) : metricUsage;
  if (!usage) return null;
  const premiumRequests = readFiniteNumber(parsed, ['totalPremiumRequestCost', 'totalPremiumRequests', 'premiumRequests']);
  return {
    usage,
    ...(currentModel ? { observedModel: currentModel } : {}),
    ...(premiumRequests !== undefined ? { premiumRequests } : {}),
  };
}

export function parseCopilotUsageFile(
  jsonContent: string,
  fallbackModel?: string,
): { readonly usage: TokenUsage; readonly observedModel?: string; readonly premiumRequests?: number } | null {
  try {
    const parsed = JSON.parse(jsonContent) as unknown;
    return isRecord(parsed) ? parseCumulativeUsage(parsed, fallbackModel) : null;
  } catch {
    return null;
  }
}

interface CopilotStreamState {
  readonly parser: AgentStreamParser;
  readonly sawJsonl: () => boolean;
  setUsageFileResult(
    result: { readonly usage: TokenUsage; readonly observedModel?: string; readonly premiumRequests?: number } | null,
  ): void;
}

function createCopilotStreamParser(
  fallbackModel: string | undefined,
  structuredUsageOnly: boolean,
): CopilotStreamState {
  type TextSegment =
    | { kind: 'raw'; text: string }
    | { kind: 'message'; messageId?: string; deltaText: string; finalText?: string };

  let lineBuffer = '';
  let eventCount = 0;
  let malformedLineCount = 0;
  let sawResult = false;
  let resultExitCode: number | undefined;
  let resultError = false;
  const segments: TextSegment[] = [];
  const messageSegmentsById = new Map<string, Extract<TextSegment, { kind: 'message' }>>();
  const toolCalls: AgentToolCallSummary[] = [];
  const toolNameById = new Map<string, string>();
  const sessionErrors: TransientFailureDetail[] = [];

  const calls = new CopilotCallUsage();
  let terminalUsage: TokenUsage | null = null;
  let checkpointUsageState: TokenUsage | null = null;
  let checkpointBoundary = 0;
  let watermarks: Record<string, unknown> | undefined;
  const firstSeen = new Map<string, number>();
  let afterCheckpoint = new CopilotCallUsage();
  let previousCheckpoint: TokenUsage | null = null;
  let shutdownUsage: TokenUsage | undefined;
  let observedModel: string | undefined;
  let checkpointPremiumRequests: number | undefined;
  let premiumRequests: number | undefined;
  let usageFileResult: { readonly usage: TokenUsage; readonly observedModel?: string; readonly premiumRequests?: number } | null = null;

  const computeCheckpointUsage = (): TokenUsage | null => {
    if (!checkpointUsageState) return null;
    const { models, aggregate } = afterCheckpoint.totals();
    const total = readCounters(checkpointUsageState);
    accumulate(total, aggregate);
    for (const [model, row] of Object.entries(checkpointUsageState.byModel ?? {})) {
      if (model === 'unknown') continue;
      const merged = models.get(model) ?? {};
      accumulate(merged, row);
      models.set(model, merged);
    }
    return buildTokenUsage(total, models, checkpointUsageState.model, false, true);
  };

  const handleLine = (line: string): AgentEvent[] => {
    const trimmed = line.trim();
    if (!trimmed) return [];
    let raw: unknown;
    try {
      raw = JSON.parse(trimmed);
    } catch {
      malformedLineCount += 1;
      segments.push({ kind: 'raw', text: line });
      return [{ type: 'raw', stream: 'stdout', text: `${line}\n` }];
    }
    if (!isRecord(raw) || typeof raw['type'] !== 'string') {
      malformedLineCount += 1;
      segments.push({ kind: 'raw', text: line });
      return [{ type: 'raw', stream: 'stdout', text: `${line}\n` }];
    }

    eventCount += 1;
    const type = raw['type'];
    const data = isRecord(raw['data']) ? raw['data'] : undefined;
    const eventId = typeof raw['id'] === 'string' ? raw['id'] : undefined;
    const out: AgentEvent[] = [];

    const observe = (
      row: Record<string, unknown>,
      model?: string,
      kind?: 'message' | 'usage',
      conversation?: string,
    ): void => {
      const ids = callAliases(row);
      if (kind === 'usage' && eventId) ids.push(`event:${eventId}`);
      const covered = ids.some((id) => (firstSeen.get(id) ?? Infinity) <= checkpointBoundary);
      const accounting = isRecord(row['accounting']) ? row['accounting'] : undefined;
      const watermark = accounting && typeof accounting['sourceSessionId'] === 'string'
        ? watermarks?.[accounting['sourceSessionId']]
        : undefined;
      const newer = typeof watermark === 'number' && typeof accounting?.['sequence'] === 'number'
        ? accounting['sequence'] > watermark
        : !covered && ids.length > 0;
      if (checkpointUsageState && ids.length) {
        const deltaKind = !newer ? 'covered' : kind === 'usage' ? 'usage' : 'identity';
        afterCheckpoint.observe(row, model, deltaKind, eventId);
      }
      const earliest = ids.reduce((n, id) => Math.min(n, firstSeen.get(id) ?? n), eventCount);
      for (const id of ids) firstSeen.set(id, earliest);
      calls.observe(row, model, kind, eventId, conversation);
    };

    switch (type) {
      case 'session.model_change': {
        if (data && typeof data['newModel'] === 'string' && data['newModel'].trim()) {
          observedModel = data['newModel'].trim();
        }
        break;
      }
      case 'assistant.message_delta': {
        if (!data) break;
        const delta = typeof data['deltaContent'] === 'string' ? data['deltaContent'] : '';
        if (!delta) break;
        const messageId = typeof data['messageId'] === 'string' ? data['messageId'] : undefined;
        if (messageId) {
          let seg = messageSegmentsById.get(messageId);
          if (!seg) {
            seg = { kind: 'message', messageId, deltaText: '' };
            messageSegmentsById.set(messageId, seg);
            segments.push(seg);
          }
          seg.deltaText += delta;
        } else {
          const last = segments.at(-1);
          if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
            last.deltaText += delta;
          } else {
            segments.push({ kind: 'message', deltaText: delta });
          }
        }
        out.push({ type: 'text', text: delta, delta: true, ...(messageId ? { messageId } : {}) });
        break;
      }
      case 'assistant.message': {
        if (!data) break;
        if (typeof data['model'] === 'string' && data['model'].trim()) {
          observedModel = data['model'].trim();
        }
        observe(data, undefined, 'message');
        const content = typeof data['content'] === 'string' ? data['content'] : '';
        const messageId = typeof data['messageId'] === 'string' ? data['messageId'] : undefined;
        if (content.length > 0) {
          if (messageId) {
            const existing = messageSegmentsById.get(messageId);
            if (existing) {
              existing.finalText = content;
            } else {
              const last = segments.at(-1);
              if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
                last.messageId = messageId;
                last.finalText = content;
                messageSegmentsById.set(messageId, last);
              } else {
                const seg: Extract<TextSegment, { kind: 'message' }> = {
                  kind: 'message',
                  messageId,
                  deltaText: '',
                  finalText: content,
                };
                messageSegmentsById.set(messageId, seg);
                segments.push(seg);
              }
            }
          } else {
            const last = segments.at(-1);
            if (last && last.kind === 'message' && !last.messageId && last.finalText === undefined) {
              last.finalText = content;
            } else {
              segments.push({ kind: 'message', deltaText: '', finalText: content });
            }
          }
          out.push({ type: 'text', text: content, delta: false, ...(messageId ? { messageId } : {}) });
        }
        break;
      }
      case 'tool.execution_start':
      case 'assistant.tool_call': {
        const name = typeof data?.['toolName'] === 'string' ? data['toolName'] : undefined;
        const callId = typeof data?.['toolCallId'] === 'string' ? data['toolCallId'] : undefined;
        if (name) {
          if (callId) toolNameById.set(callId, name);
          out.push({ type: 'tool_start', name, ...(callId ? { callId } : {}), args: data?.['arguments'] });
        }
        break;
      }
      case 'tool.execution_complete':
      case 'assistant.tool_call_result': {
        const callId = typeof data?.['toolCallId'] === 'string' ? data['toolCallId'] : undefined;
        const name = (typeof data?.['toolName'] === 'string' ? data['toolName'] : undefined)
          ?? (callId ? toolNameById.get(callId) : undefined);
        const ok = data?.['success'] !== false && data?.['status'] !== 'error' && data?.['status'] !== 'failed';
        const errMsg = !ok && typeof data?.['error'] === 'string' ? data['error'] : undefined;
        if (name) {
          toolCalls.push({ name, ok });
          out.push({ type: 'tool_end', name, ok, ...(callId ? { callId } : {}), ...(errMsg ? { error: errMsg } : {}) });
        }
        break;
      }
      case 'assistant.usage': {
        if (data) observe(data, undefined, 'usage');
        break;
      }
      case 'prompt_cache_break': {
        if (isRecord(data?.['beforeRequest'])) observe(data['beforeRequest']);
        if (isRecord(data?.['afterRequest'])) observe(data['afterRequest']);
        break;
      }
      case 'session.shutdown':
      case 'session.usage_checkpoint': {
        if (!data) break;
        const cumulative = parseCumulativeUsage(data, observedModel);
        if (cumulative) {
          if (cumulative.observedModel && !observedModel) {
            observedModel = cumulative.observedModel;
          }
          if (type === 'session.shutdown') {
            shutdownUsage = reconcileTokenUsage(shutdownUsage, cumulative.usage) ?? undefined;
          } else if (
            !checkpointUsageState
            || cumulative.usage.input > checkpointUsageState.input
            || cumulative.usage.output > checkpointUsageState.output
          ) {
            previousCheckpoint = reconcileTokenUsage(previousCheckpoint, computeCheckpointUsage());
            checkpointUsageState = cumulative.usage;
            checkpointBoundary = eventCount;
            watermarks = isRecord(data['usageAccountingWatermarks']) ? data['usageAccountingWatermarks'] : undefined;
            afterCheckpoint = new CopilotCallUsage();
          } else {
            checkpointUsageState = reconcileTokenUsage(checkpointUsageState, cumulative.usage);
          }
        }
        const cpPrem = readFiniteNumber(data, ['totalPremiumRequests', 'totalPremiumRequestCost']);
        if (cpPrem !== undefined) checkpointPremiumRequests = cpPrem;
        break;
      }
      case 'result': {
        sawResult = true;
        const exitCode = readFiniteNumber(raw, ['exitCode', 'exit_code'])
          ?? (data ? readFiniteNumber(data, ['exitCode', 'exit_code']) : undefined);
        if (exitCode !== undefined) resultExitCode = exitCode;
        if (
          raw['is_error'] === true
          || data?.['is_error'] === true
          || raw['status'] === 'error'
          || data?.['status'] === 'error'
        ) {
          resultError = true;
        }
        const usageSources = [raw['usage'], data?.['usage']].filter(isRecord);
        for (const usageSource of usageSources) {
          const prem = readFiniteNumber(usageSource, ['premiumRequests', 'premium_requests']);
          if (prem !== undefined) premiumRequests = prem;
          const direct = buildTokenUsage(readCounters(usageSource), new Map(), 'unknown', false);
          if (direct) terminalUsage = reconcileTokenUsage(terminalUsage, direct);
          const cumulative = parseCumulativeUsage(usageSource, observedModel);
          if (cumulative) shutdownUsage = reconcileTokenUsage(shutdownUsage, cumulative.usage) ?? undefined;
        }
        break;
      }
      case 'error':
      case 'session.error': {
        const errData = data ?? raw;
        const errorType = typeof errData['errorType'] === 'string'
          ? errData['errorType']
          : typeof errData['code'] === 'string'
            ? errData['code']
            : undefined;
        const message = typeof errData['message'] === 'string'
          ? errData['message']
          : typeof errData['error'] === 'string'
            ? errData['error']
            : 'Copilot CLI error';
        const statusCode = readFiniteNumber(errData, ['statusCode', 'status_code', 'status']);
        sessionErrors.push({ errorType, message, statusCode, data: errData });
        out.push({ type: 'error', message });
        break;
      }
    }
    return out;
  };

  return {
    sawJsonl: () => eventCount > 0,
    setUsageFileResult(res) {
      usageFileResult = res;
    },
    parser: {
      feed(chunk: string, stream: 'stdout' | 'stderr'): readonly AgentEvent[] {
        if (stream === 'stderr') {
          return [{ type: 'raw', stream: 'stderr', text: chunk }];
        }
        const events: AgentEvent[] = [];
        lineBuffer += chunk;
        const lines = lineBuffer.split(/\r?\n/);
        lineBuffer = lines.pop() ?? '';
        for (const line of lines) {
          events.push(...handleLine(line));
        }
        return events;
      },
      finalize(exec: SandboxExecResult): AgentParsedOutput {
        if (lineBuffer.trim().length > 0) {
          handleLine(lineBuffer);
          lineBuffer = '';
        }
        const invocationError = isCopilotCliInvocationError(exec.stderr);
        const resultFailed = resultError || (resultExitCode !== undefined && resultExitCode !== 0);
        const malformed = malformedLineCount > 0;
        const streamComplete = eventCount === 0
          ? true
          : sawResult && !resultFailed && !malformed && sessionErrors.length === 0;
        const ok = exec.exitCode === 0 && !exec.timedOut && !invocationError && streamComplete;

        const { models, aggregate } = calls.totals();
        const finalObservedModel = observedModel ?? usageFileResult?.observedModel;
        const resolvedModel = finalObservedModel ?? models.keys().next().value ?? fallbackModel ?? 'unknown';
        const fallback = buildTokenUsage(aggregate, models, resolvedModel, false, true);
        const stream = reconcileTokenUsage(fallback, reconcileTokenUsage(previousCheckpoint, computeCheckpointUsage()));
        const reported = reconcileTokenUsage(shutdownUsage, terminalUsage && { ...terminalUsage, model: resolvedModel });
        const jsonlUsage = reconcileTokenUsage(reported, stream);

        const usage = reconcileTokenUsage(usageFileResult?.usage, jsonlUsage)
          ?? parsePlainTextTokenUsage(exec.stdout, exec.stderr, resolvedModel, structuredUsageOnly);

        const resolvedPremium = usageFileResult?.premiumRequests ?? premiumRequests ?? checkpointPremiumRequests;
        let finalMessageText: string | undefined;
        for (let i = segments.length - 1; i >= 0; i -= 1) {
          const seg = segments[i]!;
          if (seg.kind !== 'message') continue;
          const segText = seg.finalText !== undefined ? seg.finalText : seg.deltaText;
          if (segText.length > 0) {
            finalMessageText = segText;
            break;
          }
        }
        const text = eventCount > 0 ? (finalMessageText ?? '') : exec.stdout;
        const classified = ok ? undefined : classifyErrorKind(exec.stderr, sessionErrors);
        const sessionErrorMsg = sessionErrors.map((e) => e.message).filter(Boolean).join('; ');
        const streamErrorMsg = eventCount > 0
          ? (sessionErrorMsg
            || (resultFailed
              ? `Copilot result reported failure${resultExitCode !== undefined ? ` (exit code ${resultExitCode})` : ''}`
              : !sawResult
                ? 'Copilot event stream ended without a result event'
                : malformed
                  ? 'Copilot event stream contained malformed JSONL output'
                  : ''))
          : '';

        return {
          ok,
          text,
          ...(eventCount > 0 ? { rawStdout: exec.stdout } : {}),
          ...(finalObservedModel ? { model: finalObservedModel } : {}),
          usage,
          toolCalls,
          ...(resolvedPremium !== undefined ? { providerMeta: { premiumRequests: resolvedPremium } } : {}),
          ...(!ok
            ? {
                error: {
                  message: exec.stderr.trim() || streamErrorMsg || `Exit code: ${exec.exitCode}`,
                  kind: invocationError ? 'cli' : classified!.kind,
                  ...(classified!.retryAfterMs !== undefined ? { retryAfterMs: classified!.retryAfterMs } : {}),
                },
              }
            : {}),
        };
      },
    },
  };
}

export class CopilotAdapter implements AgentAdapter {
  readonly name = 'copilot';
  readonly defaultModel?: string;

  private readonly cliCommand: string;
  private readonly defaultTimeoutMs: number;
  private readonly effort?: AgentEffort;
  private readonly allowAllTools: boolean;
  private readonly allowAllPaths: boolean;
  private readonly noCustomInstructions: boolean;
  private readonly disableBuiltinMcps: boolean;
  private readonly contextTier?: string;
  private readonly promptTransport: 'auto' | 'argv' | 'stdin';
  private readonly excludedToolsFormat: 'repeated' | 'csv';
  private readonly structuredUsageOnly: boolean;
  private readonly extraArgs: readonly string[];
  private readonly defaultEnv?: Readonly<Record<string, string | undefined>>;
  private readonly resolveAuthTokenOverride?: () => Promise<string | undefined>;
  private cachedGhTokenPromise?: Promise<string | undefined>;
  private supportsUsageOutputFile = true;

  constructor(options: CopilotAdapterOptions = {}) {
    this.cliCommand = options.cliCommand?.trim() || 'copilot';
    this.defaultModel = options.model?.trim() || undefined;
    this.defaultTimeoutMs = options.timeoutMs ?? 120_000;
    this.effort = options.effort;
    this.allowAllTools = options.allowAllTools ?? false;
    this.allowAllPaths = options.allowAllPaths ?? false;
    this.noCustomInstructions = options.noCustomInstructions ?? false;
    this.disableBuiltinMcps = options.disableBuiltinMcps ?? false;
    this.contextTier = options.contextTier;
    this.promptTransport = options.promptTransport ?? 'auto';
    this.excludedToolsFormat = options.excludedToolsFormat ?? 'repeated';
    this.structuredUsageOnly = options.structuredUsageOnly ?? false;
    this.extraArgs = options.extraArgs ?? [];
    this.defaultEnv = options.env ? { ...options.env } : undefined;
    this.resolveAuthTokenOverride = options.resolveAuthToken;
  }

  private async resolveAuthToken(): Promise<string | undefined> {
    if (this.resolveAuthTokenOverride) return this.resolveAuthTokenOverride();
    if (process.env['COPILOT_GITHUB_TOKEN']) return process.env['COPILOT_GITHUB_TOKEN'];
    if (!this.cachedGhTokenPromise) {
      this.cachedGhTokenPromise = (async () => {
        try {
          const res = await promisify(execFile)('gh', ['auth', 'token'], {
            timeout: 5_000,
            encoding: 'utf-8',
          });
          return res.stdout.trim() || undefined;
        } catch {
          return undefined;
        }
      })();
    }
    const resolved = await this.cachedGhTokenPromise;
    if (!resolved) this.cachedGhTokenPromise = undefined;
    return resolved;
  }

  private buildCommand(
    request: AgentRequest,
    model: string | undefined,
    usageFilePath?: string,
  ): { readonly args: string[]; readonly stdin?: string } {
    const args: string[] = [...this.extraArgs];
    let stdin: string | undefined;

    const effectivePrompt = request.systemPrompt?.trim()
      ? `${request.systemPrompt.trim()}\n\n${request.prompt}`
      : request.prompt;
    const useStdin = this.promptTransport === 'stdin'
      || (this.promptTransport === 'auto' && effectivePrompt.length > LONG_PROMPT_STDIN_THRESHOLD);
    if (useStdin) stdin = effectivePrompt;
    else args.push('-p', effectivePrompt);

    args.push('--no-ask-user', '--output-format', 'json');
    if (usageFilePath) args.push('--usage-output-file', usageFilePath);

    const tools: ToolPolicy | undefined = request.tools;
    if (tools?.allow && tools.allow.length > 0) {
      for (const tool of tools.allow) args.push(`--allow-tool=${tool}`);
    } else if (this.allowAllTools) {
      args.push('--allow-all-tools');
    }

    const denyTools = new Set<string>(tools?.deny ?? []);
    const excludedTools = new Set<string>();
    if (tools?.shell === false) denyTools.add('shell');
    if (tools?.write === false) denyTools.add('write');
    if (tools?.delegate === false) excludedTools.add('task');

    if (excludedTools.size > 0) {
      if (this.excludedToolsFormat === 'csv') {
        args.push(`--excluded-tools=${[...excludedTools].join(',')}`);
      } else {
        for (const tool of excludedTools) args.push(`--excluded-tools=${tool}`);
      }
    }
    for (const tool of denyTools) {
      args.push(`--deny-tool=${tool}`);
    }

    if (this.allowAllPaths) args.push('--allow-all-paths');
    if (this.noCustomInstructions) args.push('--no-custom-instructions');
    if (this.disableBuiltinMcps) args.push('--disable-builtin-mcps');
    const rawContextTier = request.providerOptions?.['contextTier'];
    const contextTier = typeof rawContextTier === 'string'
      ? rawContextTier.trim() || undefined
      : rawContextTier === null
        ? undefined
        : this.contextTier;
    if (contextTier) args.push('--context', contextTier);

    const effort = request.effort ?? this.effort;
    if (effort) {
      args.push('--reasoning-effort', effort);
    }
    for (const dir of request.filesystem?.addDirs ?? []) {
      args.push('--add-dir', dir);
    }
    if (model) args.push('--model', model);

    if (request.mcpServers) {
      for (const [name, spec] of Object.entries(request.mcpServers)) {
        args.push('--additional-mcp-config', JSON.stringify({ mcpServers: { [name]: mapMcpServer(spec) } }));
      }
    }
    return { args, ...(stdin !== undefined ? { stdin } : {}) };
  }

  async invoke(request: AgentRequest, runtime: AdapterExecutionContext): Promise<AgentResponse> {
    const model = request.model ?? this.defaultModel;
    const timeout = request.timeout ?? { totalMs: this.defaultTimeoutMs };

    const env: Record<string, string | undefined> = {};
    const hasExplicitToken =
      (this.defaultEnv !== undefined && Object.prototype.hasOwnProperty.call(this.defaultEnv, 'COPILOT_GITHUB_TOKEN'))
      || (request.env !== undefined && Object.prototype.hasOwnProperty.call(request.env, 'COPILOT_GITHUB_TOKEN'));
    if (!hasExplicitToken) {
      const token = await this.resolveAuthToken();
      if (token) env['COPILOT_GITHUB_TOKEN'] = token;
    }
    if (this.defaultEnv) Object.assign(env, this.defaultEnv);
    if (request.env) Object.assign(env, request.env);

    const runAttempt = async (opts: {
      usageFilePath?: string;
      receipt?: CopilotUsageReceipt;
    } = {}): Promise<{ readonly response: AgentResponse; readonly sawJsonl: boolean }> => {
      const cmd = this.buildCommand(request, model, opts.receipt?.path ?? opts.usageFilePath);
      const streamState = createCopilotStreamParser(model, this.structuredUsageOnly);

      const writableRoots = opts.receipt
        ? [...(request.filesystem?.writableRoots ?? [request.cwd]), opts.receipt.writableRoot]
        : request.filesystem?.writableRoots;

      // Read and reconcile the optional usage receipt inside finalize() so AgentRunner
      // receives accurate reconciled usage, model, costUsd, and wrapExec results.
      const wrappedParser: AgentStreamParser = {
        feed: (chunk, stream) => streamState.parser.feed(chunk, stream),
        finalize: async (exec) => {
          let receiptJson: string | undefined;
          if (opts.receipt) {
            receiptJson = await opts.receipt.read();
          } else if (opts.usageFilePath) {
            try {
              receiptJson = await readFile(opts.usageFilePath, 'utf-8');
            } catch {
              // Optional receipt absent
            } finally {
              await unlink(opts.usageFilePath).catch(() => undefined);
            }
          }
          if (receiptJson) {
            const parsedReceipt = parseCopilotUsageFile(receiptJson, model);
            if (parsedReceipt) {
              streamState.setUsageFileResult(parsedReceipt);
            }
          }
          return streamState.parser.finalize(exec);
        },
      };

      const { response } = await runtime.exec(
        {
          command: this.cliCommand,
          args: cmd.args,
          stdin: cmd.stdin,
          env,
          ...(writableRoots !== undefined ? { writableRoots } : {}),
          timeout,
        },
        wrappedParser,
      );
      return { sawJsonl: streamState.sawJsonl(), response };
    };

    const canUseReceipt =
      this.supportsUsageOutputFile
      && (!runtime.confined || process.platform === 'darwin' || process.platform === 'linux');

    const finish = (response: AgentResponse): AgentResponse => {
      if (!response.ok && response.error?.kind === 'auth') {
        this.cachedGhTokenPromise = undefined;
      }
      return response;
    };

    if (!canUseReceipt) {
      return finish((await runAttempt()).response);
    }

    const attempt = runtime.confined
      ? await withCopilotUsageReceipt((receipt) => runAttempt({ receipt }))
      : await runAttempt({ usageFilePath: join(tmpdir(), `cadre-copilot-usage-${randomUUID()}.json`) });

    if (isUnsupportedUsageFileFallback(attempt.response, attempt.sawJsonl)) {
      this.supportsUsageOutputFile = false;
      runtime.logger.warn('Copilot CLI does not support --usage-output-file; retrying without it');
      return finish((await runAttempt()).response);
    }
    return finish(attempt.response);
  }
}

export function copilot(options?: CopilotAdapterOptions): CopilotAdapter {
  return new CopilotAdapter(options);
}
