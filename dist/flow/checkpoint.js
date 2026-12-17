/**
 * Filter a `FlowCheckpointSnapshot` by removing any execution IDs, step outputs,
 * and execution outputs whose path segments match `shouldInvalidateSegment`.
 *
 * Returns a new snapshot with `status` reset to `'running'` and `error` cleared
 * whenever any entry was invalidated (or when `resetStatus` is true).
 */
export function invalidateFlowSnapshot(snapshot, shouldInvalidateSegment, options) {
    const matchesExecutionId = (id) => id.split('/').some((seg) => shouldInvalidateSegment(seg));
    const filteredCompleted = snapshot.completedExecutionIds.filter((id) => !matchesExecutionId(id));
    const filteredOutputs = {};
    for (const [key, value] of Object.entries(snapshot.outputs)) {
        if (!matchesExecutionId(key)) {
            filteredOutputs[key] = value;
        }
    }
    const filteredExecOutputs = {};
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
    const changed = options?.forceResetStatus === true ||
        filteredCompleted.length !== snapshot.completedExecutionIds.length ||
        Object.keys(filteredOutputs).length !== Object.keys(snapshot.outputs).length ||
        Object.keys(filteredExecOutputs).length !== Object.keys(snapshot.executionOutputs).length ||
        metadataChanged;
    return {
        ...snapshot,
        completedExecutionIds: filteredCompleted,
        outputs: filteredOutputs,
        executionOutputs: filteredExecOutputs,
        ...(filteredMetadata !== undefined ? { metadata: filteredMetadata } : {}),
        status: changed ? 'running' : snapshot.status,
        error: changed ? undefined : snapshot.error,
        updatedAt: changed ? new Date().toISOString() : snapshot.updatedAt,
    };
}
//# sourceMappingURL=checkpoint.js.map