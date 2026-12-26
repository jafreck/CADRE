/**
 * Internal token-usage counter extraction and multi-source reconciliation.
 *
 * @module agent/internal/usage
 */

import { isRecord } from '../../internal/guards.js';
import type { ModelTokenCounts, TokenUsage } from '../types.js';

export interface Evidence {
  input?: number;
  output?: number;
  cachedInput?: number;
  cacheWriteInput?: number;
  freshInput?: number;
  reasoning?: number;
  suspect?: boolean;
}

const FIELDS = ['input', 'freshInput', 'output', 'cachedInput', 'cacheWriteInput', 'reasoning'] as const;
const ALIASES = {
  freshInput: ['freshInput'],
  input: ['input', 'inputTokens', 'input_tokens', 'promptTokens', 'prompt_tokens', 'tokensIn', 'tokens_in'],
  output: ['output', 'outputTokens', 'output_tokens', 'completionTokens', 'completion_tokens', 'tokensOut', 'tokens_out'],
  cachedInput: [
    'cachedInput', 'cachedInputTokens', 'cached_input_tokens',
    'cacheReadTokens', 'cacheReadInputTokens', 'cache_read_tokens',
    'cache_read_input_tokens', 'cache_read', 'tokensCached', 'tokens_cached',
  ],
  cacheWriteInput: [
    'cacheWriteInput', 'cacheWriteTokens', 'cacheCreationInputTokens',
    'cache_write_tokens', 'cache_creation_input_tokens', 'cache_write',
  ],
  reasoning: ['reasoningTokens', 'reasoning_tokens', 'reasoning'],
};

function add(a: number, b: number, evidence: Evidence): number {
  if (a <= Number.MAX_SAFE_INTEGER - b) return a + b;
  evidence.suspect = true;
  return Number.MAX_SAFE_INTEGER;
}

export function readCounters(value: unknown, freshInput = false): Evidence {
  const result: Evidence = {};
  if (!isRecord(value)) return result;
  for (const field of FIELDS) {
    for (const key of ALIASES[field]) {
      if (!Object.hasOwn(value, key)) continue;
      const count = value[key];
      if (typeof count === 'number' && Number.isSafeInteger(count) && count >= 0) {
        result[field] = count;
        break;
      }
      result.suspect = true;
    }
  }
  if (freshInput && result.input !== undefined) {
    result.freshInput = result.input;
    result.input = add(result.input, result.cachedInput ?? 0, result);
    result.input = add(result.input, result.cacheWriteInput ?? 0, result);
  }
  return result;
}

export function hasCounters(e: Evidence): boolean {
  return FIELDS.some((field) => e[field] !== undefined);
}

export function complete(e: Evidence): boolean {
  return !e.suspect && e.input !== undefined && e.output !== undefined;
}

export function maximum(a: Evidence, b: Evidence): Evidence {
  const result: Evidence = { ...a };
  for (const key of FIELDS) {
    if (b[key] !== undefined) result[key] = Math.max(a[key] ?? 0, b[key]!);
  }
  if (b.suspect) result.suspect = true;
  return result;
}

export function accumulate(total: Evidence, part: Evidence): void {
  for (const key of FIELDS) {
    if (part[key] !== undefined) total[key] = add(total[key] ?? 0, part[key]!, total);
  }
  if (part.suspect) total.suspect = true;
}

export function readFreshAggregate(
  value: unknown,
  models: ReadonlyMap<string, Evidence>,
  observedFresh = false,
): Evidence {
  const raw = readCounters(value);
  if (raw.input !== undefined || raw.cachedInput !== undefined || raw.cacheWriteInput !== undefined) {
    const observed: Evidence = {};
    for (const row of models.values()) {
      accumulate(observed, {
        freshInput: observedFresh ? row.freshInput : undefined,
        cachedInput: row.cachedInput,
        cacheWriteInput: row.cacheWriteInput,
      });
    }
    if (raw.input === undefined) raw.suspect = true;
    raw.freshInput = raw.input ?? observed.freshInput;
    raw.input = add(raw.freshInput ?? 0, raw.cachedInput ?? observed.cachedInput ?? 0, raw);
    raw.input = add(raw.input, raw.cacheWriteInput ?? observed.cacheWriteInput ?? 0, raw);
    if (observed.suspect) raw.suspect = true;
  }
  return raw;
}

export function normalizedCounts(e: Evidence): ModelTokenCounts {
  const read = e.cachedInput ?? 0;
  const write = e.cacheWriteInput ?? 0;
  const input = e.input ?? add(read, write, e);
  if (read > input || write > input - read) e.suspect = true;
  const cachedInput = Math.min(input, read);
  const cacheWriteInput = Math.min(input - cachedInput, write);
  return {
    input,
    output: e.output ?? 0,
    ...(cachedInput > 0 ? { cachedInput } : {}),
    ...(cacheWriteInput > 0 ? { cacheWriteInput } : {}),
  };
}

export function includeCacheBounds(e: Evidence): void {
  const cached = add(e.cachedInput ?? 0, e.cacheWriteInput ?? 0, e);
  e.input = Math.max(e.input ?? 0, add(e.freshInput ?? 0, cached, e));
}

