import { afterEach, describe, expect, it } from 'vitest';
import { chmod, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  CostEstimator,
  FileAgentLogSink,
  formatAgentEvent,
  RateLimitGate,
} from '@cadre-dev/framework/agent';
import {
  classifyErrorKind,
  isTransientErrorKind,
  parsePlainTextTokenUsage,
  parseRetryAfterMs,
} from '../../src/agent/internal/transient.js';
import {
  buildTokenUsage,
  reconcileTokenUsage,
  type Evidence,
} from '../../src/agent/internal/usage.js';
import {
  callAliases,
  CopilotCallUsage,
  withCopilotUsageReceipt,
} from '../../src/agent/internal/copilot-usage.js';

const tempDirs: string[] = [];
async function makeTempDir(prefix = 'cadre-agent-unit-'): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await chmod(dir, 0o700).catch(() => undefined);
    await rm(dir, { recursive: true, force: true }).catch(() => undefined);
  }
});

describe('agent/internal/transient classification & parsing', () => {
  it('parses Retry-After in ms, seconds, minutes, hours, HTTP dates, and try-again phrasing', () => {
    expect(parseRetryAfterMs('Retry-After: 5')).toBe(5_000);
    expect(parseRetryAfterMs('retry_after_ms=250')).toBe(250);
    expect(parseRetryAfterMs('retry-after: 150ms')).toBe(150);
    expect(parseRetryAfterMs('retry-after: 2 min')).toBe(120_000);
    expect(parseRetryAfterMs('retry-after: 1.5 hours')).toBe(5_400_000);
    expect(parseRetryAfterMs('Please try again in about 30 seconds')).toBe(30_000);
    expect(parseRetryAfterMs('wait in 400 milliseconds')).toBe(400);
    expect(parseRetryAfterMs('retry in 2 minutes')).toBe(120_000);
    expect(parseRetryAfterMs('available in 1 hr')).toBe(3_600_000);
    expect(parseRetryAfterMs('no hint here')).toBeUndefined();

    const baseNow = Date.parse('Wed, 21 Oct 2026 07:28:00 GMT');
    expect(
      parseRetryAfterMs('Retry-After: Wed, 21 Oct 2026 07:28:45 GMT', () => baseNow),
    ).toBe(45_000);
    expect(
      parseRetryAfterMs('Retry-After: Wed, 21 Oct 2026 07:27:00 GMT', () => baseNow),
    ).toBeUndefined();
  });

  it('classifies structured details + stderr with proper precedence and extracts plain-text usage', () => {
    expect(
      classifyErrorKind('', [{ statusCode: 429, data: { retryAfterMs: 1200 } }]),
    ).toEqual({ kind: 'rate-limit', retryAfterMs: 1200 });

    expect(
      classifyErrorKind('', [{ statusCode: 429, data: { retry_after: 3 } }]),
    ).toEqual({ kind: 'rate-limit', retryAfterMs: 3000 });

    expect(
      classifyErrorKind('', [{ statusCode: 401, message: 'unauthorized' }]),
    ).toEqual({ kind: 'auth' });

    expect(
      classifyErrorKind('', [{ statusCode: 503, errorType: 'overloaded', message: 'retry in 2s' }]),
    ).toEqual({ kind: 'transport', retryAfterMs: 2000 });

    // Rate-limit in stderr overrides earlier transport detail
    expect(
      classifyErrorKind('HTTP 429 quota exceeded', [{ statusCode: 502 }]),
    ).toEqual({ kind: 'rate-limit' });

    expect(classifyErrorKind('invalid api key')).toEqual({ kind: 'auth' });
    expect(classifyErrorKind('ECONNRESET socket hang up')).toEqual({ kind: 'transport' });
    expect(classifyErrorKind('syntax error')).toEqual({ kind: 'unknown' });

    expect(isTransientErrorKind('rate-limit')).toBe(true);
    expect(isTransientErrorKind('transport')).toBe(true);
    expect(isTransientErrorKind('auth')).toBe(false);
    expect(isTransientErrorKind(undefined)).toBe(false);

    // Plain-text usage fallback
    expect(parsePlainTextTokenUsage('Total tokens: 1,234', '', 'gpt-5', false)).toEqual({
      input: 1234, output: 0, model: 'gpt-5', status: 'estimated',
    });
    expect(parsePlainTextTokenUsage('', 'tokens used: 500', undefined, false)).toEqual({
      input: 500, output: 0, model: 'unknown', status: 'estimated',
    });
    expect(parsePlainTextTokenUsage('usage: 42 tokens', '', 'm', false)?.input).toBe(42);
    expect(parsePlainTextTokenUsage('Total tokens: 100', '', 'm', true)).toBeNull();
    expect(parsePlainTextTokenUsage('nothing', '', 'm', false)).toBeNull();
  });
});

