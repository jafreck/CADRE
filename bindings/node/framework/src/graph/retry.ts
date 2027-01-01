import { native } from '@cadre-dev/native';
import { GraphError, rethrowGraphError } from './errors.js';
import type { RetryPolicy } from './types.js';

export interface RetryExecutionOutcome<T> {
  readonly value: T;
  readonly attempt: number;
  readonly infraRetries: number;
}

function abortableSleep(ms: number, signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) {
    return Promise.reject(
      signal.reason instanceof Error ? signal.reason : new Error('Retry backoff aborted'),
    );
  }
  return new Promise<void>((resolve, reject) => {
    const onAbort = () => {
      clearTimeout(timer);
      reject(
        signal?.reason instanceof Error ? signal.reason : new Error('Retry backoff aborted'),
      );
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}

export function serializeRetryPolicy(policy: RetryPolicy): Record<string, unknown> {
  const maxAttempts = policy.maxAttempts ?? 1;
  const maxInfraRetries = policy.maxInfraRetries ?? (policy.isTransient ? 5 : 0);
  if (!Number.isInteger(maxAttempts) || maxAttempts < 1) {
    throw new GraphError(
      `RetryPolicy.maxAttempts must be an integer >= 1 (received ${maxAttempts})`,
      { code: 'GRAPH_INVALID_DEFINITION' },
    );
  }
  if (!Number.isInteger(maxInfraRetries) || maxInfraRetries < 0) {
    throw new GraphError(
      `RetryPolicy.maxInfraRetries must be an integer >= 0 (received ${maxInfraRetries})`,
      { code: 'GRAPH_INVALID_DEFINITION' },
    );
  }
  return {
    maxAttempts,
    maxInfraRetries,
    backoff: policy.backoff ?? 'exponential',
    baseDelayMs: policy.baseDelayMs ?? 500,
    maxDelayMs: policy.maxDelayMs ?? 30_000,
  };
}

/** Standalone retry helper backed by Rust `cadre-graph` retry decision & backoff engine. */
export async function executeWithRetry<T>(
  fn: (attempt: number) => Promise<T>,
  policy: RetryPolicy | undefined,
  signal?: AbortSignal,
): Promise<RetryExecutionOutcome<T>> {
  const wirePolicy = policy ? serializeRetryPolicy(policy) : serializeRetryPolicy({});
  const sleep = policy?.sleep ?? abortableSleep;

  let logicalCompleted = 0;
  let infraRetries = 0;

  while (true) {
    if (signal?.aborted) {
      throw signal.reason instanceof Error ? signal.reason : new Error('Task aborted');
    }
    const currentAttempt = logicalCompleted + 1;
    try {
      const value = await fn(currentAttempt);
      return { value, attempt: currentAttempt, infraRetries };
    } catch (error) {
      if (signal?.aborted) throw error;

      const isTransient = Boolean(policy?.isTransient?.(error));
      const shouldRetryLogical = policy?.shouldRetry
        ? policy.shouldRetry(error, currentAttempt)
        : true;
      const rawHint = policy?.retryAfterMs?.(error);
      const retryAfterMs =
        rawHint !== undefined && Number.isFinite(rawHint) && rawHint >= 0 ? rawHint : null;

      let decision;
      try {
        decision = native.evaluateRetryDecision(
          wirePolicy,
          logicalCompleted,
          infraRetries,
          isTransient,
          shouldRetryLogical,
          retryAfterMs,
        );
      } catch (nativeErr) {
        rethrowGraphError(nativeErr);
      }

      if (decision.decision === 'exhausted') {
        throw error;
      }

      if (decision.infra) {
        infraRetries += 1;
      } else {
        logicalCompleted = currentAttempt;
      }

      await policy?.onRetry?.({
        attempt: decision.attempt,
        infra: decision.infra,
        delayMs: decision.delayMs,
        error,
      });
      if (decision.delayMs > 0) {
        await sleep(decision.delayMs, signal);
      }
    }
  }
}
