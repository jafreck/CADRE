import { parseCadreNativeError } from '@cadre-dev/native';
import { SandboxError, toSandboxError } from '../sandbox/errors.js';

/** Stable machine-readable error codes shared across Rust and Node bindings. */
export type AgentErrorCode =
  | 'AGENT_RATE_LIMITED'
  | 'AGENT_TRANSPORT_ERROR'
  | 'AGENT_AUTH_ERROR'
  | 'AGENT_CLI_ERROR'
  | 'AGENT_TIMEOUT'
  | 'AGENT_CANCELLED'
  | 'AGENT_PROTOCOL_ERROR'
  | 'AGENT_INVALID_CONFIG';

const VALID_AGENT_CODES = new Set<string>([
  'AGENT_RATE_LIMITED',
  'AGENT_TRANSPORT_ERROR',
  'AGENT_AUTH_ERROR',
  'AGENT_CLI_ERROR',
  'AGENT_TIMEOUT',
  'AGENT_CANCELLED',
  'AGENT_PROTOCOL_ERROR',
  'AGENT_INVALID_CONFIG',
]);

export interface AgentErrorOptions {
  readonly cause?: unknown;
  readonly retryAfterMs?: number;
  readonly meta?: Record<string, unknown>;
}

/**
 * Typed error raised by `@cadre-dev/framework/agent` with a stable `.code`
 * identifier preserved across the Rust N-API boundary.
 */
export class AgentError extends Error {
  readonly code: AgentErrorCode;
  readonly retryAfterMs?: number;
  readonly meta?: Record<string, unknown>;

  constructor(code: AgentErrorCode, message: string, options?: AgentErrorOptions) {
    super(message, options?.cause !== undefined ? { cause: options.cause } : undefined);
    this.name = 'AgentError';
    this.code = code;
    if (options?.retryAfterMs !== undefined) {
      this.retryAfterMs = options.retryAfterMs;
    }
    if (options?.meta !== undefined) {
      this.meta = options.meta;
    }
  }
}

/** Convert an unknown (or N-API encoded) error into a typed [`AgentError`] or [`SandboxError`]. */
export function toAgentError(
  error: unknown,
  fallbackCode: AgentErrorCode = 'AGENT_PROTOCOL_ERROR',
): AgentError | SandboxError {
  if (error instanceof AgentError || error instanceof SandboxError) {
    return error;
  }
  const parsed = parseCadreNativeError(error);
  if (parsed) {
    if (parsed.domain === 'sandbox') {
      return toSandboxError(error);
    }
    if (VALID_AGENT_CODES.has(parsed.code)) {
      const retryAfterMs =
        typeof parsed.meta?.retryAfterMs === 'number' ? parsed.meta.retryAfterMs : undefined;
      return new AgentError(parsed.code as AgentErrorCode, parsed.message, {
        cause: error,
        ...(retryAfterMs !== undefined ? { retryAfterMs } : {}),
        ...(parsed.meta ? { meta: parsed.meta } : {}),
      });
    }
  }
  const message = error instanceof Error ? error.message : String(error);
  return new AgentError(fallbackCode, message, { cause: error });
}

/** Decode and rethrow a native error as a typed [`AgentError`] or [`SandboxError`]. */
export function rethrowAgentError(error: unknown): never {
  throw toAgentError(error);
}
