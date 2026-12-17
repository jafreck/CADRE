import type { FlowCheckpointSnapshot } from './types.js';
/**
 * Filter a `FlowCheckpointSnapshot` by removing any execution IDs, step outputs,
 * and execution outputs whose path segments match `shouldInvalidateSegment`.
 *
 * Returns a new snapshot with `status` reset to `'running'` and `error` cleared
 * whenever any entry was invalidated (or when `resetStatus` is true).
 */
export declare function invalidateFlowSnapshot<TContext = Record<string, unknown>>(snapshot: FlowCheckpointSnapshot<TContext>, shouldInvalidateSegment: (segment: string) => boolean, options?: {
    /** Optional predicate to also prune entries from `snapshot.metadata`. */
    shouldInvalidateMetadataKey?: (key: string) => boolean;
    /** Force status reset to `'running'` even if no entries matched. Defaults to `false`. */
    forceResetStatus?: boolean;
}): FlowCheckpointSnapshot<TContext>;
//# sourceMappingURL=checkpoint.d.ts.map