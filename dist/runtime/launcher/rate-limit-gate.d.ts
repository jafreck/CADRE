import type { LoggerLike } from '../../core/logger.js';
export interface RateLimitGateOptions {
    /** Initial backoff delay in ms when no server `retryAfterMs` is provided. Defaults to 5,000ms. */
    baseDelayMs?: number;
    /** Maximum backoff delay in ms. Defaults to 120,000ms. */
    maxDelayMs?: number;
    /** Exponential backoff multiplier applied on consecutive rate limits/storms. Defaults to 2. */
    backoffMultiplier?: number;
    /** Number of consecutive transport failures required to trip the shared pause. Defaults to 3. */
    transportStormThreshold?: number;
    /** Optional logger for backoff announcements. */
    logger?: LoggerLike;
    /** Clock function (injectable for deterministic testing). Defaults to `Date.now`. */
    now?: () => number;
    /** Sleep function (injectable for deterministic testing). */
    sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
}
/** Snapshot of RateLimitGate state for telemetry and diagnostics. */
export interface RateLimitGateState {
    paused: boolean;
    remainingPauseMs: number;
    consecutiveRateLimits: number;
    consecutiveTransportFailures: number;
}
/**
 * Shared backoff pause coordinator for concurrent agent workers.
 *
 * When any worker hits a rate limit (immediately) or a sustained transport storm
 * (`transportStormThreshold` consecutive transport failures), all workers calling
 * `waitIfPaused()` pause until the shared backoff window elapses.
 */
export declare class RateLimitGate {
    private readonly baseDelayMs;
    private readonly maxDelayMs;
    private readonly backoffMultiplier;
    private readonly transportStormThreshold;
    private readonly logger?;
    private readonly now;
    private readonly sleep;
    private pausedUntil;
    private consecutiveRateLimits;
    private consecutiveTransportFailures;
    constructor(options?: RateLimitGateOptions);
    /**
     * Wait until the shared backoff window expires (re-checking in case another worker extends it).
     * Returns total milliseconds waited (0 when not paused).
     */
    waitIfPaused(signal?: AbortSignal): Promise<number>;
    /**
     * Record a rate-limit failure and pause all concurrent workers.
     * Returns the applied backoff delay in ms.
     */
    recordRateLimit(retryAfterMs?: number): number;
    /**
     * Record a transient transport failure.
     * Pauses immediately when an explicit `retryAfterMs > 0` hint is provided,
     * or once consecutive transport failures reach `transportStormThreshold`.
     * Returns the applied backoff delay in ms (0 if below threshold without hint).
     */
    recordTransportFailure(retryAfterMs?: number): number;
    /** Record a successful invocation, resetting consecutive failure counters. */
    recordSuccess(): void;
    /** Whether the gate is currently pausing launches. */
    isPaused(): boolean;
    /** Remaining pause duration in ms (0 if not paused). */
    getRemainingPauseMs(): number;
    /** Return a diagnostic snapshot of current pause and failure-counter state. */
    getState(): RateLimitGateState;
    /** Reset all pause and failure state. */
    reset(): void;
    private computeDelay;
    private extendPause;
}
//# sourceMappingURL=rate-limit-gate.d.ts.map