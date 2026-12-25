/**
 * Default cost per 1K tokens for common models (USD per 1,000 tokens).
 */
export const DEFAULT_MODEL_PRICING: Readonly<Record<string, { input: number; output: number }>> = {
  // OpenAI GPT-4o / GPT-5.x / GPT-6.x
  'gpt-4o': { input: 0.005, output: 0.015 },
  'gpt-4o-mini': { input: 0.00015, output: 0.0006 },
  'gpt-5': { input: 0.00125, output: 0.01 },
  'gpt-5-mini': { input: 0.00025, output: 0.002 },
  'gpt-5.1': { input: 0.00125, output: 0.01 },
  'gpt-5.2': { input: 0.00175, output: 0.014 },
  'gpt-5.3-codex': { input: 0.00175, output: 0.014 },
  'gpt-5.4': { input: 0.0025, output: 0.015 },
  'gpt-6': { input: 0.0025, output: 0.015 },
  'gpt-6.1': { input: 0.0025, output: 0.015 },
  'gpt-6.2': { input: 0.0025, output: 0.015 },

  // Anthropic Claude 4.x (dot & dash notation)
  'claude-sonnet-4': { input: 0.003, output: 0.015 },
  'claude-sonnet-4-20250514': { input: 0.003, output: 0.015 },
  'claude-sonnet-4.5': { input: 0.003, output: 0.015 },
  'claude-sonnet-4-5': { input: 0.003, output: 0.015 },
  'claude-sonnet-4.6': { input: 0.003, output: 0.015 },
  'claude-sonnet-4-6': { input: 0.003, output: 0.015 },
  'claude-opus-4': { input: 0.015, output: 0.075 },
  'claude-opus-4-20250514': { input: 0.015, output: 0.075 },
  'claude-opus-4.5': { input: 0.005, output: 0.025 },
  'claude-opus-4-5': { input: 0.005, output: 0.025 },
  'claude-opus-4.6': { input: 0.005, output: 0.025 },
  'claude-opus-4-6': { input: 0.005, output: 0.025 },
  'claude-haiku-4.5': { input: 0.001, output: 0.005 },
  'claude-haiku-4-5': { input: 0.001, output: 0.005 },

  // Anthropic Claude 5.x (dot & dash notation)
  'claude-sonnet-5': { input: 0.003, output: 0.015 },
  'claude-sonnet-5.5': { input: 0.003, output: 0.015 },
  'claude-sonnet-5-5': { input: 0.003, output: 0.015 },
  'claude-opus-5': { input: 0.015, output: 0.075 },
  'claude-opus-5.5': { input: 0.015, output: 0.075 },
  'claude-opus-5-5': { input: 0.015, output: 0.075 },
  'claude-haiku-5': { input: 0.001, output: 0.005 },
  'claude-haiku-5.5': { input: 0.001, output: 0.005 },
  'claude-haiku-5-5': { input: 0.001, output: 0.005 },

  // Google Gemini 3.x / 4.x
  'gemini-3-pro': { input: 0.002, output: 0.012 },
  'gemini-3-flash': { input: 0.0005, output: 0.003 },
  'gemini-3.5-pro': { input: 0.002, output: 0.012 },
  'gemini-3.5-flash': { input: 0.0005, output: 0.003 },
  'gemini-4-pro': { input: 0.002, output: 0.012 },
  'gemini-4-flash': { input: 0.0005, output: 0.003 },

  'default': { input: 0.003, output: 0.015 },
};

/** Cache hits are discounted by 90% for both Claude and GPT-4o. */
const DEFAULT_CACHE_DISCOUNT = 0.9;

export type PricingUnit = 'per-1k' | 'per-1m';

export interface CostEstimatorConfig {
  /**
   * Complete model pricing table. When provided, replaces the built-in
   * defaults entirely (caller owns the full table).
   * Should include a 'default' entry as fallback (if omitted, built-in default is used).
   */
  models?: Record<string, { input: number; output: number }>;
  /** Merge-style overrides applied on top of the base table (built-in or `models`). */
  costOverrides?: Record<string, { input: number; output: number }>;
  /** Unit of prices in `models` and `costOverrides`. Defaults to `'per-1k'`. */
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

/** Structured token usage accepted directly by {@link CostEstimator.estimate}. */
export interface TokenUsageInput {
  readonly input: number;
  readonly output: number;
  /** Optional total token count used when `input` and `output` are both 0 (e.g. plain-text estimated usage). */
  readonly total?: number;
  readonly cachedInput?: number;
  readonly cacheWriteInput?: number;
  readonly model?: string;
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

export class CostEstimator {
  private readonly costs: Record<string, { input: number; output: number }>;
  private readonly inputRatio: number;
  private readonly cacheDiscount: number;
  private readonly cacheWriteMultiplier: number;
  private readonly onUnknownModel?: (model: string) => void;
  private readonly warnedModels = new Set<string>();

  constructor(config: CostEstimatorConfig = {}) {
    const unitScale = config.pricingUnit === 'per-1m' ? 1 / 1000 : 1;

    if (config.models) {
      this.costs = {};
      for (const [model, pricing] of Object.entries(config.models)) {
        this.costs[model] = { input: pricing.input * unitScale, output: pricing.output * unitScale };
      }
      if (!this.costs['default']) {
        this.costs['default'] = { ...DEFAULT_MODEL_PRICING['default'] };
      }
    } else {
      this.costs = { ...DEFAULT_MODEL_PRICING };
    }

    this.inputRatio = config.defaultInputRatio ?? 0.75;
    this.cacheDiscount = config.cacheDiscount ?? DEFAULT_CACHE_DISCOUNT;
    this.cacheWriteMultiplier = config.cacheWriteMultiplier ?? 1.0;
    this.onUnknownModel = config.onUnknownModel;

    if (config.costOverrides) {
      for (const [model, cost] of Object.entries(config.costOverrides)) {
        this.costs[model] = { input: cost.input * unitScale, output: cost.output * unitScale };
      }
    }
  }

