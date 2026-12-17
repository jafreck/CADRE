import type { LoggerLike } from '../../core/logger.js';
import type { RateLimitGate } from '../launcher/rate-limit-gate.js';

export type { LoggerLike };

/**
 * Branded sentinel returned by onExhausted to request one more attempt
 * of the original fn() instead of providing a recovery result directly.
 */
export interface RetryOriginal {
  readonly __brand: 'RetryOriginal';
  readonly retryOriginal: true;
}

export const RETRY_ORIGINAL: RetryOriginal = Object.freeze({ __brand: 'RetryOriginal' as const, retryOriginal: true as const });

function isRetryOriginal<T>(value: T | RetryOriginal | null): value is RetryOriginal {
  return value !== null && typeof value === 'object' && '__brand' in value && (value as RetryOriginal).__brand === 'RetryOriginal';
}

export interface RetryOptions<T> {
  /** The operation to retry. */
  fn: (attempt: number) => Promise<T>;
  /** Maximum number of logical attempts. */
  maxAttempts: number;
  /**
   * Independent retry budget for infrastructure/transient failures identified
   * by `isInfraFailure`. Infrastructure retries do not consume `maxAttempts`.
   * Defaults to `10` when `isInfraFailure` is provided.
   */
  maxInfraRetries?: number;
  /**
   * Optional classifier distinguishing infrastructure/transient errors from
   * logical errors. When returning `true`, the failure draws from the
   * independent `maxInfraRetries` budget instead of `maxAttempts`.
   */
  isInfraFailure?: (error: unknown) => boolean;
  /** Called before each infrastructure retry. May be async. */
  onInfraRetry?: (infraAttempt: number, error: unknown) => void | Promise<void>;
  /** Override delay calculation for infrastructure retries. */
  computeInfraDelay?: (
    infraAttempt: number,
    error: unknown,
    defaults: { baseDelayMs: number; maxDelayMs: number },
  ) => number;
  /** Optional shared RateLimitGate to await before retrying after failures. */
  rateLimitGate?: RateLimitGate;
  /** Base delay in ms for exponential backoff. */
  baseDelayMs?: number;
  /** Maximum delay in ms. */
  maxDelayMs?: number;
  /** Called on each logical retry. May be async. */
  onRetry?: (attempt: number, error: unknown) => void | Promise<void>;
  /**
   * Called when all logical retries are exhausted (not invoked on infrastructure-budget exhaustion).
   * Return a recovered value, RETRY_ORIGINAL to re-run fn() one more time, or null to give up.
   */
  onExhausted?: (error: unknown) => Promise<T | RetryOriginal | null>;
  /** Override the default exponential-backoff delay calculation for logical retries. */
  computeDelay?: (attempt: number, error: unknown, defaults: { baseDelayMs: number; maxDelayMs: number }) => number;
  /** Optional predicate to stop retrying early for non-retryable errors. Defaults to always retry. */
  shouldRetry?: (error: unknown, attempt: number) => boolean;
  /** Optional AbortSignal to cancel pending backoff sleeps and remaining retries. */
  signal?: AbortSignal;
  /** Sleep function (injectable for deterministic testing). */
  sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
  /** Description for logging. */
  description?: string;
}

function abortableSleep(ms: number, signal?: AbortSignal): Promise<void> {
  if (ms <= 0) return Promise.resolve();
  if (signal?.aborted) {
    return Promise.reject(signal.reason ?? new Error('Retry aborted'));
  }
  return new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    const onAbort = (): void => {
      clearTimeout(timer);
      reject(signal?.reason ?? new Error('Retry aborted'));
    };
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}

export interface RetryResult<T> {
  success: boolean;
  result?: T;
  /** Number of logical attempts performed. */
  attempts: number;
  /** Number of infrastructure retries performed (independent of `attempts`). */
  infraAttempts?: number;
  recoveryUsed: boolean;
  error?: string;
}

/**
 * Retry executor with independent logical and infrastructure retry budgets,
 * exponential backoff, jitter, shared rate-limit gate integration, and
 * failure-recovery escalation.
 */
export class RetryExecutor {
  constructor(private readonly logger: LoggerLike) {}

