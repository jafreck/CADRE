function defaultAbortableSleep(ms, signal) {
    if (ms <= 0)
        return Promise.resolve();
    if (signal?.aborted) {
        return Promise.reject(signal.reason ?? new Error('RateLimitGate wait aborted'));
    }
    return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
            signal?.removeEventListener('abort', onAbort);
            resolve();
        }, ms);
        const onAbort = () => {
            clearTimeout(timer);
            reject(signal?.reason ?? new Error('RateLimitGate wait aborted'));
        };
        signal?.addEventListener('abort', onAbort, { once: true });
    });
}
/**
 * Shared backoff pause coordinator for concurrent agent workers.
 *
 * When any worker hits a rate limit (immediately) or a sustained transport storm
 * (`transportStormThreshold` consecutive transport failures), all workers calling
 * `waitIfPaused()` pause until the shared backoff window elapses.
 */
export class RateLimitGate {
    baseDelayMs;
    maxDelayMs;
    backoffMultiplier;
    transportStormThreshold;
    logger;
    now;
    sleep;
    pausedUntil = 0;
    consecutiveRateLimits = 0;
    consecutiveTransportFailures = 0;
    constructor(options = {}) {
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
            throw new RangeError(`transportStormThreshold must be an integer >= 1 (received ${this.transportStormThreshold})`);
        }
    }
    /**
     * Wait until the shared backoff window expires (re-checking in case another worker extends it).
     * Returns total milliseconds waited (0 when not paused).
     */
    async waitIfPaused(signal) {
        let totalWaited = 0;
        while (true) {
            if (signal?.aborted) {
                throw signal.reason ?? new Error('RateLimitGate wait aborted');
            }
            const remaining = this.pausedUntil - this.now();
            if (remaining <= 0) {
                return totalWaited;
            }
            await this.sleep(remaining, signal);
            totalWaited += remaining;
        }
    }
    /**
     * Record a rate-limit failure and pause all concurrent workers.
     * Returns the applied backoff delay in ms.
     */
    recordRateLimit(retryAfterMs) {
        this.consecutiveRateLimits += 1;
        const delayMs = this.computeDelay(this.consecutiveRateLimits - 1, retryAfterMs);
        this.extendPause(delayMs, 'rate-limit');
        return delayMs;
    }
    /**
     * Record a transient transport failure.
     * Pauses immediately when an explicit `retryAfterMs > 0` hint is provided,
     * or once consecutive transport failures reach `transportStormThreshold`.
     * Returns the applied backoff delay in ms (0 if below threshold without hint).
     */
    recordTransportFailure(retryAfterMs) {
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
    /** Record a successful invocation, resetting consecutive failure counters. */
    recordSuccess() {
        this.consecutiveRateLimits = 0;
        this.consecutiveTransportFailures = 0;
    }
    /** Whether the gate is currently pausing launches. */
    isPaused() {
        return this.now() < this.pausedUntil;
    }
    /** Remaining pause duration in ms (0 if not paused). */
    getRemainingPauseMs() {
        return Math.max(0, this.pausedUntil - this.now());
    }
    /** Return a diagnostic snapshot of current pause and failure-counter state. */
    getState() {
        const remainingPauseMs = this.getRemainingPauseMs();
        return {
            paused: remainingPauseMs > 0,
            remainingPauseMs,
            consecutiveRateLimits: this.consecutiveRateLimits,
            consecutiveTransportFailures: this.consecutiveTransportFailures,
        };
    }
    /** Reset all pause and failure state. */
    reset() {
        this.pausedUntil = 0;
        this.consecutiveRateLimits = 0;
        this.consecutiveTransportFailures = 0;
    }
    computeDelay(exponent, retryAfterMs) {
        if (retryAfterMs !== undefined && Number.isFinite(retryAfterMs) && retryAfterMs > 0) {
            return Math.min(retryAfterMs, this.maxDelayMs);
        }
        const backoff = this.baseDelayMs * Math.pow(this.backoffMultiplier, Math.max(0, exponent));
        return Math.min(backoff, this.maxDelayMs);
    }
    extendPause(delayMs, reason) {
        const candidate = this.now() + delayMs;
        if (candidate > this.pausedUntil) {
            this.pausedUntil = candidate;
        }
        this.logger?.warn(`RateLimitGate paused launches for ${Math.round(delayMs)}ms (${reason})`, {
            data: {
                reason,
                delayMs,
                consecutiveRateLimits: this.consecutiveRateLimits,
                consecutiveTransportFailures: this.consecutiveTransportFailures,
            },
        });
    }
}
//# sourceMappingURL=rate-limit-gate.js.map