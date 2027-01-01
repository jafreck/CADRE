import { native, type NativeCancelToken, type NativeRateLimitGate } from '@cadre-dev/native';
import { AgentError, rethrowAgentError } from './errors.js';

export interface RateLimitGateOptions {
  readonly baseDelayMs?: number;
  readonly maxDelayMs?: number;
  readonly backoffMultiplier?: number;
  readonly transportStormThreshold?: number;
}

export interface RateLimitGateState {
  readonly paused: boolean;
  readonly remainingPauseMs: number;
  readonly consecutiveRateLimits: number;
  readonly consecutiveTransportFailures: number;
}

const NATIVE_GATE_MAP = new WeakMap<RateLimitGate, NativeRateLimitGate>();

/** @internal Extract underlying `NativeRateLimitGate` for `AgentRunner`. */
export function getNativeRateLimitGate(gate?: RateLimitGate): NativeRateLimitGate | undefined {
  return gate ? NATIVE_GATE_MAP.get(gate) : undefined;
}

/** @internal Wrap an existing `NativeRateLimitGate` returned from Rust `AgentRunner`. */
export function wrapNativeRateLimitGate(handle: NativeRateLimitGate): RateLimitGate {
  return new RateLimitGate({}, handle);
}

/**
 * Shared or per-adapter backoff pause coordinator backed by Rust `cadre-agent::RateLimitGate`.
 */
export class RateLimitGate {
  readonly #native: NativeRateLimitGate;

  constructor(options: RateLimitGateOptions = {}, _internalNative?: NativeRateLimitGate) {
    if (_internalNative) {
      this.#native = _internalNative;
      NATIVE_GATE_MAP.set(this, this.#native);
      return;
    }
    const wire: Record<string, unknown> = {
      ...(options.baseDelayMs !== undefined ? { baseDelayMs: options.baseDelayMs } : {}),
      ...(options.maxDelayMs !== undefined ? { maxDelayMs: options.maxDelayMs } : {}),
      ...(options.backoffMultiplier !== undefined
        ? { backoffMultiplier: options.backoffMultiplier }
        : {}),
      ...(options.transportStormThreshold !== undefined
        ? { transportStormThreshold: options.transportStormThreshold }
        : {}),
    };
    try {
      this.#native = new native.NativeRateLimitGate(wire);
    } catch (err) {
      rethrowAgentError(err);
    }
    NATIVE_GATE_MAP.set(this, this.#native);
  }

  async waitIfPaused(signal?: AbortSignal): Promise<number> {
    if (signal?.aborted) {
      throw new AgentError(
        'AGENT_CANCELLED',
        typeof signal.reason === 'string'
          ? signal.reason
          : signal.reason instanceof Error
            ? signal.reason.message
            : 'RateLimitGate wait aborted',
        { cause: signal.reason },
      );
    }

    let token: NativeCancelToken | null = null;
    let onAbort: (() => void) | undefined;
    if (signal) {
      token = new native.NativeCancelToken();
      onAbort = () => {
        const msg =
          typeof signal.reason === 'string'
            ? signal.reason
            : signal.reason instanceof Error
              ? signal.reason.message
              : 'RateLimitGate wait aborted';
        token?.cancel(msg);
      };
      signal.addEventListener('abort', onAbort, { once: true });
    }

    try {
      return await this.#native.waitIfPaused(token);
    } catch (err) {
      rethrowAgentError(err);
    } finally {
      if (signal && onAbort) {
        signal.removeEventListener('abort', onAbort);
      }
    }
  }

  recordRateLimit(retryAfterMs?: number): number {
    try {
      return this.#native.recordRateLimit(retryAfterMs ?? null);
    } catch (err) {
      rethrowAgentError(err);
    }
  }

  recordTransportFailure(retryAfterMs?: number): number {
    try {
      return this.#native.recordTransportFailure(retryAfterMs ?? null);
    } catch (err) {
      rethrowAgentError(err);
    }
  }

  recordSuccess(): void {
    this.#native.recordSuccess();
  }

  isPaused(): boolean {
    return this.#native.isPaused();
  }

  getRemainingPauseMs(): number {
    return this.#native.remainingPauseMs();
  }

  getState(): RateLimitGateState {
    try {
      return this.#native.state() as unknown as RateLimitGateState;
    } catch (err) {
      rethrowAgentError(err);
    }
  }

  reset(): void {
    this.#native.reset();
  }
}