describe('agent/cost, RateLimitGate, and FileAgentLogSink coverage', () => {
  it('supports custom models, per-1m unit, overrides, cache write multiplier, unknown model callback, and formatUsd', () => {
    const warned: string[] = [];
    const estimator = new CostEstimator({
      models: { 'custom-a': { input: 2, output: 10 } },
      costOverrides: { 'custom-b': { input: 1, output: 4 } },
      pricingUnit: 'per-1m',
      cacheDiscount: 0.9,
      cacheWriteMultiplier: 1.25,
      onUnknownModel: (m) => warned.push(m),
    });

    const estA = estimator.estimate(1_000_000, 500_000, 'custom-a', 200_000, 100_000);
    expect(estA.cachedInputTokens).toBe(200_000);
    expect(estA.cacheWriteInputTokens).toBe(100_000);
    expect(estA.totalCost).toBeGreaterThan(0);

    // Unknown model triggers callback once only
    estimator.estimate(1000, 1000, 'mystery-model');
    estimator.estimate(1000, 1000, 'mystery-model');
    expect(warned).toEqual(['mystery-model']);
    expect(estimator.estimate(1000, 0).model).toBe('default');
    expect(CostEstimator.formatUsd(0.04256)).toBe('$0.0426');
  });

  it('validates RateLimitGate options, transport storm thresholds, state reporting, and abort handling', async () => {
    expect(() => new RateLimitGate({ baseDelayMs: -1 })).toThrow(RangeError);
    expect(() => new RateLimitGate({ maxDelayMs: Number.NaN })).toThrow(RangeError);
    expect(() => new RateLimitGate({ backoffMultiplier: 0.5 })).toThrow(RangeError);
    expect(() => new RateLimitGate({ transportStormThreshold: 0 })).toThrow(RangeError);

    let now = 10_000;
    const gate = new RateLimitGate({
      baseDelayMs: 100,
      maxDelayMs: 250,
      backoffMultiplier: 2,
      transportStormThreshold: 3,
      now: () => now,
      sleep: async (ms) => { now += ms; },
    });

    expect(gate.getState()).toEqual({
      paused: false,
      remainingPauseMs: 0,
      consecutiveRateLimits: 0,
      consecutiveTransportFailures: 0,
    });
    expect(gate.recordRateLimit()).toBe(100);
    expect(gate.recordRateLimit()).toBe(200);
    expect(gate.recordRateLimit()).toBe(250); // Capped at maxDelayMs
    expect(gate.getRemainingPauseMs()).toBe(250);
    expect(gate.getState().paused).toBe(true);

    // Explicit retryAfterMs on transport failure triggers immediately even before storm threshold
    gate.reset();
    expect(gate.recordTransportFailure(150)).toBe(150);
    expect(gate.isPaused()).toBe(true);
    gate.recordSuccess();
    expect(gate.getState().consecutiveTransportFailures).toBe(0);

    // Pre-aborted signal rejects waitIfPaused
    const ac = new AbortController();
    ac.abort(new Error('stop'));
    await expect(gate.waitIfPaused(ac.signal)).rejects.toThrow('stop');
  });

  it('formats all AgentEvent types and writes/recovers cleanly in FileAgentLogSink', async () => {
    expect(formatAgentEvent({ type: 'text', text: '' })).toBeNull();
    expect(formatAgentEvent({ type: 'text', text: 'hi' })).toBe('hi');
    expect(formatAgentEvent({ type: 'thinking', text: '   ' })).toBeNull();
    expect(formatAgentEvent({ type: 'tool_start', name: 'Bash', args: { command: 'x'.repeat(150) } })).toContain('…');
    expect(formatAgentEvent({ type: 'tool_start', name: 'NoArgs', args: 'raw' })).toBe('[tool → NoArgs]\n');
    expect(formatAgentEvent({ type: 'tool_end', name: 'Bash', ok: true })).toBe('[tool ✓ Bash]\n');
    expect(formatAgentEvent({ type: 'raw', stream: 'stdout', text: 'out' })).toBe('out');
    expect(formatAgentEvent({ type: 'raw', stream: 'stderr', text: 'err' })).toBe('[stderr] err');

    const dir = await makeTempDir();
    const sink = new FileAgentLogSink(join(dir, 'logs'));
    const handle = await sink.start('...///', 'claude', { cwd: dir, prompt: 'p', model: 'm1' });
    handle.onEvent({ type: 'usage', usage: { input: 1, output: 1, model: 'm1' } });
    handle.onEvent({ type: 'text', text: 'hello\n' });
    await handle.finish(undefined, new Error('runner boom'));

    const meta = JSON.parse(await readFile(join(dir, 'logs', '_.meta.json'), 'utf8')) as Record<string, unknown>;
    expect(meta['status']).toBe('failed');
    expect(meta['error']).toBe('runner boom');
    expect(await readFile(join(dir, 'logs', '_.log'), 'utf8')).toBe('hello\n');

    // Unwritable path never throws
    const badPath = join(dir, 'blocker-file');
    await writeFile(badPath, 'not a dir');
    const badSink = new FileAgentLogSink(badPath);
    const badHandle = await badSink.start('id1', 'claude', { cwd: dir, prompt: 'p' });
    badHandle.onEvent({ type: 'text', text: 'x' });
    await expect(badHandle.finish(undefined, 'err-str')).resolves.toBeUndefined();
  });
});

