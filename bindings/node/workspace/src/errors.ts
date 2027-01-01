import { parseCadreNativeError } from '@cadre-dev/native';

/** Stable machine-readable error codes shared across Rust, Node, and Python. */
export type WorkspaceErrorCode =
  | 'WORKSPACE_GIT_FAILED'
  | 'WORKSPACE_NOT_A_REPO'
  | 'WORKSPACE_INVALID_REF'
  | 'WORKSPACE_TAMPER_DETECTED'
  | 'WORKSPACE_COW_FAILED'
  | 'WORKSPACE_SEED_UNSAFE'
  | 'WORKSPACE_LOCK_FAILED'
  | 'WORKSPACE_IO_ERROR'
  | 'WORKSPACE_TIMEOUT'
  | 'WORKSPACE_CANCELLED'
  | 'SANDBOX_POLICY_DENIED'
  | 'SANDBOX_DRIVER_UNAVAILABLE'
  | 'SANDBOX_TIMEOUT'
  | 'SANDBOX_CANCELLED'
  | 'SANDBOX_PROCESS_FAILED'
  | 'SANDBOX_HELPER_MISSING';

const VALID_WORKSPACE_CODES = new Set<string>([
  'WORKSPACE_GIT_FAILED',
  'WORKSPACE_NOT_A_REPO',
  'WORKSPACE_INVALID_REF',
  'WORKSPACE_TAMPER_DETECTED',
  'WORKSPACE_COW_FAILED',
  'WORKSPACE_SEED_UNSAFE',
  'WORKSPACE_LOCK_FAILED',
  'WORKSPACE_IO_ERROR',
  'WORKSPACE_TIMEOUT',
  'WORKSPACE_CANCELLED',
  'SANDBOX_POLICY_DENIED',
  'SANDBOX_DRIVER_UNAVAILABLE',
  'SANDBOX_TIMEOUT',
  'SANDBOX_CANCELLED',
  'SANDBOX_PROCESS_FAILED',
  'SANDBOX_HELPER_MISSING',
]);

export interface WorkspaceErrorOptions {
  readonly cause?: unknown;
  readonly command?: string;
  readonly exitCode?: number;
  readonly stderr?: string;
  readonly meta?: Record<string, unknown>;
}

/**
 * Typed error raised by `@cadre-dev/workspace` with a stable `.code`
 * identifier and structured git diagnostics preserved across N-API.
 */
export class WorkspaceError extends Error {
  readonly code: WorkspaceErrorCode;
  readonly command?: string;
  readonly exitCode?: number;
  readonly stderr?: string;
  readonly meta?: Record<string, unknown>;

  constructor(code: WorkspaceErrorCode, message: string, options?: WorkspaceErrorOptions) {
    super(message, options?.cause !== undefined ? { cause: options.cause } : undefined);
    this.name = 'WorkspaceError';
    this.code = code;
    if (options?.command !== undefined) this.command = options.command;
    if (options?.exitCode !== undefined) this.exitCode = options.exitCode;
    if (options?.stderr !== undefined) this.stderr = options.stderr;
    if (options?.meta !== undefined) this.meta = options.meta;
  }
}

/** Convert an unknown (or N-API encoded) error into a typed [`WorkspaceError`]. */
export function toWorkspaceError(
  error: unknown,
  fallbackCode: WorkspaceErrorCode = 'WORKSPACE_IO_ERROR',
): WorkspaceError {
  if (error instanceof WorkspaceError) {
    return error;
  }
  const parsed = parseCadreNativeError(error);
  if (parsed && VALID_WORKSPACE_CODES.has(parsed.code)) {
    const meta = parsed.meta;
    return new WorkspaceError(parsed.code as WorkspaceErrorCode, parsed.message, {
      cause: error,
      ...(typeof meta?.command === 'string' ? { command: meta.command } : {}),
      ...(typeof meta?.exitCode === 'number' ? { exitCode: meta.exitCode } : {}),
      ...(typeof meta?.stderr === 'string' ? { stderr: meta.stderr } : {}),
      ...(meta ? { meta } : {}),
    });
  }
  const message = error instanceof Error ? error.message : String(error);
  return new WorkspaceError(fallbackCode, message, { cause: error });
}
