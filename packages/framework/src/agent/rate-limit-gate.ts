/**
 * Shared or per-adapter backoff pause coordinator for rate limits and transport storms.
 *
 * @module agent/rate-limit-gate
 */

import { abortableSleep } from '../internal/async.js';
import type { LoggerLike } from './types.js';

export interface RateLimitGateOptions {
  readonly baseDelayMs?: number;
  readonly maxDelayMs?: number;
  readonly backoffMultiplier?: number;
  readonly transportStormThreshold?: number;
  readonly logger?: LoggerLike;
  readonly now?: () => number;
  readonly sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
}

export interface RateLimitGateState {
  readonly paused: boolean;
  readonly remainingPauseMs: number;
  readonly consecutiveRateLimits: number;
  readonly consecutiveTransportFailures: number;
}

function defaultAbortableSleep(ms: number, signal?: AbortSignal): Promise<void> {
  return abortableSleep(ms, signal, 'RateLimitGate wait aborted');
}

export class RateLimitGate {
  private readonly baseDelayMs: number;
  private readonly maxDelayMs: number;
  private readonly backoffMultiplier: number;
  private readonly transportStormThreshold: number;
  private readonly logger?: LoggerLike;
  private readonly now: () => number;
  private readonly sleep: (ms: number, signal?: AbortSignal) => Promise<void>;

  private pausedUntil = 0;
  private consecutiveRateLimits = 0;
  private consecutiveTransportFailures = 0;

  constructor(options: RateLimitGateOptions = {}) {
    this.baseDelayMs = options.baseDelayMs ?? 5_000;
    this.maxDelayMs = options.maxDelayMs ?? 120_000;
    this.backoffMultiplier = options.backoffMultiplier ?? 2;
    this.transportStormThreshold = options.transportStormThreshold ?? 3;
    this.logger = options.logger;
    this.now = options.now ?? (() => Date.now());
    this.sleep = options.sleep ?? defaultAbortableSleep;

    if (!Number.isFinite(this.baseDelayMs) || this.baseDelayMs < 0) {
      throw new RangeError(`baseDelayMs must be a finite non-negative number (received ${this.baseDelayMs})`);
    }
    if (!Number.isFinite(this.maxDelayMs) || this.maxDelayMs < 0) {
      throw new RangeError(`maxDelayMs must be a finite non-negative number (received ${this.maxDelayMs})`);
    }
    if (!Number.isFinite(this.backoffMultiplier) || this.backoffMultiplier < 1) {
      throw new RangeError(`backoffMultiplier must be a finite number >= 1 (received ${this.backoffMultiplier})`);
    }
    if (!Number.isInteger(this.transportStormThreshold) || this.transportStormThreshold < 1) {
      throw new RangeError(
        `transportStormThreshold must be an integer >= 1 (received ${this.transportStormThreshold})`,
      );
    }
  }

  async waitIfPaused(signal?: AbortSignal): Promise<number> {
    let totalWaited = 0;
    while (true) {
      if (signal?.aborted) {
        throw signal.reason ?? new Error('RateLimitGate wait aborted');
      }
      const remaining = this.pausedUntil - this.now();
      if (remaining <= 0) return totalWaited;
      await this.sleep(remaining, signal);
      totalWaited += remaining;
    }
  }

  recordRateLimit(retryAfterMs?: number): number {
    this.consecutiveRateLimits += 1;
    const delayMs = this.computeDelay(this.consecutiveRateLimits - 1, retryAfterMs);
    this.extendPause(delayMs, 'rate-limit');
    return delayMs;
  }

  recordTransportFailure(retryAfterMs?: number): number {
    this.consecutiveTransportFailures += 1;
    const hasExplicitHint = retryAfterMs !== undefined && Number.isFinite(retryAfterMs) && retryAfterMs > 0;
    if (!hasExplicitHint && this.consecutiveTransportFailures < this.transportStormThreshold) {
      return 0;
    }
    const exponent = Math.max(0, this.consecutiveTransportFailures - this.transportStormThreshold);
    const delayMs = this.computeDelay(exponent, retryAfterMs);
    this.extendPause(delayMs, 'transport');
    return delayMs;
  }

  recordSuccess(): void {
    this.consecutiveRateLimits = 0;
    this.consecutiveTransportFailures = 0;
  }

  isPaused(): boolean {
    return this.now() < this.pausedUntil;
  }

  getRemainingPauseMs(): number {
    return Math.max(0, this.pausedUntil - this.now());
  }

  getState(): RateLimitGateState {
    const remainingPauseMs = this.getRemainingPauseMs();
    return {
      paused: remainingPauseMs > 0,
      remainingPauseMs,
      consecutiveRateLimits: this.consecutiveRateLimits,
      consecutiveTransportFailures: this.consecutiveTransportFailures,
    };
  }

  reset(): void {
    this.pausedUntil = 0;
    this.consecutiveRateLimits = 0;
    this.consecutiveTransportFailures = 0;
  }

  private computeDelay(exponent: number, retryAfterMs?: number): number {
    if (retryAfterMs !== undefined && Number.isFinite(retryAfterMs) && retryAfterMs > 0) {
      return Math.min(retryAfterMs, this.maxDelayMs);
    }
    const backoff = this.baseDelayMs * Math.pow(this.backoffMultiplier, Math.max(0, exponent));
    return Math.min(backoff, this.maxDelayMs);
  }

  private extendPause(delayMs: number, reason: 'rate-limit' | 'transport'): void {
    const candidate = this.now() + delayMs;
    if (candidate > this.pausedUntil) {
      this.pausedUntil = candidate;
    }
    this.logger?.warn(`RateLimitGate paused launches for ${Math.round(delayMs)}ms (${reason})`, {
      reason,
      delayMs,
      consecutiveRateLimits: this.consecutiveRateLimits,
      consecutiveTransportFailures: this.consecutiveTransportFailures,
    });
  }
}
