import { describe, it, expect, vi, beforeEach } from 'vitest';
import { CostEstimator, DEFAULT_MODEL_PRICING } from '../../src/core/cost-estimator.js';

describe('CostEstimator', () => {
  let estimator: CostEstimator;

  beforeEach(() => {
    estimator = new CostEstimator();
  });

  describe('estimate', () => {
    it('should estimate cost with default model', () => {
      const result = estimator.estimate(10000);
      expect(result.totalTokens).toBe(10000);
      expect(result.inputTokens).toBe(7500); // 75%
      expect(result.outputTokens).toBe(2500); // 25%
      expect(result.totalCost).toBeGreaterThan(0);
    });

    it('should estimate cost for specific model', () => {
      const result = estimator.estimate(10000, 'gpt-4o');
      expect(result.model).toBe('gpt-4o');
      // gpt-4o: input $0.005/1K, output $0.015/1K
      // 7500 input tokens = $0.0375
      // 2500 output tokens = $0.0375
      expect(result.inputCost).toBeCloseTo(0.0375, 4);
      expect(result.outputCost).toBeCloseTo(0.0375, 4);
      expect(result.totalCost).toBeCloseTo(0.075, 4);
    });

    it('should fall back to default for unknown model', () => {
      const result = estimator.estimate(1000, 'unknown-model');
      expect(result.totalCost).toBeGreaterThan(0);
    });
  });

  describe('estimateDetailed', () => {
    it('should compute cost with explicit input/output counts', () => {
      const result = estimator.estimateDetailed(8000, 2000, 'gpt-4o');
      expect(result.inputTokens).toBe(8000);
      expect(result.outputTokens).toBe(2000);
      expect(result.totalTokens).toBe(10000);
      // input: 8 * 0.005 = $0.04, output: 2 * 0.015 = $0.03
      expect(result.inputCost).toBeCloseTo(0.04, 4);
      expect(result.outputCost).toBeCloseTo(0.03, 4);
    });
  });

  describe('format', () => {
    it('should format estimate as readable string', () => {
      const estimate = estimator.estimate(10000, 'gpt-4o');
      const formatted = estimator.format(estimate);
      expect(formatted).toContain('$');
      expect(formatted).toContain('10,000 tokens');
    });
  });

  describe('estimate with TokenUsageInput', () => {
    it('should estimate directly from structured input/output usage', () => {
      const result = estimator.estimate({ input: 8000, output: 2000, model: 'gpt-4o' });
      expect(result.inputTokens).toBe(8000);
      expect(result.outputTokens).toBe(2000);
      expect(result.totalTokens).toBe(10000);
      expect(result.inputCost).toBeCloseTo(0.04, 4);
      expect(result.outputCost).toBeCloseTo(0.03, 4);
      expect(result.model).toBe('gpt-4o');
    });

    it('should apply cache discounts when cachedInput/cacheWriteInput are present', () => {
      const result = estimator.estimate({
        input: 10000,
        output: 2000,
        cachedInput: 5000,
        model: 'gpt-4o',
      });
      expect(result.cachedInputTokens).toBe(5000);
      expect(result.freshInputCost).toBeCloseTo(0.025, 6);
      expect(result.cachedInputCost).toBeCloseTo(0.0025, 6);
      expect(result.inputCost).toBeCloseTo(0.0275, 4);
    });
  });

  describe('cost overrides', () => {
    it('should use overridden costs when provided', () => {
      const custom = new CostEstimator({
        costOverrides: {
          'custom-model': { input: 0.01, output: 0.02 },
        },
      });

      const result = custom.estimate(1000, 'custom-model');
      // 750 input = 0.75 * 0.01 = $0.0075
      // 250 output = 0.25 * 0.02 = $0.005
      expect(result.inputCost).toBeCloseTo(0.0075, 4);
      expect(result.outputCost).toBeCloseTo(0.005, 4);
    });
  });

  describe('replaceable model table', () => {
    it('should replace built-in defaults when models config is provided', () => {
      const custom = new CostEstimator({
        models: {
          'my-model': { input: 0.001, output: 0.002 },
          'default': { input: 0.001, output: 0.002 },
        },
      });

      // Built-in gpt-4o should not be available
      const gptResult = custom.estimate(1000, 'gpt-4o');
      // Falls back to 'default' which is now our custom default
      expect(gptResult.inputCost).toBeCloseTo(0.75 * 0.001, 6);

      // Custom model should work
      const myResult = custom.estimate(1000, 'my-model');
      expect(myResult.inputCost).toBeCloseTo(0.75 * 0.001, 6);
      expect(myResult.outputCost).toBeCloseTo(0.25 * 0.002, 6);
    });

    it('should allow costOverrides on top of a custom models table', () => {
      const custom = new CostEstimator({
        models: {
          'base-model': { input: 0.001, output: 0.002 },
          'default': { input: 0.001, output: 0.002 },
        },
        costOverrides: {
          'override-model': { input: 0.01, output: 0.02 },
        },
      });

      const baseResult = custom.estimate(1000, 'base-model');
      expect(baseResult.inputCost).toBeCloseTo(0.75 * 0.001, 6);

      const overrideResult = custom.estimate(1000, 'override-model');
      expect(overrideResult.inputCost).toBeCloseTo(0.75 * 0.01, 6);
    });
  });

  describe('estimateWithCache', () => {
    it('should discount cached input tokens and report fresh/cached breakdown', () => {
      const result = estimator.estimateWithCache(10000, 2000, 5000, 'gpt-4o');
      expect(result.cachedInputTokens).toBe(5000);
      expect(result.cacheSavings).toBeGreaterThan(0);
      // Fresh: 5000 * 0.005/1K = 0.025
      // Cached: 5000 * 0.005/1K * 0.1 = 0.0025
      // Total input: 0.0275
      expect(result.freshInputCost).toBeCloseTo(0.025, 6);
      expect(result.cachedInputCost).toBeCloseTo(0.0025, 6);
      expect(result.inputCost).toBeCloseTo(0.0275, 4);
      expect(result.totalCost).toBeLessThan(
        estimator.estimateDetailed(10000, 2000, 'gpt-4o').totalCost,
      );
    });

    it('should clamp cachedInputTokens to inputTokens to prevent negative fresh input costs', () => {
      const result = estimator.estimateWithCache(1000, 500, 2000, 'gpt-4o');
      expect(result.cachedInputTokens).toBe(1000);
      expect(result.freshInputCost).toBe(0);
      expect(result.cachedInputCost).toBeGreaterThan(0);
      expect(result.inputCost).toBeGreaterThan(0);
    });

    it('should bill cacheWriteTokens at cacheWriteMultiplier without double-charging fresh input', () => {
      const est = new CostEstimator({
        pricingUnit: 'per-1m',
        cacheDiscount: 0.9,
        cacheWriteMultiplier: 1.25,
        models: { 'claude-sonnet-5': { input: 2.0, output: 10.0 } },
      });
      // Total input 1,000,000 = 500k cache read (0.1x = $0.10) + 300k cache write (1.25x = $0.75) + 200k fresh (1x = $0.40)
      const result = est.estimateWithCache(1_000_000, 100_000, 500_000, 'claude-sonnet-5', 300_000);
      expect(result.freshInputCost).toBeCloseTo(0.40, 6);
      expect(result.cachedInputCost).toBeCloseTo(0.10, 6);
      expect(result.cacheWriteInputTokens).toBe(300_000);
      expect(result.cacheWriteCost).toBeCloseTo(0.75, 6);
      expect(result.inputCost).toBeCloseTo(1.25, 6);
      expect(result.outputCost).toBeCloseTo(1.00, 6);
      expect(result.totalCost).toBeCloseTo(2.25, 6);
    });
  });

  describe('pricingUnit, fallback safety, and helpers', () => {
    it('should accept per-1m pricing without caller-side division', () => {
      const perM = new CostEstimator({
        pricingUnit: 'per-1m',
        defaultInputRatio: 0.8,
        cacheDiscount: 0.5,
        models: {
          'claude-sonnet-5.5': { input: 3.0, output: 15.0 },
        },
      });

      const cached = perM.estimateWithCache(1_000_000, 100_000, 400_000, 'claude-sonnet-5.5');
      // Fresh: 600K * $3/1M = $1.80, Cached: 400K * $1.50/1M = $0.60, Output: 100K * $15/1M = $1.50
      expect(cached.freshInputCost).toBeCloseTo(1.8, 6);
      expect(cached.cachedInputCost).toBeCloseTo(0.6, 6);
      expect(cached.outputCost).toBeCloseTo(1.5, 6);
      expect(cached.totalCost).toBeCloseTo(3.9, 6);
    });

    it('should safely fall back to built-in default when custom models omits "default"', () => {
      const onUnknownModel = vi.fn();
      const custom = new CostEstimator({
        models: { 'only-model': { input: 0.001, output: 0.002 } },
        onUnknownModel,
      });

      const r1 = custom.estimate(1000, 'missing-model');
      const r2 = custom.estimate(1000, 'missing-model');
      expect(r1.totalCost).toBeGreaterThan(0);
      expect(r2.totalCost).toBe(r1.totalCost);
      expect(onUnknownModel).toHaveBeenCalledTimes(1);
      expect(onUnknownModel).toHaveBeenCalledWith('missing-model');
    });

    it('should expose getSupportedModels and static formatCost', () => {
      expect(estimator.getSupportedModels()).toContain('gpt-4o');
      expect(estimator.getSupportedModels()).not.toContain('default');
      expect(CostEstimator.formatCost(1.23456)).toBe('$1.2346');
    });

    it('should include current Claude 4.x/5.x, GPT-5.x/6.x, and Gemini 3.x/4.x families in DEFAULT_MODEL_PRICING', () => {
      for (const model of [
        'claude-sonnet-4.6',
        'claude-sonnet-4-6',
        'claude-opus-4.6',
        'claude-opus-4-6',
        'claude-sonnet-5.5',
        'claude-sonnet-5-5',
        'claude-opus-5.5',
        'gpt-5',
        'gpt-5.3-codex',
        'gpt-6.2',
        'gemini-3-pro',
        'gemini-4-pro',
      ]) {
        expect(DEFAULT_MODEL_PRICING[model]).toBeDefined();
        expect(DEFAULT_MODEL_PRICING[model].input).toBeGreaterThan(0);
        expect(DEFAULT_MODEL_PRICING[model].output).toBeGreaterThan(0);
      }
    });

    it('estimates plain-text TokenUsageInput with input: 0, output: 0, total: N using defaultInputRatio', () => {
      const est = estimator.estimate({ input: 0, output: 0, total: 10_000, model: 'gpt-4o' });
      const numeric = estimator.estimate(10_000, 'gpt-4o');
      expect(est).toEqual(numeric);
      expect(est.totalCost).toBeGreaterThan(0);
    });
  });
});
