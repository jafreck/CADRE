import { describe, it, expect, vi } from 'vitest';
import {
  ProcessExecutionError,
  assertProcessSuccess,
  execOrThrow,
  type ProcessResult,
} from '../../src/runtime/commands/exec.js';
import { parseRetryAfterMs, classifyTransientFailure } from '../../src/runtime/backend/cli-runner.js';
import { CopilotBackend } from '../../src/runtime/backend/copilot-backend.js';
import { ClaudeBackend } from '../../src/runtime/backend/claude-backend.js';
import { RateLimitGate } from '../../src/runtime/launcher/rate-limit-gate.js';
import { AgentLauncher } from '../../src/runtime/launcher/agent-launcher.js';
import { RetryExecutor } from '../../src/runtime/retry/retry.js';

function makeLogger() {
  return { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };
}

describe('runtime consolidation extensions', () => {
  describe('ProcessExecutionError & execOrThrow', () => {
    it('preserves full stdout, stderr, exitCode, signal, timedOut, and cancelled fields', () => {
      const res: ProcessResult = {
        exitCode: 137,
        stdout: 'partial out',
        stderr: 'killed by signal',
        signal: 'SIGKILL',
        timedOut: true,
        cancelled: false,
        duration: 4200,
      };
      expect(() => assertProcessSuccess('cargo', ['build'], res)).toThrow(ProcessExecutionError);
      try {
        assertProcessSuccess('cargo', ['build'], res);
      } catch (err) {
        expect(err).toBeInstanceOf(ProcessExecutionError);
        const pe = err as ProcessExecutionError;
        expect(pe.command).toBe('cargo');
        expect(pe.args).toEqual(['build']);
        expect(pe.exitCode).toBe(137);
        expect(pe.signal).toBe('SIGKILL');
        expect(pe.timedOut).toBe(true);
        expect(pe.cancelled).toBe(false);
        expect(pe.duration).toBe(4200);
        expect(pe.stdout).toBe('partial out');
        expect(pe.stderr).toBe('killed by signal');
        expect(pe.result).toBe(res);
      }
    });

    it('throws ProcessExecutionError with cancelled=true when aborted', async () => {
      const ac = new AbortController();
      setTimeout(() => ac.abort(new Error('stop')), 25);
      await expect(
        execOrThrow(process.execPath, ['-e', 'setTimeout(() => {}, 5000)'], { signal: ac.signal }),
      ).rejects.toSatisfy((err: unknown) => err instanceof ProcessExecutionError && err.cancelled === true);
    });
  });

  describe('parseRetryAfterMs & classifyTransientFailure', () => {
    it('parses retry-after in hours, HTTP dates, and natural-language hints', () => {
      expect(parseRetryAfterMs('Rate limit hit. Try again in 2 hours')).toBe(7_200_000);
      expect(parseRetryAfterMs('retry-after: 45s')).toBe(45_000);
      expect(parseRetryAfterMs('retry-after-ms: 1500')).toBe(1500);

      const now = Date.UTC(2026, 0, 1, 12, 0, 0);
      expect(
        parseRetryAfterMs('Retry-After: Thu, 01 Jan 2026 12:01:30 GMT', () => now),
      ).toBe(90_000);
    });

    it('classifies GOAWAY and AI model gateway errors as transport failures', () => {
      expect(classifyTransientFailure('HTTP/2 GOAWAY frame received')).toEqual({ failureKind: 'transport' });
      expect(classifyTransientFailure('Failed to get response from the AI model')).toEqual({ failureKind: 'transport' });
    });
  });

  describe('RateLimitGate & AgentLauncher shared pacing', () => {
    it('supports custom backoffMultiplier, getState, waited ms, and transport retryAfterMs', async () => {
      let clock = 1000;
      const sleeps: number[] = [];
      const gate = new RateLimitGate({
        baseDelayMs: 1000,
        maxDelayMs: 60_000,
        backoffMultiplier: 3,
        transportStormThreshold: 3,
        now: () => clock,
        sleep: async (ms) => {
          sleeps.push(ms);
          clock += ms;
        },
      });

      // Explicit retryAfterMs on transport triggers immediate pause even below storm threshold
      expect(gate.recordTransportFailure(2500)).toBe(2500);
      expect(gate.getState()).toEqual({
        paused: true,
        remainingPauseMs: 2500,
        consecutiveRateLimits: 0,
        consecutiveTransportFailures: 1,
      });

      const waited = await gate.waitIfPaused();
      expect(waited).toBe(2500);
      expect(sleeps).toEqual([2500]);

      // Rate-limit backoff respects backoffMultiplier=3
      expect(gate.recordRateLimit()).toBe(1000);
      expect(gate.recordRateLimit()).toBe(3000);
      expect(gate.recordRateLimit()).toBe(9000);
    });

    it('serializes invocationDelayMs pacing across concurrent AgentLauncher calls', async () => {
      let clock = 0;
      const sleeps: number[] = [];
      const gate = new RateLimitGate({
        now: () => clock,
        sleep: async (ms) => {
          sleeps.push(ms);
          clock += ms;
        },
      });
      const backend = {
        name: 'stub',
        init: vi.fn().mockResolvedValue(undefined),
        invoke: vi.fn().mockResolvedValue({
          agent: 'test',
          success: true,
          exitCode: 0,
          timedOut: false,
          duration: 1,
          stdout: 'ok',
          stderr: '',
          tokenUsage: null,
          outputPath: '',
          outputExists: true,
        }),
      };

      const launcher = new AgentLauncher(
        { agent: { backend: 'stub' }, environment: { extraPath: [] } },
        makeLogger(),
        {
          backend,
          rateLimitGate: gate,
          invocationDelayMs: 500,
          now: () => clock,
          sleep: async (ms) => {
            sleeps.push(ms);
            clock += ms;
          },
        },
      );

      expect(launcher.getRateLimitGate()).toBe(gate);

      const inv = { agent: 'test', workItemId: 'w1', phase: 1, contextPath: '', outputPath: '' };
      const [r1, r2, r3] = await Promise.all([
        launcher.launchAgent(inv, '/tmp'),
        launcher.launchAgent(inv, '/tmp'),
        launcher.launchAgent(inv, '/tmp'),
      ]);

      expect(sleeps).toEqual([500, 500]);
      expect(clock).toBe(1000);
      expect(r1.queueDelayMs).toBeUndefined();
      expect(r2.queueDelayMs).toBe(500);
      expect(r3.queueDelayMs).toBe(500);
    });
  });

  describe('RetryExecutor independent infrastructure & logical retry budgets', () => {
    it('does not consume logical maxAttempts on infrastructure retries', async () => {
      const executor = new RetryExecutor(makeLogger());
      const sleeps: number[] = [];
      const onInfraRetry = vi.fn();
      const onRetry = vi.fn();
      let callCount = 0;

      const res = await executor.execute({
        maxAttempts: 2,
        maxInfraRetries: 4,
        baseDelayMs: 100,
        maxDelayMs: 500,
        isInfraFailure: (err) => String(err).includes('INFRA'),
        onInfraRetry,
        onRetry,
        sleep: async (ms) => { sleeps.push(ms); },
        fn: async (attempt) => {
          callCount += 1;
          if (callCount <= 3) throw new Error('INFRA: 503');
          if (attempt === 1) throw new Error('LOGICAL: bad output');
          return `ok-on-logical-${attempt}`;
        },
      });

      expect(res.success).toBe(true);
      expect(res.result).toBe('ok-on-logical-2');
      expect(res.attempts).toBe(2);
      expect(res.infraAttempts).toBe(3);
      expect(onInfraRetry).toHaveBeenCalledTimes(3);
      expect(onRetry).toHaveBeenCalledTimes(1);
      expect(sleeps).toHaveLength(4);
    });

    it('halts without invoking logical onExhausted when infra retry budget is exhausted', async () => {
      const executor = new RetryExecutor(makeLogger());
      const onExhausted = vi.fn();
      const cause = new Error('INFRA: persistent outage');

      const res = await executor.execute({
        maxAttempts: 3,
        maxInfraRetries: 2,
        isInfraFailure: () => true,
        onExhausted,
        sleep: async () => {},
        fn: async () => {
          throw cause;
        },
      });

      expect(res.success).toBe(false);
      expect(res.attempts).toBe(0);
      expect(res.infraAttempts).toBe(2);
      expect(res.cause).toBe(cause);
      expect(res.error).toBe(String(cause));
      expect(onExhausted).not.toHaveBeenCalled();
    });
  });

  describe('Backend extension options (constructor smoke checks)', () => {
    it('accepts structuredUsageOnly, excludedToolsFormat, and mcpConfigFormat options', () => {
      const copilot = new CopilotBackend(
        {
          agent: {
            backend: 'copilot',
            backends: {
              copilot: {
                effort: 'max',
                context: 'long_context',
                excludedToolsFormat: 'csv',
                structuredUsageOnly: true,
              },
            },
          },
          environment: { extraPath: [] },
        },
        makeLogger(),
      );
      const claude = new ClaudeBackend(
        {
          agent: {
            backend: 'claude',
            backends: {
              claude: {
                mcpConfigFormat: 'wrapped',
                strictMcpConfig: true,
                structuredUsageOnly: true,
              },
            },
          },
          environment: { extraPath: [] },
        },
        makeLogger(),
      );
      expect(copilot.name).toBe('copilot');
      expect(claude.name).toBe('claude');
    });
  });
});
