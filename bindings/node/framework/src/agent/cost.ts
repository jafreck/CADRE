import { native, type NativeCostEstimator } from '@cadre-dev/native';
import { rethrowAgentError } from './errors.js';
import type { TokenUsage } from './types.js';

export interface ModelPricing {
  readonly input: number;
  readonly output: number;
}

export type PricingUnit = 'per-1k' | 'per-1m';

export interface CostEstimatorConfig {
  readonly models?: Readonly<Record<string, ModelPricing>>;
  readonly costOverrides?: Readonly<Record<string, ModelPricing>>;
  readonly pricingUnit?: PricingUnit;
  readonly cacheDiscount?: number;
  readonly cacheWriteMultiplier?: number;
  readonly onUnknownModel?: (model: string) => void;
}

export interface CostEstimate {
  readonly totalTokens: number;
  readonly inputTokens: number;
  readonly outputTokens: number;
  readonly cachedInputTokens?: number;
  readonly cacheWriteInputTokens?: number;
  readonly inputCost: number;
  readonly outputCost: number;
  readonly cacheSavings?: number;
  readonly totalCost: number;
  readonly model: string;
}

/** Canonical built-in model pricing table (USD per 1,000 tokens) from Rust `cadre-agent`. */
export const DEFAULT_MODEL_PRICING: Readonly<Record<string, ModelPricing>> = Object.freeze(
  native.defaultModelPricingNative(),
);

const NATIVE_COST_MAP = new WeakMap<CostEstimator, NativeCostEstimator>();

/** @internal Extract underlying `NativeCostEstimator` for `AgentRunner`. */
export function getNativeCostEstimator(
  estimator?: CostEstimator,
): NativeCostEstimator | undefined {
  return estimator ? NATIVE_COST_MAP.get(estimator) : undefined;
}

/**
 * Prompt-cache-aware token cost estimator backed by Rust `cadre-agent::CostEstimator`.
 */
export class CostEstimator {
  readonly #native: NativeCostEstimator;
  readonly #knownModels: Set<string>;
  readonly #warnedModels = new Set<string>();
  readonly #onUnknownModel?: (model: string) => void;

  constructor(config: CostEstimatorConfig = {}) {
    const wire: Record<string, unknown> = {
      ...(config.models ? { models: config.models } : {}),
      ...(config.costOverrides ? { costOverrides: config.costOverrides } : {}),
      ...(config.pricingUnit ? { pricingUnit: config.pricingUnit } : {}),
      ...(config.cacheDiscount !== undefined ? { cacheDiscount: config.cacheDiscount } : {}),
      ...(config.cacheWriteMultiplier !== undefined
        ? { cacheWriteMultiplier: config.cacheWriteMultiplier }
        : {}),
    };
    try {
      this.#native = new native.NativeCostEstimator(wire);
    } catch (err) {
      rethrowAgentError(err);
    }
    NATIVE_COST_MAP.set(this, this.#native);

    const baseKeys = config.models ? Object.keys(config.models) : Object.keys(DEFAULT_MODEL_PRICING);
    this.#knownModels = new Set([
      ...baseKeys,
      ...Object.keys(config.costOverrides ?? {}),
      'default',
    ]);
    this.#onUnknownModel = config.onUnknownModel;
  }

  #maybeWarnUnknown(model?: string): void {
    if (!model || !this.#onUnknownModel) return;
    if (this.#knownModels.has(model) || this.#warnedModels.has(model)) return;
    this.#warnedModels.add(model);
    this.#onUnknownModel(model);
  }

  estimateUsage(usage: TokenUsage): CostEstimate {
    this.#maybeWarnUnknown(usage.model);
    if (usage.byModel) {
      for (const m of Object.keys(usage.byModel)) {
        this.#maybeWarnUnknown(m);
      }
    }
    try {
      return this.#native.estimateUsage(usage as unknown as Record<string, unknown>) as unknown as CostEstimate;
    } catch (err) {
      rethrowAgentError(err);
    }
  }

  estimate(
    inputTokens: number,
    outputTokens: number,
    model?: string,
    cachedInputTokens = 0,
    cacheWriteTokens = 0,
  ): CostEstimate {
    this.#maybeWarnUnknown(model);
    try {
      return this.#native.estimate(
        inputTokens,
        outputTokens,
        model ?? null,
        cachedInputTokens,
        cacheWriteTokens,
      ) as unknown as CostEstimate;
    } catch (err) {
      rethrowAgentError(err);
    }
  }

  static formatUsd(cost: number): string {
    return native.NativeCostEstimator.formatUsd(cost);
  }
}
