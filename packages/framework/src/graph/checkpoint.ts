/**
 * Prefix-tree checkpoint validation and invalidation helpers.
 *
 * @module graph/checkpoint
 */

import type { GraphCheckpoint } from './types.js';

export function isValidSegment(value: unknown): value is string {
  return (
    typeof value === 'string'
    && value.length > 0
    && value !== '.'
    && value !== '..'
    && value !== '__proto__'
    && !/[\/\\\0]/.test(value)
  );
}

export function assertValidSegment(value: string, context: string): void {
  if (!isValidSegment(value)) {
    throw new Error(`Invalid graph path segment '${value}' (${context})`);
  }
}

export function cloneJsonData<T>(value: T, ancestors = new Set<object>()): T {
  if (
    value === null
    || typeof value === 'string'
    || typeof value === 'boolean'
    || (typeof value === 'number' && Number.isFinite(value))
  ) {
    return value;
  }
  if (typeof value !== 'object' || ancestors.has(value)) {
    throw new Error('Checkpoint manifest must be finite JSON data');
  }
  ancestors.add(value);
  try {
    if (Array.isArray(value)) {
      return value.map((item) => cloneJsonData(item, ancestors)) as unknown as T;
    }
    const proto = Object.getPrototypeOf(value);
    if (proto !== Object.prototype && proto !== null) {
      throw new Error('Checkpoint manifest must be plain JSON data');
    }
    return Object.fromEntries(
      Object.entries(value as Record<string, unknown>).map(([k, v]) => [k, cloneJsonData(v, ancestors)]),
    ) as T;
  } finally {
    ancestors.delete(value);
  }
}

export interface InvalidateCheckpointOptions {
  readonly shouldInvalidateMetadataKey?: (key: string) => boolean;
  readonly forceResetStatus?: boolean;
}

/**
 * Prune any completed outputs and control decisions whose execution path
 * contains a segment matching `shouldInvalidateSegment` (and any descendants).
 */
export function invalidateCheckpoint(
  snapshot: GraphCheckpoint,
  shouldInvalidateSegment: (segment: string) => boolean,
  options?: InvalidateCheckpointOptions,
): GraphCheckpoint {
  const matches = (path: string): boolean => path.split('/').some((seg) => shouldInvalidateSegment(seg));

  const outputs: Record<string, unknown> = {};
  for (const [path, value] of Object.entries(snapshot.outputs)) {
    if (!matches(path)) outputs[path] = value;
  }

  const decisions: Record<string, unknown> = {};
  for (const [path, value] of Object.entries(snapshot.decisions)) {
    if (!matches(path)) decisions[path] = value;
  }

  let metadata = snapshot.metadata ? { ...snapshot.metadata } : undefined;
  let metadataChanged = false;
  if (metadata && options?.shouldInvalidateMetadataKey) {
    for (const key of Object.keys(metadata)) {
      if (options.shouldInvalidateMetadataKey(key)) {
        delete metadata[key];
        metadataChanged = true;
      }
    }
  }

  const changed =
    options?.forceResetStatus === true
    || Object.keys(outputs).length !== Object.keys(snapshot.outputs).length
    || Object.keys(decisions).length !== Object.keys(snapshot.decisions).length
    || metadataChanged;

  return {
    ...snapshot,
    outputs,
    decisions,
    ...(metadata !== undefined ? { metadata } : {}),
    status: changed ? 'running' : snapshot.status,
    error: changed ? undefined : snapshot.error,
    updatedAt: changed ? new Date().toISOString() : snapshot.updatedAt,
  };
}
