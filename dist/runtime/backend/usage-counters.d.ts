import type { TokenUsageDetail } from '../context/types.js';
export declare function isRecord(value: unknown): value is Record<string, unknown>;
export type Counts = NonNullable<TokenUsageDetail['byModel']>[string];
export interface Evidence extends Partial<Counts> {
    freshInput?: number;
    reasoning?: number;
    suspect?: boolean;
}
/** Claude and Copilot tokenDetails report fresh input; Copilot model metrics report inclusive input. */
export declare function readCounters(value: unknown, freshInput?: boolean): Evidence;
export declare function hasCounters(e: Evidence): boolean;
export declare function complete(e: Evidence): boolean;
/** Combine overlapping observations without counting any field twice. */
export declare function maximum(a: Evidence, b: Evidence): Evidence;
/** Sum only disjoint calls or models. */
export declare function accumulate(total: Evidence, part: Evidence): void;
/** Reconcile the aggregate fresh bucket with cache subsets reported only in per-model rows. */
export declare function readFreshAggregate(value: unknown, models: ReadonlyMap<string, Evidence>, observedFresh?: boolean): Evidence;
/** Cache read/write are disjoint subsets of inclusive input, even on malformed receipts. */
export declare function normalizedCounts(e: Evidence): Counts;
/** Only explicitly observed fresh tokens are disjoint from all reported cache reads/writes. */
export declare function includeCacheBounds(e: Evidence): void;
/**
 * Keep cumulative totals and disjoint model attribution separate. A missing model bucket
 * is never assigned to the selected model; do not emit a split that cannot be balanced.
 */
export declare function usageDetail(aggregate: Evidence, models: ReadonlyMap<string, Evidence>, model: string, modelsExhaustive: boolean, partial?: boolean): TokenUsageDetail | null;
//# sourceMappingURL=usage-counters.d.ts.map