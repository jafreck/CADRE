/**
 * Unified retry execution supporting independent logical and transient/infra
 * retry budgets with abortable backoff.
 *
 * @module graph/retry
 */

import { abortableSleep } from '../internal/async.js';
import type { RetryPolicy } from './types.js';

export interface RetryExecutionOutcome<T> {
  readonly value: T;
  readonly attempt: number;
  readonly infraRetries: number;
}

function computeBackoffMs(
  policy: RetryPolicy,
  attemptIndex: number,
  error: unknown,
): number {
  const maxDelayMs = policy.maxDelayMs ?? 30_000;
  const hinted = policy.retryAfterMs?.(error);
  if (hinted !== undefined && Number.isFinite(hinted) && hinted >= 0) {
    return Math.min(hinted, maxDelayMs);
  }
  const base = policy.baseDelayMs ?? 500;
  const strategy = policy.backoff ?? 'exponential';
  const raw = strategy === 'exponential'
    ? base * Math.pow(2, attemptIndex)
    : strategy === 'linear'
      ? base * (attemptIndex + 1)
      : base;
  return Math.min(Math.max(0, raw), maxDelayMs);
}

export async function executeWithRetry<T>(
  fn: (attempt: number) => Promise<T>,
  policy: RetryPolicy | undefined,
  signal?: AbortSignal,
): Promise<RetryExecutionOutcome<T>> {
  const maxAttempts = policy?.maxAttempts ?? 1;
  const maxInfraRetries = policy?.maxInfraRetries ?? (policy?.isTransient ? 5 : 0);

  if (!Number.isInteger(maxAttempts) || maxAttempts < 1) {
    throw new RangeError(`RetryPolicy.maxAttempts must be an integer >= 1 (received ${maxAttempts})`);
  }
  if (!Number.isInteger(maxInfraRetries) || maxInfraRetries < 0) {
    throw new RangeError(`RetryPolicy.maxInfraRetries must be an integer >= 0 (received ${maxInfraRetries})`);
  }

  const sleep = policy?.sleep
    ?? ((ms: number, sig?: AbortSignal) => abortableSleep(ms, sig, 'Retry backoff aborted'));

  let logicalAttempt = 0;
  let infraRetries = 0;

  while (true) {
    if (signal?.aborted) {
      throw signal.reason ?? new Error('Task aborted');
    }
    const currentAttempt = logicalAttempt + 1;
    try {
      const value = await fn(currentAttempt);
      return { value, attempt: currentAttempt, infraRetries };
    } catch (error) {
      if (signal?.aborted) throw error;

      if (policy?.isTransient?.(error) && infraRetries < maxInfraRetries) {
        infraRetries += 1;
        const delayMs = computeBackoffMs(policy, infraRetries - 1, error);
        await policy.onRetry?.({ attempt: infraRetries, infra: true, delayMs, error });
        if (delayMs > 0) await sleep(delayMs, signal);
        continue;
      }

      logicalAttempt = currentAttempt;
      const canRetryLogical = logicalAttempt < maxAttempts
        && (policy?.shouldRetry ? policy.shouldRetry(error, logicalAttempt) : true);
      if (!canRetryLogical) throw error;

      const delayMs = computeBackoffMs(policy!, logicalAttempt - 1, error);
      await policy!.onRetry?.({ attempt: logicalAttempt, infra: false, delayMs, error });
      if (delayMs > 0) await sleep(delayMs, signal);
    }
  }
}