  /**
   * Execute an operation with retry logic.
   */
  async execute<T>(opts: RetryOptions<T>): Promise<RetryResult<T>> {
    const {
      fn,
      maxAttempts,
      maxInfraRetries = 10,
      isInfraFailure,
      onInfraRetry,
      computeInfraDelay,
      rateLimitGate,
      baseDelayMs = 1000,
      maxDelayMs = 30_000,
      onRetry,
      onExhausted,
      computeDelay,
      shouldRetry,
      signal,
      sleep = abortableSleep,
      description = 'operation',
    } = opts;

    if (!Number.isInteger(maxAttempts) || maxAttempts < 1) {
      throw new RangeError(`maxAttempts must be an integer >= 1 (received ${maxAttempts})`);
    }
    if (!Number.isInteger(maxInfraRetries) || maxInfraRetries < 0) {
      throw new RangeError(`maxInfraRetries must be an integer >= 0 (received ${maxInfraRetries})`);
    }
    if (!Number.isFinite(baseDelayMs) || baseDelayMs < 0) {
      throw new RangeError(`baseDelayMs must be a finite non-negative number (received ${baseDelayMs})`);
    }
    if (!Number.isFinite(maxDelayMs) || maxDelayMs < 0) {
      throw new RangeError(`maxDelayMs must be a finite non-negative number (received ${maxDelayMs})`);
    }

    let lastError: unknown;
    let logicalAttempts = 0;
    let infraAttempts = 0;
    let infraExhausted = false;

    const withInfraCount = (res: RetryResult<T>): RetryResult<T> =>
      infraAttempts > 0 ? { ...res, infraAttempts } : res;

    while (logicalAttempts < maxAttempts) {
      if (signal?.aborted) {
        return withInfraCount({
          success: false,
          attempts: logicalAttempts,
          recoveryUsed: false,
          error: String(signal.reason ?? 'Aborted'),
        });
      }

      const attemptNumber = logicalAttempts + 1;
      try {
        const result = await fn(attemptNumber);
        return withInfraCount({
          success: true,
          result,
          attempts: attemptNumber,
          recoveryUsed: false,
        });
      } catch (err) {
        lastError = err;

        if (isInfraFailure?.(err)) {
          if (infraAttempts >= maxInfraRetries) {
            infraExhausted = true;
            this.logger.error(
              `${description}: infrastructure retry budget exhausted (${infraAttempts}/${maxInfraRetries})`,
              { data: { error: String(err) } },
            );
            break;
          }

          infraAttempts += 1;
          const infraDelay = computeInfraDelay
            ? computeInfraDelay(infraAttempts, err, { baseDelayMs, maxDelayMs })
            : Math.min(250 * Math.pow(2, infraAttempts - 1), 2_000, maxDelayMs);

          this.logger.warn(
            `${description}: infrastructure error (infra retry ${infraAttempts}/${maxInfraRetries}, logical attempt ${attemptNumber}/${maxAttempts} preserved), retrying in ${Math.round(infraDelay)}ms`,
            { data: { error: String(err) } },
          );

          await onInfraRetry?.(infraAttempts, err);
          try {
            if (rateLimitGate) {
              await rateLimitGate.waitIfPaused(signal);
            }
            await sleep(Math.max(0, infraDelay), signal);
          } catch (abortErr) {
            return withInfraCount({
              success: false,
              attempts: logicalAttempts,
              recoveryUsed: false,
              error: String(abortErr),
            });
          }
          continue;
        }

        logicalAttempts = attemptNumber;

        if (shouldRetry && !shouldRetry(err, logicalAttempts)) {
          break;
        }

        if (logicalAttempts < maxAttempts) {
          const delay = computeDelay
            ? computeDelay(logicalAttempts, err, { baseDelayMs, maxDelayMs })
            : Math.min(
                baseDelayMs * Math.pow(2, logicalAttempts - 1) + Math.random() * baseDelayMs,
                maxDelayMs,
              );

          this.logger.warn(
            `${description}: attempt ${logicalAttempts}/${maxAttempts} failed, retrying in ${Math.round(delay)}ms`,
            { data: { error: String(err) } },
          );

          await onRetry?.(logicalAttempts, err);
          try {
            if (rateLimitGate) {
              await rateLimitGate.waitIfPaused(signal);
            }
            await sleep(Math.max(0, delay), signal);
          } catch (abortErr) {
            return withInfraCount({
              success: false,
              attempts: logicalAttempts,
              recoveryUsed: false,
              error: String(abortErr),
            });
          }
        }
      }
    }

    // All logical retries exhausted — try recovery if available (skip on infra exhaustion)
    if (onExhausted && !infraExhausted && !signal?.aborted) {
      this.logger.info(`${description}: all ${logicalAttempts} attempts failed, trying recovery`);

      try {
        const recovered = await onExhausted(lastError);
        if (isRetryOriginal(recovered)) {
          this.logger.info(`${description}: recovery requested retry of original operation`);
          try {
            const retryResult = await fn(logicalAttempts + 1);
            return withInfraCount({
              success: true,
              result: retryResult,
              attempts: logicalAttempts + 1,
              recoveryUsed: true,
            });
          } catch (retryErr) {
            this.logger.error(`${description}: post-recovery retry failed: ${retryErr}`);
            return withInfraCount({
              success: false,
              attempts: logicalAttempts + 1,
              recoveryUsed: true,
              error: String(retryErr),
            });
          }
        }
        if (recovered !== null) {
          this.logger.info(`${description}: recovery succeeded`);
          return withInfraCount({
            success: true,
            result: recovered,
            attempts: logicalAttempts,
            recoveryUsed: true,
          });
        }
      } catch (recoveryErr) {
        this.logger.error(`${description}: recovery also failed: ${recoveryErr}`);
      }
    }

    this.logger.error(`${description}: all ${logicalAttempts} attempts exhausted`);
    return withInfraCount({
      success: false,
      attempts: logicalAttempts,
      recoveryUsed: false,
      error: String(lastError),
    });
  }
}
