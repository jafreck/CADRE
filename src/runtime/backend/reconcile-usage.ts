import type { TokenUsageDetail } from '../context/types.js';
import { complete, hasCounters, includeCacheBounds, maximum, normalizedCounts, readCounters, usageDetail, type Evidence } from './usage-counters.js';

/**
 * Reconcile overlapping observations of the same invocation, never successive invocations.
 * A complete source wins only if it covers every measured lower bound.
 */
export function reconcileTokenUsage(
  primary: TokenUsageDetail | null | undefined,
  secondary: TokenUsageDetail | null | undefined,
): TokenUsageDetail | null {
  const sources = [primary, secondary].filter((s): s is TokenUsageDetail => s != null);
  const measured = sources.filter(s => s.status !== 'estimated');
  const evidence = (measured.length ? measured : sources)
    .map(source => ({ source, counts: readCounters(source) }))
    .filter(({ counts }) => hasCounters(counts));
  if (!evidence.length) return null;
  const preferred = evidence.find(({ source, counts }) => source.status === 'complete' && complete(counts)) ?? evidence[0];
  const aggregate = evidence.reduce((total, { counts }) => {
    const safe = normalizedCounts(counts);
    return maximum(total, { ...counts, ...safe, cachedInput: safe.cachedInput, cacheWriteInput: safe.cacheWriteInput });
  }, {} as Evidence);
  includeCacheBounds(aggregate);
  const models = new Map<string, Evidence>();
  const compatible = (a: Evidence, b: Evidence): boolean =>
    a.input === b.input && a.output === b.output &&
    (a.freshInput === undefined || a.freshInput >= (b.freshInput ?? 0)) &&
    (a.reasoning === undefined || a.reasoning >= (b.reasoning ?? 0)) &&
    (a.cachedInput === undefined || a.cachedInput >= (b.cachedInput ?? 0)) &&
    (a.cacheWriteInput === undefined || a.cacheWriteInput >= (b.cacheWriteInput ?? 0));

  // Named models are disjoint; an exact-looking partition cannot erase direct
  // observations of another model. The residual "unknown" is not a distinct model.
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
  const result = usageDetail(aggregate, models, preferred.source.model, false);
  if (!result) return null;
  // Maxima from two partial reports remain partial. A contradicted complete report
  // is not proof of completeness, even if a different report claims completion.
  const completeSources = evidence.filter(({ source }) => source.status === 'complete');
  if (result.status !== 'complete' || !completeSources.length ||
    !completeSources.every(({ counts }) => complete(counts) && compatible(counts, result))) result.status = 'partial';
  if (!measured.length) result.status = 'estimated';
  return result;
}
