/**
 * Optional token cost estimator with prompt-cache discount awareness.
 *
 * @module agent/cost
 */

import type { TokenUsage } from './types.js';

export const DEFAULT_MODEL_PRICING: Readonly<Record<string, { readonly input: number; readonly output: number }>> = {
  'gpt-4o': { input: 0.005, output: 0.015 },
  'gpt-4o-mini': { input: 0.00015, output: 0.0006 },
  'gpt-5': { input: 0.00125, output: 0.01 },
  'gpt-5-mini': { input: 0.00025, output: 0.002 },
  'gpt-5.1': { input: 0.00125, output: 0.01 },
  'gpt-5.2': { input: 0.00175, output: 0.014 },
  'gpt-5.3-codex': { input: 0.00175, output: 0.014 },
  'gpt-5.4': { input: 0.0025, output: 0.015 },
  'claude-sonnet-4': { input: 0.003, output: 0.015 },
  'claude-sonnet-4.5': { input: 0.003, output: 0.015 },
  'claude-sonnet-4-5': { input: 0.003, output: 0.015 },
  'claude-sonnet-4.6': { input: 0.003, output: 0.015 },
  'claude-sonnet-4-6': { input: 0.003, output: 0.015 },
  'claude-opus-4': { input: 0.015, output: 0.075 },
  'claude-opus-4.5': { input: 0.005, output: 0.025 },
  'claude-opus-4-5': { input: 0.005, output: 0.025 },
  'claude-opus-4.6': { input: 0.005, output: 0.025 },
  'claude-opus-4-6': { input: 0.005, output: 0.025 },
  'claude-haiku-4.5': { input: 0.001, output: 0.005 },
  'claude-haiku-4-5': { input: 0.001, output: 0.005 },
  'gemini-3-pro': { input: 0.002, output: 0.012 },
  'gemini-3-flash': { input: 0.0005, output: 0.003 },
  'gemini-3.5-pro': { input: 0.002, output: 0.012 },
  'gemini-3.5-flash': { input: 0.0005, output: 0.003 },
  'default': { input: 0.003, output: 0.015 },
};

export type PricingUnit = 'per-1k' | 'per-1m';

export interface CostEstimatorConfig {
  readonly models?: Readonly<Record<string, { readonly input: number; readonly output: number }>>;
  readonly costOverrides?: Readonly<Record<string, { readonly input: number; readonly output: number }>>;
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

export class CostEstimator {
  private readonly costs: Record<string, { input: number; output: number }>;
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
        this.costs['default'] = { ...DEFAULT_MODEL_PRICING['default']! };
      }
    } else {
      this.costs = Object.fromEntries(
        Object.entries(DEFAULT_MODEL_PRICING).map(([k, v]) => [k, { ...v }]),
      );
    }
    this.cacheDiscount = config.cacheDiscount ?? 0.9;
    this.cacheWriteMultiplier = config.cacheWriteMultiplier ?? 1.0;
    this.onUnknownModel = config.onUnknownModel;
    if (config.costOverrides) {
      for (const [model, cost] of Object.entries(config.costOverrides)) {
        this.costs[model] = { input: cost.input * unitScale, output: cost.output * unitScale };
      }
    }
  }

  private resolvePricing(model?: string): { input: number; output: number } {
    if (!model || model === 'default') return this.costs['default']!;
    const found = this.costs[model];
    if (found) return found;
    if (this.onUnknownModel && !this.warnedModels.has(model)) {
      this.warnedModels.add(model);
      this.onUnknownModel(model);
    }
    return this.costs['default']!;
  }

  estimateUsage(usage: TokenUsage): CostEstimate {
    return this.estimate(
      usage.input,
      usage.output,
      usage.model,
      usage.cachedInput ?? 0,
      usage.cacheWriteInput ?? 0,
    );
  }

  estimate(
    inputTokens: number,
    outputTokens: number,
    model?: string,
    cachedInputTokens = 0,
    cacheWriteTokens = 0,
  ): CostEstimate {
    const cost = this.resolvePricing(model);
    const clampedCached = Math.max(0, Math.min(cachedInputTokens, inputTokens));
    const remaining = Math.max(0, inputTokens - clampedCached);
    const clampedWrite = Math.max(0, Math.min(cacheWriteTokens, remaining));
    const fresh = Math.max(0, remaining - clampedWrite);

    const freshCost = (fresh / 1000) * cost.input;
    const cachedCost = (clampedCached / 1000) * cost.input * (1 - this.cacheDiscount);
    const writeCost = (clampedWrite / 1000) * cost.input * this.cacheWriteMultiplier;
    const inputCost = freshCost + cachedCost + writeCost;
    const outputCost = (outputTokens / 1000) * cost.output;
    const fullInputCost = (inputTokens / 1000) * cost.input;
    const cacheSavings = clampedCached > 0 ? fullInputCost - inputCost : undefined;

    return {
      totalTokens: inputTokens + outputTokens,
      inputTokens,
      outputTokens,
      ...(clampedCached > 0 ? { cachedInputTokens: clampedCached } : {}),
      ...(clampedWrite > 0 ? { cacheWriteInputTokens: clampedWrite } : {}),
      inputCost,
      outputCost,
      ...(cacheSavings !== undefined ? { cacheSavings } : {}),
      totalCost: inputCost + outputCost,
      model: model ?? 'default',
    };
  }

  static formatUsd(cost: number): string {
    return `$${cost.toFixed(4)}`;
  }
}
