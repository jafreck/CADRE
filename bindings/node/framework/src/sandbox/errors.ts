import { parseCadreNativeError } from '@cadre-dev/native';

/** Stable machine-readable error codes shared across Rust, Node, and Python. */
export type SandboxErrorCode =
  | 'SANDBOX_POLICY_DENIED'
  | 'SANDBOX_DRIVER_UNAVAILABLE'
  | 'SANDBOX_TIMEOUT'
  | 'SANDBOX_CANCELLED'
  | 'SANDBOX_PROCESS_FAILED'
  | 'SANDBOX_HELPER_MISSING';

const VALID_SANDBOX_CODES = new Set<string>([
  'SANDBOX_POLICY_DENIED',
  'SANDBOX_DRIVER_UNAVAILABLE',
  'SANDBOX_TIMEOUT',
  'SANDBOX_CANCELLED',
  'SANDBOX_PROCESS_FAILED',
  'SANDBOX_HELPER_MISSING',
]);

export interface SandboxErrorOptions {
  readonly cause?: unknown;
  readonly cancelReason?: unknown;
  readonly meta?: Record<string, unknown>;
}

/**
 * Typed error raised by `@cadre-dev/framework/sandbox` with a stable `.code`
 * identifier preserved across the Rust N-API boundary.
 */
export class SandboxError extends Error {
  readonly code: SandboxErrorCode;
  readonly cancelReason?: unknown;
  readonly meta?: Record<string, unknown>;

  constructor(code: SandboxErrorCode, message: string, options?: SandboxErrorOptions) {
    super(message, options?.cause !== undefined ? { cause: options.cause } : undefined);
    this.name = 'SandboxError';
    this.code = code;
    if (options?.cancelReason !== undefined) {
      this.cancelReason = options.cancelReason;
    }
    if (options?.meta !== undefined) {
      this.meta = options.meta;
    }
  }
}

/** Convert an unknown (or N-API encoded) error into a typed [`SandboxError`]. */
export function toSandboxError(error: unknown, fallbackCode: SandboxErrorCode = 'SANDBOX_PROCESS_FAILED'): SandboxError {
  if (error instanceof SandboxError) {
    return error;
  }
  const parsed = parseCadreNativeError(error);
  if (parsed && VALID_SANDBOX_CODES.has(parsed.code)) {
    return new SandboxError(parsed.code as SandboxErrorCode, parsed.message, {
      cause: error,
      ...(parsed.meta ? { meta: parsed.meta } : {}),
    });
  }
  const message = error instanceof Error ? error.message : String(error);
  return new SandboxError(fallbackCode, message, { cause: error });
}

/** Decode and rethrow a native error as a typed [`SandboxError`]. */
export function rethrowSandboxError(error: unknown): never {
  throw toSandboxError(error);
}
