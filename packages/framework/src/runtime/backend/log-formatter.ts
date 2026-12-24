import type {
  AgentOutputEventFormatter,
  AgentOutputFormatContext,
} from './contract.js';
import { isRecord } from './cli-runner.js';

export function createAgentOutputFormatContext(): AgentOutputFormatContext {
  return {
    toolCallNameById: new Map(),
    messageSegmentsById: new Map(),
    segments: [],
    state: new Map(),
  };
}

export function summarizeToolArgs(args: unknown): string {
  if (!isRecord(args)) return '';
  for (const key of ['path', 'file_path', 'filePath', 'command', 'pattern', 'description', 'query', 'url']) {
    const val = args[key];
    if (typeof val === 'string' && val.length > 0) {
      const normalized = val.replace(/\s+/g, ' ').trim();
      if (normalized.length > 0) {
        return normalized.length > 100 ? `${normalized.slice(0, 99)}…` : normalized;
      }
    }
  }
  return '';
}

export function extractErrorMessage(value: unknown): string | undefined {
  if (typeof value === 'string' && value.length > 0) return value;
  if (isRecord(value) && typeof value['message'] === 'string' && value['message'].length > 0) {
    return value['message'];
  }
  return undefined;
}

/**
 * Dispatch a parsed JSON stdout event through the provided backend formatters,
 * falling back to generic `error` / `result` extraction when no backend claimed it.
 */
export function formatAgentOutputEvent(
  parsed: Record<string, unknown>,
  rawLine: string,
  context: AgentOutputFormatContext,
  formatters: readonly AgentOutputEventFormatter[],
): void {
  for (const format of formatters) {
    if (format(parsed, rawLine, context)) return;
  }

  if (parsed['type'] === 'error') {
    const data = isRecord(parsed['data']) ? parsed['data'] : parsed;
    const msg =
      extractErrorMessage(data['message']) ??
      extractErrorMessage(parsed['message']) ??
      extractErrorMessage(data['error']) ??
      extractErrorMessage(parsed['error']) ??
      rawLine;
    context.segments.push({ kind: 'line', text: `[error] ${msg}` });
    return;
  }

  if (typeof parsed['result'] === 'string' && parsed['result'].trim()) {
    context.segments.push({ kind: 'line', text: parsed['result'] });
  }
}
