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

function normalizePositiveMs(value: number | undefined): number | undefined {
  return value !== undefined && Number.isFinite(value) && value > 0 ? value : undefined;
}

/**
 * Tracks three independent monotonic timeout axes (`inactivity`, `progress`,
 * and `total`) and invokes `onTimeout` at most once with the axis that fires
 * first. All internal timers are `.unref()`'d so they never pin the event loop.
 */
export class ThreeAxisTimeoutController {
  private readonly now: () => number;
  private readonly startedAt: number;
  private readonly inactivityMs?: number;
  private readonly progressMs?: number;
  private readonly totalMs?: number;
  private readonly onTimeout: (axis: MonotonicTimeoutAxis, elapsedMs: number) => void;

  private inactivityTimer?: ReturnType<typeof setTimeout>;
  private progressTimer?: ReturnType<typeof setTimeout>;
  private totalTimer?: ReturnType<typeof setTimeout>;
  private firedAxis?: MonotonicTimeoutAxis;
  private disposed = false;

  constructor(config: MonotonicTimeoutConfig) {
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

  get triggeredAxis(): MonotonicTimeoutAxis | undefined {
    return this.firedAxis;
  }

  get elapsedMs(): number {
    return Math.max(0, Math.round(this.now() - this.startedAt));
  }

  /** Reset the inactivity timer on any stdout/stderr/tool output chunk. */
  noteActivity(): void {
    if (this.disposed || this.firedAxis) return;
    this.armInactivity();
  }

  /** Reset the progress timer on meaningful task/tool progress. */
  noteProgress(): void {
    if (this.disposed || this.firedAxis) return;
    this.armProgress();
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    if (this.inactivityTimer) clearTimeout(this.inactivityTimer);
    if (this.progressTimer) clearTimeout(this.progressTimer);
    if (this.totalTimer) clearTimeout(this.totalTimer);
    this.inactivityTimer = undefined;
    this.progressTimer = undefined;
    this.totalTimer = undefined;
  }

  private armInactivity(): void {
    if (this.inactivityMs === undefined) return;
    if (this.inactivityTimer) clearTimeout(this.inactivityTimer);
    this.inactivityTimer = setTimeout(() => this.trigger('inactivity'), this.inactivityMs);
    this.inactivityTimer.unref();
  }

  private armProgress(): void {
    if (this.progressMs === undefined) return;
    if (this.progressTimer) clearTimeout(this.progressTimer);
    this.progressTimer = setTimeout(() => this.trigger('progress'), this.progressMs);
    this.progressTimer.unref();
  }

  private trigger(axis: MonotonicTimeoutAxis): void {
    if (this.disposed || this.firedAxis) return;
    this.firedAxis = axis;
    const elapsed = this.elapsedMs;
    this.dispose();
    this.onTimeout(axis, elapsed);
  }
}