export function buildTokenUsage(
  aggregate: Evidence,
  models: ReadonlyMap<string, Evidence>,
  model: string,
  modelsExhaustive: boolean,
  partial = false,
): TokenUsage | null {
  const rows = new Map<string, ModelTokenCounts>();
  const sum: Evidence = {};
  let allModelsComplete = modelsExhaustive && models.size > 0;
  for (const [name, evidence] of models) {
    if (hasCounters(evidence)) {
      const row = normalizedCounts(evidence);
      rows.set(name, row);
      accumulate(sum, { ...row, freshInput: evidence.freshInput, reasoning: evidence.reasoning });
    }
    allModelsComplete &&= complete(evidence);
  }
  if (!hasCounters(aggregate) && rows.size === 0) return null;

  const combined = maximum(sum, aggregate);
  if (aggregate.input === undefined || combined.freshInput !== undefined) {
    includeCacheBounds(combined);
  }
  const total = normalizedCounts(combined);
  const belowModelBounds = FIELDS.some(
    (field) => aggregate[field] !== undefined && aggregate[field]! < (combined[field] ?? 0),
  );
  const unexplainedTotals = FIELDS.some(
    (field) => aggregate[field] !== undefined && aggregate[field]! > (sum[field] ?? 0),
  );
  const status: 'complete' | 'partial' = !partial && !combined.suspect && !belowModelBounds
    && (complete(aggregate) || (allModelsComplete && !unexplainedTotals))
    ? 'complete'
    : 'partial';
  const residualInput = total.input - (sum.input ?? 0);
  const residualOutput = total.output - (sum.output ?? 0);
  const residualRead = (total.cachedInput ?? 0) - (sum.cachedInput ?? 0);
  const residualWrite = (total.cacheWriteInput ?? 0) - (sum.cacheWriteInput ?? 0);
  const balances = !sum.suspect && residualOutput >= 0 && residualRead >= 0 && residualWrite >= 0
    && residualInput - residualRead >= residualWrite;
  if (balances && rows.size && (residualInput || residualOutput)) {
    const unknown: Evidence = { ...rows.get('unknown') };
    accumulate(unknown, {
      input: residualInput,
      output: residualOutput,
      cachedInput: residualRead,
      cacheWriteInput: residualWrite,
    });
    rows.set('unknown', normalizedCounts(unknown));
  }
  return {
    ...total,
    model,
    status,
    ...(combined.freshInput !== undefined
      && combined.freshInput <= total.input - (total.cachedInput ?? 0) - (total.cacheWriteInput ?? 0)
      ? { freshInput: combined.freshInput }
      : {}),
    ...(combined.reasoning ? { reasoning: combined.reasoning } : {}),
    ...(balances && (rows.size > 1 || (rows.size && !rows.has('unknown')))
      ? { byModel: Object.fromEntries(rows) }
      : {}),
  };
}

export function reconcileTokenUsage(
  primary: TokenUsage | null | undefined,
  secondary: TokenUsage | null | undefined,
): TokenUsage | null {
  const sources = [primary, secondary].filter((s): s is TokenUsage => s != null);
  const measured = sources.filter((s) => s.status !== 'estimated');
  const evidence = (measured.length ? measured : sources)
    .map((source) => ({ source, counts: readCounters(source) }))
    .filter(({ counts }) => hasCounters(counts));
  if (!evidence.length) return null;
  const preferred = evidence.find(({ source, counts }) => source.status === 'complete' && complete(counts))
    ?? evidence[0]!;
  const aggregate = evidence.reduce((total, { counts }) => {
    const safe = normalizedCounts(counts);
    return maximum(total, {
      ...counts,
      ...safe,
      cachedInput: safe.cachedInput,
      cacheWriteInput: safe.cacheWriteInput,
    });
  }, {} as Evidence);
  includeCacheBounds(aggregate);

  const models = new Map<string, Evidence>();
  const compatible = (a: Evidence, b: Evidence): boolean =>
    a.input === b.input
    && a.output === b.output
    && (a.freshInput === undefined || a.freshInput >= (b.freshInput ?? 0))
    && (a.reasoning === undefined || a.reasoning >= (b.reasoning ?? 0))
    && (a.cachedInput === undefined || a.cachedInput >= (b.cachedInput ?? 0))
    && (a.cacheWriteInput === undefined || a.cacheWriteInput >= (b.cacheWriteInput ?? 0));

  for (const { source } of evidence) {
    for (const [model, row] of Object.entries(source.byModel ?? {})) {
      if (model === 'unknown') continue;
      const observed = readCounters(row);
      const safe = normalizedCounts(observed);
      const merged = maximum(models.get(model) ?? {}, { ...safe, suspect: observed.suspect });
      includeCacheBounds(merged);
      models.set(model, merged);
    }
  }
  const result = buildTokenUsage(aggregate, models, preferred.source.model, false);
  if (!result) return null;
  const completeSources = evidence.filter(({ source }) => source.status === 'complete');
  const status = !measured.length
    ? 'estimated'
    : (result.status !== 'complete' || !completeSources.length
      || !completeSources.every(({ counts }) => complete(counts) && compatible(counts, result)))
      ? 'partial'
      : 'complete';
  return { ...result, status };
}
