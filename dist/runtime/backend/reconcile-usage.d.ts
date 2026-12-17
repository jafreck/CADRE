import type { TokenUsageDetail } from '../context/types.js';
/**
 * Reconcile overlapping observations of the same invocation, never successive invocations.
 * A complete source wins only if it covers every measured lower bound.
 */
export declare function reconcileTokenUsage(primary: TokenUsageDetail | null | undefined, secondary: TokenUsageDetail | null | undefined): TokenUsageDetail | null;
//# sourceMappingURL=reconcile-usage.d.ts.map