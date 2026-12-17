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
export declare const RETRY_ORIGINAL: RetryOriginal;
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
    computeInfraDelay?: (infraAttempt: number, error: unknown, defaults: {
        baseDelayMs: number;
        maxDelayMs: number;
    }) => number;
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
    computeDelay?: (attempt: number, error: unknown, defaults: {
        baseDelayMs: number;
        maxDelayMs: number;
    }) => number;
    /** Optional predicate to stop retrying early for non-retryable errors. Defaults to always retry. */
    shouldRetry?: (error: unknown, attempt: number) => boolean;
    /** Optional AbortSignal to cancel pending backoff sleeps and remaining retries. */
    signal?: AbortSignal;
    /** Sleep function (injectable for deterministic testing). */
    sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
    /** Description for logging. */
    description?: string;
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
export declare class RetryExecutor {
    private readonly logger;
    constructor(logger: LoggerLike);
    /**
     * Execute an operation with retry logic.
     */
    execute<T>(opts: RetryOptions<T>): Promise<RetryResult<T>>;
}
//# sourceMappingURL=retry.d.ts.map