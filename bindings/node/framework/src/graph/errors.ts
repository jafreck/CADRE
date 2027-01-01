import { parseCadreNativeError } from '@cadre-dev/native';
import type { LoopResult } from './types.js';

/** Stable machine-readable error codes emitted by `cadre-graph` and `@cadre-dev/framework/graph`. */
export type GraphErrorCode =
  | 'GRAPH_CYCLE'
  | 'GRAPH_INVALID_DEFINITION'
  | 'GRAPH_DUPLICATE_NODE'
  | 'GRAPH_UNKNOWN_DEPENDENCY'
  | 'GRAPH_INVALID_LANE'
  | 'GRAPH_INVALID_SLOTS'
  | 'GRAPH_INVALID_SEGMENT'
  | 'GRAPH_CHECKPOINT_MISMATCH'
  | 'GRAPH_NON_FINITE_VALUE'
  | 'GRAPH_CONVERGENCE_FAILED'
  | 'GRAPH_TIMEOUT'
  | 'GRAPH_CANCELLED'
  | 'GRAPH_NODE_FAILED'
  | 'GRAPH_ENGINE_PROTOCOL';

const VALID_GRAPH_CODES = new Set<string>([
  'GRAPH_CYCLE',
  'GRAPH_INVALID_DEFINITION',
  'GRAPH_DUPLICATE_NODE',
  'GRAPH_UNKNOWN_DEPENDENCY',
  'GRAPH_INVALID_LANE',
  'GRAPH_INVALID_SLOTS',
  'GRAPH_INVALID_SEGMENT',
  'GRAPH_CHECKPOINT_MISMATCH',
  'GRAPH_NON_FINITE_VALUE',
  'GRAPH_CONVERGENCE_FAILED',
  'GRAPH_TIMEOUT',
  'GRAPH_CANCELLED',
  'GRAPH_NODE_FAILED',
  'GRAPH_ENGINE_PROTOCOL',
]);

export interface GraphErrorOptions {
  readonly code?: GraphErrorCode;
  readonly graphId?: string;
  readonly nodeId?: string;
  readonly executionPath?: string;
  readonly cause?: unknown;
  readonly causes?: readonly GraphError[];
}

/**
 * Genuine JavaScript `Error` subclass carrying stable `.code`, `.executionPath`,
 * `.causes`, and original JS `cause` + stack trace.
 */
export class GraphError extends Error {
  readonly code: GraphErrorCode;
  readonly graphId: string;
  readonly nodeId: string;
  readonly executionPath: string;
  readonly causes: readonly GraphError[];

  constructor(message: string, options: GraphErrorOptions = {}) {
    super(message, options.cause !== undefined ? { cause: options.cause } : undefined);
    this.name = 'GraphError';
    this.code = options.code ?? 'GRAPH_NODE_FAILED';
    this.graphId = options.graphId ?? '';
    this.nodeId = options.nodeId ?? '';
    this.executionPath = options.executionPath ?? '';
    this.causes = options.causes
      ? [...options.causes]
      : options.cause instanceof GraphError
        ? [options.cause]
        : [];
  }
}

export class GraphCycleError extends GraphError {
  constructor(message: string, options: Omit<GraphErrorOptions, 'code'> = {}) {
    super(message, { ...options, code: 'GRAPH_CYCLE' });
    this.name = 'GraphCycleError';
  }
}

export class GraphTimeoutError extends GraphError {
  constructor(message: string, options: Omit<GraphErrorOptions, 'code'> = {}) {
    super(message, { ...options, code: 'GRAPH_TIMEOUT' });
    this.name = 'GraphTimeoutError';
  }
}

export class GraphLoopExhaustionError extends GraphError {
  readonly result?: LoopResult;

  constructor(
    message: string,
    options: Omit<GraphErrorOptions, 'code'> & { readonly result?: LoopResult } = {},
  ) {
    super(message, { ...options, code: 'GRAPH_CONVERGENCE_FAILED' });
    this.name = 'GraphLoopExhaustionError';
    if (options.result !== undefined) {
      this.result = options.result;
    }
  }
}

export function isValidGraphErrorCode(code: string): code is GraphErrorCode {
  return VALID_GRAPH_CODES.has(code);
}

/** Decode a Rust N-API error or unknown JS error into a typed [`GraphError`] subclass. */
export function toGraphError(
  error: unknown,
  context?: {
    readonly graphId?: string;
    readonly nodeId?: string;
    readonly executionPath?: string;
    readonly fallbackCode?: GraphErrorCode;
  },
): GraphError {
  if (error instanceof GraphError) {
    return error;
  }

  const parsed = parseCadreNativeError(error);
  if (parsed && isValidGraphErrorCode(parsed.code)) {
    const opts: GraphErrorOptions = {
      code: parsed.code,
      graphId: context?.graphId,
      nodeId: context?.nodeId,
      executionPath: context?.executionPath,
      cause: error,
    };
    if (parsed.code === 'GRAPH_CYCLE') {
      return new GraphCycleError(parsed.message, opts);
    }
    if (parsed.code === 'GRAPH_TIMEOUT') {
      return new GraphTimeoutError(parsed.message, opts);
    }
    if (parsed.code === 'GRAPH_CONVERGENCE_FAILED') {
      return new GraphLoopExhaustionError(parsed.message, opts);
    }
    return new GraphError(parsed.message, opts);
  }

  const message = error instanceof Error ? error.message : String(error);
  return new GraphError(message, {
    code: context?.fallbackCode ?? 'GRAPH_NODE_FAILED',
    graphId: context?.graphId,
    nodeId: context?.nodeId,
    executionPath: context?.executionPath,
    cause: error,
  });
}

export function rethrowGraphError(error: unknown): never {
  throw toGraphError(error);
}
