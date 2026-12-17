/**
 * Default cost per 1K tokens for common models (USD per 1,000 tokens).
 */
export declare const DEFAULT_MODEL_PRICING: Readonly<Record<string, {
    input: number;
    output: number;
}>>;
export type PricingUnit = 'per-1k' | 'per-1m';
export interface CostEstimatorConfig {
    /**
     * Complete model pricing table. When provided, replaces the built-in
     * defaults entirely (caller owns the full table).
     * Should include a 'default' entry as fallback (if omitted, built-in default is used).
     */
    models?: Record<string, {
        input: number;
        output: number;
    }>;
    /** Merge-style overrides applied on top of the base table (built-in or `models`). */
    costOverrides?: Record<string, {
        input: number;
        output: number;
    }>;
    /** Unit of prices in `models` and `costOverrides`. Defaults to `'per-1k'` for backward compatibility. */
    pricingUnit?: PricingUnit;
    /** Default input/output token split ratio when only total tokens are known. Defaults to 0.75. */
    defaultInputRatio?: number;
    /** Discount multiplier for cached input tokens (0-1). Defaults to 0.9 (90% off). */
    cacheDiscount?: number;
    /** Multiplier for cache-write input tokens relative to base input price. Defaults to 1.0 (base input rate). */
    cacheWriteMultiplier?: number;
    /** Optional callback invoked once per unknown model identifier that falls back to default pricing. */
    onUnknownModel?: (model: string) => void;
}
export interface CostEstimate {
    totalTokens: number;
    inputTokens: number;
    outputTokens: number;
    cachedInputTokens?: number;
    /** Input tokens written to prompt cache (subset of `inputTokens`). */
    cacheWriteInputTokens?: number;
    /** Cost of non-cached (fresh) input tokens when cached tokens are evaluated. */
    freshInputCost?: number;
    /** Cost of cached input tokens after discount when cached tokens are evaluated. */
    cachedInputCost?: number;
    /** Cost of cache-write input tokens when cache-write tokens are evaluated. */
    cacheWriteCost?: number;
    inputCost: number;
    outputCost: number;
    cacheSavings?: number;
    totalCost: number;
    model: string;
}
export declare class CostEstimator {
    private readonly costs;
    private readonly inputRatio;
    private readonly cacheDiscount;
    private readonly cacheWriteMultiplier;
    private readonly onUnknownModel?;
    private readonly warnedModels;
    constructor(config?: CostEstimatorConfig);
    private resolvePricing;
    estimate(totalTokens: number, model?: string): CostEstimate;
    estimateDetailed(inputTokens: number, outputTokens: number, model?: string): CostEstimate;
    /**
     * Estimate cost with cached input (and optional cache-write) token awareness.
     * `inputTokens` represents total input tokens (`fresh + cacheRead + cacheWrite`).
     * Cached read tokens are discounted by `cacheDiscount` (default 90% off);
     * cache-write tokens are billed at `cacheWriteMultiplier` (default 1.0x).
     */
    estimateWithCache(inputTokens: number, outputTokens: number, cachedInputTokens: number, model?: string, cacheWriteTokens?: number): CostEstimate;
    /** Project cost for an expected total token count and model before invocation. */
    projectCost(totalTokens: number, model?: string): CostEstimate;
    /** Return all model identifiers with configured pricing (excluding `'default'`). */
    getSupportedModels(): string[];
    estimateIssueTokens(historicalAvgTokens?: number): number;
    format(estimate: CostEstimate): string;
    /** Format a numeric USD cost value to four decimal places. */
    static formatCost(cost: number): string;
}
//# sourceMappingURL=cost-estimator.d.ts.map