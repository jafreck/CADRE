import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  ThreeAxisTimeoutController,
  type MonotonicTimeoutAxis,
} from '../packages/framework/src/runtime/process/index.js';

describe('ThreeAxisTimeoutController', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('fires inactivity timeout when no activity occurs and resets on noteActivity()', () => {
    let clock = 1000;
    const onTimeout = vi.fn<(axis: MonotonicTimeoutAxis, elapsedMs: number) => void>();

    const ctrl = new ThreeAxisTimeoutController({
      inactivityTimeoutMs: 100,
      onTimeout,
      now: () => clock,
    });

    clock += 60;
    vi.advanceTimersByTime(60);
    expect(onTimeout).not.toHaveBeenCalled();

    ctrl.noteActivity();
    clock += 60;
    vi.advanceTimersByTime(60);
    expect(onTimeout).not.toHaveBeenCalled();
    expect(ctrl.triggeredAxis).toBeUndefined();

    clock += 40;
    vi.advanceTimersByTime(40);
    expect(onTimeout).toHaveBeenCalledTimes(1);
    expect(onTimeout).toHaveBeenCalledWith('inactivity', 160);
    expect(ctrl.triggeredAxis).toBe('inactivity');
    ctrl.dispose();
  });

  it('fires progress timeout even while noteActivity() keeps resetting inactivity, and resets on noteProgress()', () => {
    let clock = 0;
    const onTimeout = vi.fn<(axis: MonotonicTimeoutAxis, elapsedMs: number) => void>();

    const ctrl = new ThreeAxisTimeoutController({
      inactivityTimeoutMs: 100,
      progressTimeoutMs: 250,
      onTimeout,
      now: () => clock,
    });

    // Keep inactivity alive, reset progress once at t=150
    for (let step = 0; step < 3; step++) {
      clock += 50;
      vi.advanceTimersByTime(50);
      ctrl.noteActivity();
    }
    expect(onTimeout).not.toHaveBeenCalled();
    ctrl.noteProgress();

    // Advance 200ms with activity every 50ms -> still within 250ms progress window
    for (let step = 0; step < 4; step++) {
      clock += 50;
      vi.advanceTimersByTime(50);
      ctrl.noteActivity();
    }
    expect(onTimeout).not.toHaveBeenCalled();

    // Final 50ms without progress -> progress fires at t=400
    clock += 50;
    vi.advanceTimersByTime(50);
    expect(onTimeout).toHaveBeenCalledTimes(1);
    expect(onTimeout).toHaveBeenCalledWith('progress', 400);
    expect(ctrl.triggeredAxis).toBe('progress');
  });

  it('fires total timeout even while both activity and progress keep resetting', () => {
    let clock = 500;
    const onTimeout = vi.fn<(axis: MonotonicTimeoutAxis, elapsedMs: number) => void>();

    const ctrl = new ThreeAxisTimeoutController({
      inactivityTimeoutMs: 100,
      progressTimeoutMs: 100,
      totalTimeoutMs: 220,
      onTimeout,
      now: () => clock,
    });

    for (let step = 0; step < 4; step++) {
      clock += 50;
      vi.advanceTimersByTime(50);
      ctrl.noteActivity();
      ctrl.noteProgress();
    }
    expect(onTimeout).not.toHaveBeenCalled();

    clock += 20;
    vi.advanceTimersByTime(20);
    expect(onTimeout).toHaveBeenCalledTimes(1);
    expect(onTimeout).toHaveBeenCalledWith('total', 220);
    expect(ctrl.triggeredAxis).toBe('total');
  });

  it('invokes onTimeout at most once and ignores subsequent activity/progress calls', () => {
    const onTimeout = vi.fn<(axis: MonotonicTimeoutAxis, elapsedMs: number) => void>();

    const ctrl = new ThreeAxisTimeoutController({
      inactivityTimeoutMs: 50,
      progressTimeoutMs: 80,
      totalTimeoutMs: 120,
      onTimeout,
    });

    vi.advanceTimersByTime(50);
    expect(onTimeout).toHaveBeenCalledTimes(1);
    expect(ctrl.triggeredAxis).toBe('inactivity');

    ctrl.noteActivity();
    ctrl.noteProgress();
    vi.advanceTimersByTime(500);
    expect(onTimeout).toHaveBeenCalledTimes(1);
    expect(ctrl.triggeredAxis).toBe('inactivity');
  });

  it('cancels all timers on dispose() and is idempotent', () => {
    const onTimeout = vi.fn();

    const ctrl = new ThreeAxisTimeoutController({
      inactivityTimeoutMs: 50,
      progressTimeoutMs: 75,
      totalTimeoutMs: 100,
      onTimeout,
    });

    ctrl.dispose();
    ctrl.dispose();
    ctrl.noteActivity();
    ctrl.noteProgress();

    vi.advanceTimersByTime(500);
    expect(onTimeout).not.toHaveBeenCalled();
    expect(ctrl.triggeredAxis).toBeUndefined();
  });

  it('ignores undefined, zero, negative, NaN, and non-finite timeout values', () => {
    const onTimeout = vi.fn();

    const ctrl = new ThreeAxisTimeoutController({
      inactivityTimeoutMs: 0,
      progressTimeoutMs: -50,
      totalTimeoutMs: Number.NaN,
      onTimeout,
    });

    vi.advanceTimersByTime(10_000);
    expect(onTimeout).not.toHaveBeenCalled();

    const ctrlInf = new ThreeAxisTimeoutController({
      inactivityTimeoutMs: Number.POSITIVE_INFINITY,
      onTimeout,
    });
    vi.advanceTimersByTime(10_000);
    expect(onTimeout).not.toHaveBeenCalled();

    ctrl.dispose();
    ctrlInf.dispose();
  });

  it('computes rounded non-negative elapsedMs from custom monotonic clock', () => {
    let clock = 200;
    const ctrl = new ThreeAxisTimeoutController({
      onTimeout: vi.fn(),
      now: () => clock,
    });

    expect(ctrl.elapsedMs).toBe(0);
    clock = 242.6;
    expect(ctrl.elapsedMs).toBe(43);
    // Guard against unexpected backward reading in custom test clock
    clock = 150;
    expect(ctrl.elapsedMs).toBe(0);
    ctrl.dispose();
  });
});
