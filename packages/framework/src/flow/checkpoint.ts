import type { FlowCheckpointSnapshot } from './types.js';

/**
 * Filter a `FlowCheckpointSnapshot` by removing any execution IDs, step outputs,
 * and execution outputs whose path segments match `shouldInvalidateSegment`.
 * A matching fan-out or child invalidates the entire group and its manifest.
 *
 * Returns a new snapshot with `status` reset to `'running'` and `error` cleared
 * whenever any entry was invalidated (or when `resetStatus` is true).
 */
export function invalidateFlowSnapshot<TContext = Record<string, unknown>>(
  snapshot: FlowCheckpointSnapshot<TContext>,
  shouldInvalidateSegment: (segment: string) => boolean,
  options?: {
    /** Optional predicate to also prune entries from `snapshot.metadata`. */
    shouldInvalidateMetadataKey?: (key: string) => boolean;
    /** Force status reset to `'running'` even if no entries matched. Defaults to `false`. */
    forceResetStatus?: boolean;
  },
): FlowCheckpointSnapshot<TContext> {
  const matchesSegment = (id: string): boolean =>
    id.split('/').some((seg) => shouldInvalidateSegment(seg));
  const invalidatedGroups = new Set<string>();
  const invalidatedJoins = new Set<string>();
  const fanOuts = snapshot.fanOuts && Object.fromEntries(Object.entries(snapshot.fanOuts).filter(([id, jobs]) => {
    if (!matchesSegment(id) && !jobs.some(job => shouldInvalidateSegment(job.key))) return true;
    invalidatedGroups.add(id);
    invalidatedJoins.add(id.slice(id.lastIndexOf('/') + 1));
    return false;
  }));
  const matchesExecutionId = (id: string): boolean =>
    matchesSegment(id) || invalidatedGroups.has(id) || invalidatedGroups.has(id.slice(0, id.lastIndexOf('/')));
  const joinOwners = new Map<string, string>();
  if (snapshot.fanOuts && invalidatedJoins.size > 0) {
    for (const id of snapshot.completedExecutionIds) {
      const end = id.lastIndexOf('/');
      const stepId = id.slice(end + 1);
      if (invalidatedJoins.has(stepId) && !Object.hasOwn(snapshot.fanOuts, id.slice(0, end))) {
        joinOwners.set(stepId, id);
      }
    }
  }

  const filteredCompleted = snapshot.completedExecutionIds.filter((id) => !matchesExecutionId(id));

  const filteredOutputs: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(snapshot.outputs)) {
    if (!matchesSegment(key) && !invalidatedGroups.has(joinOwners.get(key) ?? '')) {
      filteredOutputs[key] = value;
    }
  }

  const filteredExecOutputs: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(snapshot.executionOutputs)) {
    if (!matchesExecutionId(key)) {
      filteredExecOutputs[key] = value;
    }
  }

  let filteredMetadata = snapshot.metadata ? { ...snapshot.metadata } : undefined;
  let metadataChanged = false;
  if (filteredMetadata && options?.shouldInvalidateMetadataKey) {
    for (const key of Object.keys(filteredMetadata)) {
      if (options.shouldInvalidateMetadataKey(key)) {
        delete filteredMetadata[key];
        metadataChanged = true;
      }
    }
  }

  const changed =
    options?.forceResetStatus === true ||
    filteredCompleted.length !== snapshot.completedExecutionIds.length ||
    Object.keys(filteredOutputs).length !== Object.keys(snapshot.outputs).length ||
    Object.keys(filteredExecOutputs).length !== Object.keys(snapshot.executionOutputs).length ||
    invalidatedGroups.size > 0 ||
    metadataChanged;

  return {
    ...snapshot,
    completedExecutionIds: filteredCompleted,
    outputs: filteredOutputs,
    executionOutputs: filteredExecOutputs,
    ...(fanOuts !== undefined ? { fanOuts } : {}),
    ...(filteredMetadata !== undefined ? { metadata: filteredMetadata } : {}),
    status: changed ? 'running' : snapshot.status,
    error: changed ? undefined : snapshot.error,
    updatedAt: changed ? new Date().toISOString() : snapshot.updatedAt,
  };
}
