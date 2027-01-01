import { native } from '@cadre-dev/native';
import { GraphError, rethrowGraphError } from './errors.js';
import type { GraphCheckpoint, GraphDefinition } from './types.js';
import { serializeGraphDefinition } from './serialize.js';

export const CHECKPOINT_SCHEMA_VERSION = 1 as const;

export function isValidSegment(value: unknown): value is string {
  return typeof value === 'string' && native.isValidGraphSegment(value);
}

/** Validate and deep-clone finite plain JSON data (rejecting NaN, Infinity, cycles, and class instances). */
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
    throw new GraphError('Checkpoint payload must be finite JSON data', {
      code: 'GRAPH_NON_FINITE_VALUE',
    });
  }
  ancestors.add(value);
  try {
    if (Array.isArray(value)) {
      return value.map((item) => cloneJsonData(item, ancestors)) as unknown as T;
    }
    const proto = Object.getPrototypeOf(value);
    if (proto !== Object.prototype && proto !== null) {
      throw new GraphError('Checkpoint payload must be plain JSON data', {
        code: 'GRAPH_NON_FINITE_VALUE',
      });
    }
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
      if (k === '__proto__') {
        throw new GraphError("Checkpoint payload may not contain '__proto__' key", {
          code: 'GRAPH_INVALID_SEGMENT',
        });
      }
      out[k] = cloneJsonData(v, ancestors);
    }
    return out as T;
  } finally {
    ancestors.delete(value);
  }
}

/** Best-effort conversion to finite plain JSON; returns `undefined` for non-JSON JS objects (Map, class instances, etc.). */
export function tryCloneFiniteJson(value: unknown): unknown {
  if (value === undefined) return undefined;
  try {
    return cloneJsonData(value);
  } catch {
    return undefined;
  }
}

/** Validate structural compatibility between a `GraphDefinition` and a v1 `GraphCheckpoint`. */
export function validateCheckpoint<TContext>(
  definition: GraphDefinition<TContext>,
  snapshot: GraphCheckpoint,
): void {
  try {
    native.validateGraphCheckpoint(
      serializeGraphDefinition(definition),
      snapshot as unknown as Record<string, unknown>,
    );
  } catch (err) {
    rethrowGraphError(err);
  }
}

export interface InvalidateCheckpointOptions {
  readonly shouldInvalidateMetadataKey?: (key: string) => boolean;
  readonly forceResetStatus?: boolean;
}

/**
 * Prune any node states, outputs, control decisions, and manifests whose execution path
 * contains a segment matching `shouldInvalidateSegment` (backed by Rust `cadre-graph`).
 */
export function invalidateCheckpoint(
  snapshot: GraphCheckpoint,
  shouldInvalidateSegment: (segment: string) => boolean,
  options?: InvalidateCheckpointOptions,
): GraphCheckpoint {
  const allSegments = new Set<string>();
  const collectPaths = (record: Readonly<Record<string, unknown>> | undefined) => {
    if (!record) return;
    for (const path of Object.keys(record)) {
      for (const seg of path.split('/')) {
        if (shouldInvalidateSegment(seg)) {
          allSegments.add(seg);
        }
      }
    }
  };
  collectPaths(snapshot.nodeStates);
  collectPaths(snapshot.outputs);
  collectPaths(snapshot.decisions);
  collectPaths(snapshot.manifests);

  let metadataKeys: string[] | null = null;
  if (snapshot.metadata && options?.shouldInvalidateMetadataKey) {
    metadataKeys = Object.keys(snapshot.metadata).filter((k) =>
      options.shouldInvalidateMetadataKey!(k),
    );
  }

  try {
    return native.invalidateGraphCheckpoint(
      snapshot as unknown as Record<string, unknown>,
      [...allSegments],
      metadataKeys,
      options?.forceResetStatus ?? false,
      new Date().toISOString(),
    ) as unknown as GraphCheckpoint;
  } catch (err) {
    rethrowGraphError(err);
  }
}
