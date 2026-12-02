import { describe, it, expect, vi } from 'vitest';
import { RateLimitGate } from '../../../src/runtime/launcher/rate-limit-gate.js';

describe('RateLimitGate', () => {
  it('pauses concurrent workers on rate limit with exponential backoff and retryAfterMs override', async () => {
    let clock = 1_000;
    const sleeps: number[] = [];
    const gate = new RateLimitGate({
      baseDelayMs: 5_000,
      maxDelayMs: 30_000,
      now: () => clock,
      sleep: async (ms) => {
        sleeps.push(ms);
        clock += ms;
      },
    });

    expect(gate.isPaused()).toBe(false);
    expect(gate.recordRateLimit()).toBe(5_000);
    expect(gate.isPaused()).toBe(true);
    expect(gate.getRemainingPauseMs()).toBe(5_000);

    await gate.waitIfPaused();
    expect(sleeps).toEqual([5_000]);
    expect(gate.isPaused()).toBe(false);

    // Consecutive rate limit doubles backoff
    expect(gate.recordRateLimit()).toBe(10_000);
    // Explicit server retryAfterMs overrides exponential backoff (capped at maxDelayMs)
    expect(gate.recordRateLimit(25_000)).toBe(25_000);
    expect(gate.recordRateLimit(90_000)).toBe(30_000);

    // Success resets consecutive backoff progression
    clock += 30_000;
    gate.recordSuccess();
    expect(gate.recordRateLimit()).toBe(5_000);
  });

  it('only pauses on sustained transport storm once threshold is reached', async () => {
    let clock = 0;
    const sleeps: number[] = [];
    const logger = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };
    const gate = new RateLimitGate({
      baseDelayMs: 2_000,
      maxDelayMs: 16_000,
      transportStormThreshold: 3,
      logger,
      now: () => clock,
      sleep: async (ms) => {
        sleeps.push(ms);
        clock += ms;
      },
    });

    expect(gate.recordTransportFailure()).toBe(0);
    expect(gate.recordTransportFailure()).toBe(0);
    expect(gate.isPaused()).toBe(false);

    // 3rd consecutive transport failure trips the gate
    expect(gate.recordTransportFailure()).toBe(2_000);
    expect(gate.isPaused()).toBe(true);
    expect(logger.warn).toHaveBeenCalledWith(
      expect.stringContaining('RateLimitGate paused launches'),
      expect.any(Object),
    );

    // 4th doubles delay
    expect(gate.recordTransportFailure()).toBe(4_000);
    await gate.waitIfPaused();
    expect(sleeps).toEqual([4_000]);

    // Success resets transport failure count
    gate.recordSuccess();
    expect(gate.recordTransportFailure()).toBe(0);
  });

  it('rejects waitIfPaused when AbortSignal is already aborted', async () => {
    const controller = new AbortController();
    controller.abort(new Error('cancelled'));

    const gate = new RateLimitGate({
      baseDelayMs: 5_000,
      now: () => 0,
      sleep: async () => undefined,
    });
    gate.recordRateLimit();

    await expect(gate.waitIfPaused(controller.signal)).rejects.toThrow('cancelled');
  });
});
