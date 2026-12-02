/**
 * Minimal logger interface accepted by RetryExecutor.
 * Any logger with warn/info/error methods satisfies this contract.
 */
export interface LoggerLike {
  warn(message: string, context?: Record<string, unknown>): void;
  info(message: string, context?: Record<string, unknown>): void;
  error(message: string, context?: Record<string, unknown>): void;
}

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
  /** Maximum number of attempts. */
  maxAttempts: number;
  /** Base delay in ms for exponential backoff. */
  baseDelayMs?: number;
  /** Maximum delay in ms. */
  maxDelayMs?: number;
  /** Called on each retry. May be async. */
  onRetry?: (attempt: number, error: unknown) => void | Promise<void>;
  /**
   * Called when all retries exhausted.
   * Return a recovered value, RETRY_ORIGINAL to re-run fn() one more time, or null to give up.
   */
  onExhausted?: (error: unknown) => Promise<T | RetryOriginal | null>;
  /** Override the default exponential-backoff delay calculation. */
  computeDelay?: (attempt: number, error: unknown, defaults: { baseDelayMs: number; maxDelayMs: number }) => number;
  /** Optional predicate to stop retrying early for non-retryable errors. Defaults to always retry. */
  shouldRetry?: (error: unknown, attempt: number) => boolean;
  /** Optional AbortSignal to cancel pending backoff sleeps and remaining retries. */
  signal?: AbortSignal;
  /** Description for logging. */
  description?: string;
}

function abortableSleep(ms: number, signal?: AbortSignal): Promise<void> {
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
  attempts: number;
  recoveryUsed: boolean;
  error?: string;
}

/**
 * Retry executor with exponential backoff, jitter, and failure-recovery escalation.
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
      baseDelayMs = 1000,
      maxDelayMs = 30_000,
      onRetry,
      onExhausted,
      computeDelay,
      shouldRetry,
      signal,
      description = 'operation',
    } = opts;

    if (!Number.isInteger(maxAttempts) || maxAttempts < 1) {
      throw new RangeError(`maxAttempts must be an integer >= 1 (received ${maxAttempts})`);
    }
    if (!Number.isFinite(baseDelayMs) || baseDelayMs < 0) {
      throw new RangeError(`baseDelayMs must be a finite non-negative number (received ${baseDelayMs})`);
    }
    if (!Number.isFinite(maxDelayMs) || maxDelayMs < 0) {
      throw new RangeError(`maxDelayMs must be a finite non-negative number (received ${maxDelayMs})`);
    }

    let lastError: unknown;
    let attemptsMade = 0;

    for (let attempt = 1; attempt <= maxAttempts; attempt++) {
      if (signal?.aborted) {
        return {
          success: false,
          attempts: attemptsMade,
          recoveryUsed: false,
          error: String(signal.reason ?? 'Aborted'),
        };
      }

      attemptsMade = attempt;
      try {
        const result = await fn(attempt);
        return {
          success: true,
          result,
          attempts: attempt,
          recoveryUsed: false,
        };
      } catch (err) {
        lastError = err;

        if (shouldRetry && !shouldRetry(err, attempt)) {
          break;
        }

        if (attempt < maxAttempts) {
          const delay = computeDelay
            ? computeDelay(attempt, err, { baseDelayMs, maxDelayMs })
            : Math.min(
                baseDelayMs * Math.pow(2, attempt - 1) + Math.random() * baseDelayMs,
                maxDelayMs,
              );

          this.logger.warn(
            `${description}: attempt ${attempt}/${maxAttempts} failed, retrying in ${Math.round(delay)}ms`,
            { data: { error: String(err) } },
          );

          await onRetry?.(attempt, err);
          try {
            await abortableSleep(Math.max(0, delay), signal);
          } catch (abortErr) {
            return {
              success: false,
              attempts: attempt,
              recoveryUsed: false,
              error: String(abortErr),
            };
          }
        }
      }
    }

    // All retries exhausted — try recovery if available
    if (onExhausted && !signal?.aborted) {
      this.logger.info(`${description}: all ${attemptsMade} attempts failed, trying recovery`);

      try {
        const recovered = await onExhausted(lastError);
        if (isRetryOriginal(recovered)) {
          this.logger.info(`${description}: recovery requested retry of original operation`);
          try {
            const retryResult = await fn(attemptsMade + 1);
            return {
              success: true,
              result: retryResult,
              attempts: attemptsMade + 1,
              recoveryUsed: true,
            };
          } catch (retryErr) {
            this.logger.error(`${description}: post-recovery retry failed: ${retryErr}`);
            return {
              success: false,
              attempts: attemptsMade + 1,
              recoveryUsed: true,
              error: String(retryErr),
            };
          }
        }
        if (recovered !== null) {
          this.logger.info(`${description}: recovery succeeded`);
          return {
            success: true,
            result: recovered,
            attempts: attemptsMade,
            recoveryUsed: true,
          };
        }
      } catch (recoveryErr) {
        this.logger.error(`${description}: recovery also failed: ${recoveryErr}`);
      }
    }

    this.logger.error(`${description}: all ${attemptsMade} attempts exhausted`);
    return {
      success: false,
      attempts: attemptsMade,
      recoveryUsed: false,
      error: String(lastError),
    };
  }
}