describe('agent/internal/usage and copilot-usage reconciliation coverage', () => {
  it('reconciles multi-source usage, residual unknown buckets, contradictions, and CopilotCallUsage aliases', async () => {
    const models = new Map<string, Evidence>([
      ['m1', { input: 100, output: 20, cachedInput: 20 }],
    ]);
    const built = buildTokenUsage({ input: 150, output: 30, cachedInput: 20 }, models, 'm1', false);
    expect(built?.byModel?.['unknown']).toEqual({ input: 50, output: 10 });
    expect(built?.status).toBe('complete');

    // Contradictory complete sources degrade cleanly to partial retaining lower bounds
    const reconciled = reconcileTokenUsage(
      { input: 100, output: 20, model: 'm1', status: 'complete', byModel: { m1: { input: 100, output: 20 } } },
      { input: 150, output: 25, model: 'm2', status: 'complete', byModel: { m2: { input: 50, output: 5 } } },
    );
    expect(reconciled?.status).toBe('partial');
    expect(reconciled?.input).toBe(150);
    expect(reconciled?.output).toBe(25);

    // Estimated-only source stays estimated
    const estOnly = reconcileTokenUsage(
      { input: 40, output: 0, model: 'm', status: 'estimated' },
      null,
    );
    expect(estOnly?.status).toBe('estimated');
    expect(reconcileTokenUsage(null, undefined)).toBeNull();

    // CopilotCallUsage alias unification, covered exclusion, conversations, and snapshots
    expect(callAliases({
      model_call_id: 'mc1',
      requestId: 'rq1',
      github_request_id: 'gh1',
      accounting: { sourceSessionId: 's1', usageId: 'u1' },
    })).toHaveLength(4);

    const tracker = new CopilotCallUsage();
    tracker.observe({ model_call_id: 'mc1', inputTokens: 100, outputTokens: 20, model: 'gpt-5' }, 'gpt-5', 'usage', 'e1');
    tracker.observe({ requestId: 'rq1', inputTokens: 120, outputTokens: 25 }, 'gpt-5', 'usage', 'e2');
    // Merge the two aliases into one call
    tracker.observe({ model_call_id: 'mc1', requestId: 'rq1' }, 'gpt-5', 'identity');
    // Another call marked covered is excluded from totals
    tracker.observe({ requestId: 'rq-cov', inputTokens: 999, outputTokens: 99 }, 'gpt-5', 'usage', 'e3');
    tracker.observe({ requestId: 'rq-cov' }, 'gpt-5', 'covered');
    // Anonymous conversation & message & snapshot observations
    tracker.observe({ messageId: 'msg1', outputTokens: 15 }, 'gpt-5', 'message');
    tracker.observe({ inputTokens: 50, outputTokens: 10 }, 'gpt-5', 'usage', undefined, 'conv-1');
    tracker.observe({ inputTokens: 10, outputTokens: 5 }, 'gpt-5');

    const { aggregate } = tracker.totals();
    expect(aggregate.input).toBeGreaterThanOrEqual(120);
    expect(aggregate.input).toBeLessThan(999);

    // withCopilotUsageReceipt edge cases: empty file, oversized file, and post-exit read()
    if (process.platform !== 'win32') {
      const dir = await makeTempDir();
      let leakedRead!: () => Promise<string | undefined>;
      const emptyRes = await withCopilotUsageReceipt(async (r) => {
        leakedRead = r.read;
        return r.read(); // untouched 0-byte file -> undefined
      }, dir);
      expect(emptyRes).toBeUndefined();
      expect(await leakedRead()).toBeUndefined();

      const oversizedRes = await withCopilotUsageReceipt(async (r) => {
        await writeFile(r.path, 'x'.repeat(1024 * 1024 + 10));
        return r.read();
      }, dir);
      expect(oversizedRes).toBeUndefined();

      // Cleanup handles nested read-only subdir inside writableRoot
      await withCopilotUsageReceipt(async (r) => {
        const sub = join(r.writableRoot, 'locked');
        await mkdir(sub, { recursive: true });
        await writeFile(join(sub, 'a.txt'), 'hi');
        await chmod(sub, 0o500);
        return undefined;
      }, dir);
    }
  });
});
