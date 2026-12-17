/**
 * Three-axis monotonic timeout controller tracking inactivity, progress, and
 * total budget using a monotonic clock (`performance.now()`), immune to
 * wall-clock jumps.
 *
 * @module runtime/process/three-axis-timeout
 */
function normalizePositiveMs(value) {
    return value !== undefined && Number.isFinite(value) && value > 0 ? value : undefined;
}
/**
 * Tracks three independent monotonic timeout axes (`inactivity`, `progress`,
 * and `total`) and invokes `onTimeout` at most once with the axis that fires
 * first. All internal timers are `.unref()`'d so they never pin the event loop.
 */
export class ThreeAxisTimeoutController {
    now;
    startedAt;
    inactivityMs;
    progressMs;
    totalMs;
    onTimeout;
    inactivityTimer;
    progressTimer;
    totalTimer;
    firedAxis;
    disposed = false;
    constructor(config) {
        this.now = config.now ?? (() => performance.now());
        this.startedAt = this.now();
        this.inactivityMs = normalizePositiveMs(config.inactivityTimeoutMs);
        this.progressMs = normalizePositiveMs(config.progressTimeoutMs);
        this.totalMs = normalizePositiveMs(config.totalTimeoutMs);
        this.onTimeout = config.onTimeout;
        this.armInactivity();
        this.armProgress();
        if (this.totalMs !== undefined) {
            this.totalTimer = setTimeout(() => this.trigger('total'), this.totalMs);
            this.totalTimer.unref();
        }
    }
    get triggeredAxis() {
        return this.firedAxis;
    }
    get elapsedMs() {
        return Math.max(0, Math.round(this.now() - this.startedAt));
    }
    /** Reset the inactivity timer on any stdout/stderr/tool output chunk. */
    noteActivity() {
        if (this.disposed || this.firedAxis)
            return;
        this.armInactivity();
    }
    /** Reset the progress timer on meaningful task/tool progress. */
    noteProgress() {
        if (this.disposed || this.firedAxis)
            return;
        this.armProgress();
    }
    dispose() {
        if (this.disposed)
            return;
        this.disposed = true;
        if (this.inactivityTimer)
            clearTimeout(this.inactivityTimer);
        if (this.progressTimer)
            clearTimeout(this.progressTimer);
        if (this.totalTimer)
            clearTimeout(this.totalTimer);
        this.inactivityTimer = undefined;
        this.progressTimer = undefined;
        this.totalTimer = undefined;
    }
    armInactivity() {
        if (this.inactivityMs === undefined)
            return;
        if (this.inactivityTimer)
            clearTimeout(this.inactivityTimer);
        this.inactivityTimer = setTimeout(() => this.trigger('inactivity'), this.inactivityMs);
        this.inactivityTimer.unref();
    }
    armProgress() {
        if (this.progressMs === undefined)
            return;
        if (this.progressTimer)
            clearTimeout(this.progressTimer);
        this.progressTimer = setTimeout(() => this.trigger('progress'), this.progressMs);
        this.progressTimer.unref();
    }
    trigger(axis) {
        if (this.disposed || this.firedAxis)
            return;
        this.firedAxis = axis;
        const elapsed = this.elapsedMs;
        this.dispose();
        this.onTimeout(axis, elapsed);
    }
}
//# sourceMappingURL=three-axis-timeout.js.map