export const RETRY_ORIGINAL = Object.freeze({ __brand: 'RetryOriginal', retryOriginal: true });
function isRetryOriginal(value) {
    return value !== null && typeof value === 'object' && '__brand' in value && value.__brand === 'RetryOriginal';
}
function abortableSleep(ms, signal) {
    if (ms <= 0)
        return Promise.resolve();
    if (signal?.aborted) {
        return Promise.reject(signal.reason ?? new Error('Retry aborted'));
    }
    return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
            signal?.removeEventListener('abort', onAbort);
            resolve();
        }, ms);
        const onAbort = () => {
            clearTimeout(timer);
            reject(signal?.reason ?? new Error('Retry aborted'));
        };
        signal?.addEventListener('abort', onAbort, { once: true });
    });
}
/**
 * Retry executor with independent logical and infrastructure retry budgets,
 * exponential backoff, jitter, shared rate-limit gate integration, and
 * failure-recovery escalation.
 */
export class RetryExecutor {
    logger;
    constructor(logger) {
        this.logger = logger;
    }
    /**
     * Execute an operation with retry logic.
     */
    async execute(opts) {
        const { fn, maxAttempts, maxInfraRetries = 10, isInfraFailure, onInfraRetry, computeInfraDelay, rateLimitGate, baseDelayMs = 1000, maxDelayMs = 30_000, onRetry, onExhausted, computeDelay, shouldRetry, signal, sleep = abortableSleep, description = 'operation', } = opts;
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
        let lastError;
        let logicalAttempts = 0;
        let infraAttempts = 0;
        let infraExhausted = false;
        const withInfraCount = (res) => infraAttempts > 0 ? { ...res, infraAttempts } : res;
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
            }
            catch (err) {
                lastError = err;
                if (isInfraFailure?.(err)) {
                    if (infraAttempts >= maxInfraRetries) {
                        infraExhausted = true;
                        this.logger.error(`${description}: infrastructure retry budget exhausted (${infraAttempts}/${maxInfraRetries})`, { data: { error: String(err) } });
                        break;
                    }
                    infraAttempts += 1;
                    const infraDelay = computeInfraDelay
                        ? computeInfraDelay(infraAttempts, err, { baseDelayMs, maxDelayMs })
                        : Math.min(250 * Math.pow(2, infraAttempts - 1), 2_000, maxDelayMs);
                    this.logger.warn(`${description}: infrastructure error (infra retry ${infraAttempts}/${maxInfraRetries}, logical attempt ${attemptNumber}/${maxAttempts} preserved), retrying in ${Math.round(infraDelay)}ms`, { data: { error: String(err) } });
                    await onInfraRetry?.(infraAttempts, err);
                    try {
                        if (rateLimitGate) {
                            await rateLimitGate.waitIfPaused(signal);
                        }
                        await sleep(Math.max(0, infraDelay), signal);
                    }
                    catch (abortErr) {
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
                        : Math.min(baseDelayMs * Math.pow(2, logicalAttempts - 1) + Math.random() * baseDelayMs, maxDelayMs);
                    this.logger.warn(`${description}: attempt ${logicalAttempts}/${maxAttempts} failed, retrying in ${Math.round(delay)}ms`, { data: { error: String(err) } });
                    await onRetry?.(logicalAttempts, err);
                    try {
                        if (rateLimitGate) {
                            await rateLimitGate.waitIfPaused(signal);
                        }
                        await sleep(Math.max(0, delay), signal);
                    }
                    catch (abortErr) {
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
                    }
                    catch (retryErr) {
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
            }
            catch (recoveryErr) {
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
//# sourceMappingURL=retry.js.map