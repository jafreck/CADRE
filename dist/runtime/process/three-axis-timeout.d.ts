/**
 * Three-axis monotonic timeout controller tracking inactivity, progress, and
 * total budget using a monotonic clock (`performance.now()`), immune to
 * wall-clock jumps.
 *
 * @module runtime/process/three-axis-timeout
 */
export type MonotonicTimeoutAxis = 'inactivity' | 'progress' | 'total';
export interface MonotonicTimeoutConfig {
    /** Resets whenever stdout/stderr emits any bytes. */
    readonly inactivityTimeoutMs?: number;
    /** Resets whenever a meaningful progress event occurs. */
    readonly progressTimeoutMs?: number;
    /** Hard total budget timeout across the entire process lifetime. */
    readonly totalTimeoutMs?: number;
    /** Callback invoked at most once with the axis that fired first. */
    readonly onTimeout: (axis: MonotonicTimeoutAxis, elapsedMs: number) => void;
    /** Optional monotonic clock override (defaults to `performance.now()`). */
    readonly now?: () => number;
}
/** Alias for {@link MonotonicTimeoutConfig}. */
export type ThreeAxisTimeoutConfig = MonotonicTimeoutConfig;
/**
 * Tracks three independent monotonic timeout axes (`inactivity`, `progress`,
 * and `total`) and invokes `onTimeout` at most once with the axis that fires
 * first. All internal timers are `.unref()`'d so they never pin the event loop.
 */
export declare class ThreeAxisTimeoutController {
    private readonly now;
    private readonly startedAt;
    private readonly inactivityMs?;
    private readonly progressMs?;
    private readonly totalMs?;
    private readonly onTimeout;
    private inactivityTimer?;
    private progressTimer?;
    private totalTimer?;
    private firedAxis?;
    private disposed;
    constructor(config: MonotonicTimeoutConfig);
    get triggeredAxis(): MonotonicTimeoutAxis | undefined;
    get elapsedMs(): number;
    /** Reset the inactivity timer on any stdout/stderr/tool output chunk. */
    noteActivity(): void;
    /** Reset the progress timer on meaningful task/tool progress. */
    noteProgress(): void;
    dispose(): void;
    private armInactivity;
    private armProgress;
    private trigger;
}
//# sourceMappingURL=three-axis-timeout.d.ts.map