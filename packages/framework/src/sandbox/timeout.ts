/**
 * Three-axis monotonic timeout controller tracking inactivity, progress, and
 * total budget using `performance.now()`, immune to wall-clock jumps.
 *
 * @module sandbox/timeout
 */

import type { TimeoutAxis } from './types.js';

export interface ThreeAxisTimeoutConfig {
  /** Resets whenever stdout/stderr emits any bytes. */
  readonly inactivityMs?: number;
  /** Resets whenever a meaningful progress event occurs. */
  readonly progressMs?: number;
  /** Hard total budget timeout across the entire process lifetime. */
  readonly totalMs?: number;
  /** Callback invoked at most once with the axis that fired first. */
  readonly onTimeout: (axis: TimeoutAxis, elapsedMs: number) => void;
  /** Optional monotonic clock override (defaults to `performance.now()`). */
  readonly now?: () => number;
}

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
  private readonly onTimeout: (axis: TimeoutAxis, elapsedMs: number) => void;

  private inactivityTimer?: ReturnType<typeof setTimeout>;
  private progressTimer?: ReturnType<typeof setTimeout>;
  private totalTimer?: ReturnType<typeof setTimeout>;
  private firedAxis?: TimeoutAxis;
  private disposed = false;

  constructor(config: ThreeAxisTimeoutConfig) {
    this.now = config.now ?? (() => performance.now());
    this.startedAt = this.now();
    this.inactivityMs = normalizePositiveMs(config.inactivityMs);
    this.progressMs = normalizePositiveMs(config.progressMs);
    this.totalMs = normalizePositiveMs(config.totalMs);
    this.onTimeout = config.onTimeout;

    this.armInactivity();
    this.armProgress();
    if (this.totalMs !== undefined) {
      this.totalTimer = setTimeout(() => this.trigger('total'), this.totalMs);
      this.totalTimer.unref();
    }
  }

  get triggeredAxis(): TimeoutAxis | undefined {
    return this.firedAxis;
  }

  get elapsedMs(): number {
    return Math.max(0, Math.round(this.now() - this.startedAt));
  }

  noteActivity(): void {
    if (this.disposed || this.firedAxis) return;
    this.armInactivity();
  }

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

  private trigger(axis: TimeoutAxis): void {
    if (this.disposed || this.firedAxis) return;
    this.firedAxis = axis;
    const elapsed = this.elapsedMs;
    this.dispose();
    this.onTimeout(axis, elapsed);
  }
}