  private resolvePricing(model?: string): { input: number; output: number } {
    if (!model || model === 'default') {
      return this.costs['default'];
    }
    const found = this.costs[model];
    if (found) {
      return found;
    }
    if (this.onUnknownModel && !this.warnedModels.has(model)) {
      this.warnedModels.add(model);
      this.onUnknownModel(model);
    }
    return this.costs['default'];
  }

  /**
   * Estimate cost from either a total token count (split via `defaultInputRatio`)
   * or a structured {@link TokenUsageInput} (e.g. `AgentResult.tokenUsage`).
   */
  estimate(usage: number | TokenUsageInput, model?: string): CostEstimate {
    if (typeof usage === 'number') {
      const cost = this.resolvePricing(model);
      const inputTokens = Math.round(usage * this.inputRatio);
      const outputTokens = usage - inputTokens;
      const inputCost = (inputTokens / 1000) * cost.input;
      const outputCost = (outputTokens / 1000) * cost.output;

      return {
        totalTokens: usage,
        inputTokens,
        outputTokens,
        inputCost,
        outputCost,
        totalCost: inputCost + outputCost,
        model: model ?? 'default',
      };
    }

    const effectiveModel = model ?? usage.model;
    if (
      usage.input === 0 &&
      usage.output === 0 &&
      usage.total !== undefined &&
      usage.total > 0 &&
      usage.cachedInput === undefined &&
      usage.cacheWriteInput === undefined
    ) {
      return this.estimate(usage.total, effectiveModel);
    }
    if (usage.cachedInput !== undefined || usage.cacheWriteInput !== undefined) {
      return this.estimateWithCache(
        usage.input,
        usage.output,
        usage.cachedInput ?? 0,
        effectiveModel,
        usage.cacheWriteInput ?? 0,
      );
    }
    return this.estimateDetailed(usage.input, usage.output, effectiveModel);
  }

  estimateDetailed(
    inputTokens: number,
    outputTokens: number,
    model?: string,
  ): CostEstimate {
    const cost = this.resolvePricing(model);
    const inputCost = (inputTokens / 1000) * cost.input;
    const outputCost = (outputTokens / 1000) * cost.output;

    return {
      totalTokens: inputTokens + outputTokens,
      inputTokens,
      outputTokens,
      inputCost,
      outputCost,
      totalCost: inputCost + outputCost,
      model: model ?? 'default',
    };
  }

  /**
   * Estimate cost with cached input (and optional cache-write) token awareness.
   * `inputTokens` represents total input tokens (`fresh + cacheRead + cacheWrite`).
   * Cached read tokens are discounted by `cacheDiscount` (default 90% off);
   * cache-write tokens are billed at `cacheWriteMultiplier` (default 1.0x).
   */
  estimateWithCache(
    inputTokens: number,
    outputTokens: number,
    cachedInputTokens: number,
    model?: string,
    cacheWriteTokens = 0,
  ): CostEstimate {
    const cost = this.resolvePricing(model);
    const clampedCached = Math.max(0, Math.min(cachedInputTokens, inputTokens));
    const remainingAfterRead = Math.max(0, inputTokens - clampedCached);
    const clampedCacheWrite = Math.max(0, Math.min(cacheWriteTokens, remainingAfterRead));
    const freshInputTokens = Math.max(0, remainingAfterRead - clampedCacheWrite);

    const freshInputCost = (freshInputTokens / 1000) * cost.input;
    const cachedInputCost = (clampedCached / 1000) * cost.input * (1 - this.cacheDiscount);
    const cacheWriteCost = (clampedCacheWrite / 1000) * cost.input * this.cacheWriteMultiplier;
    const inputCost = freshInputCost + cachedInputCost + cacheWriteCost;
    const outputCost = (outputTokens / 1000) * cost.output;
    const fullPriceInputCost = (inputTokens / 1000) * cost.input;
    const cacheSavings = fullPriceInputCost - inputCost;

    return {
      totalTokens: inputTokens + outputTokens,
      inputTokens,
      outputTokens,
      cachedInputTokens: clampedCached,
      ...(clampedCacheWrite > 0 ? { cacheWriteInputTokens: clampedCacheWrite, cacheWriteCost } : {}),
      freshInputCost,
      cachedInputCost,
      inputCost,
      outputCost,
      cacheSavings,
      totalCost: inputCost + outputCost,
      model: model ?? 'default',
    };
  }

  /** Return all model identifiers with configured pricing (excluding `'default'`). */
  getSupportedModels(): string[] {
    return Object.keys(this.costs).filter((k) => k !== 'default');
  }

  format(estimate: CostEstimate): string {
    return `${CostEstimator.formatCost(estimate.totalCost)} (${estimate.totalTokens.toLocaleString()} tokens)`;
  }

  /** Format a numeric USD cost value to four decimal places. */
  static formatCost(cost: number): string {
    return `$${cost.toFixed(4)}`;
  }
}
