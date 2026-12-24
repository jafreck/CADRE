import type { FlowExecutionError, FlowFanOutJob } from './types.js';

export interface RetryStateMutableView {
  outputs: Record<string, unknown>;
  outputOwners: Map<string, string>;
  executionOutputs: Record<string, unknown>;
  executionOutputOrder: Map<string, number>;
  completedExecutionIds: Set<string>;
  failedExecutionIds: Set<string>;
  fanOuts: Map<string, readonly FlowFanOutJob[]>;
  hadError: boolean;
  lastError?: FlowExecutionError;
  terminalError?: FlowExecutionError;
}

export interface RetryStateSnapshot {
  outputs: Record<string, unknown>;
  outputOwners: Map<string, string>;
  executionOutputs: Record<string, unknown>;
  executionOutputOrder: Map<string, number>;
  completedExecutionIds: Set<string>;
  failedExecutionIds: Set<string>;
  hadError: boolean;
  lastError?: FlowExecutionError;
  terminalError?: FlowExecutionError;
}

export function isFanOutChild(
  state: Pick<RetryStateMutableView, 'fanOuts'>,
  executionId: string,
): boolean {
  return state.fanOuts.has(executionId.slice(0, executionId.lastIndexOf('/')));
}

export function joinFanOut(
  state: Pick<RetryStateMutableView, 'fanOuts' | 'executionOutputs'>,
  executionId: string,
): Record<string, unknown> {
  return Object.fromEntries(
    state.fanOuts.get(executionId)!.map(({ key }) => [key, state.executionOutputs[`${executionId}/${key}`]]),
  );
}

export function captureRetryState(state: RetryStateMutableView): RetryStateSnapshot {
  return {
    outputs: { ...state.outputs },
    outputOwners: new Map(state.outputOwners),
    executionOutputs: { ...state.executionOutputs },
    executionOutputOrder: new Map(state.executionOutputOrder),
    completedExecutionIds: new Set(state.completedExecutionIds),
    failedExecutionIds: new Set(state.failedExecutionIds),
    hadError: state.hadError,
    lastError: state.lastError,
    terminalError: state.terminalError,
  };
}

export function restoreRetryState(
  state: RetryStateMutableView,
  snapshot: RetryStateSnapshot,
  executionId: string,
): void {
  const prefix = `${executionId}/`;
  const isAttemptLocal = (id: string): boolean => id === executionId || id.startsWith(prefix);
  const affectedStepIds = new Set<string>();

  for (const id of [
    ...state.completedExecutionIds,
    ...state.failedExecutionIds,
    ...Object.keys(state.executionOutputs),
    ...snapshot.completedExecutionIds,
    ...snapshot.failedExecutionIds,
    ...Object.keys(snapshot.executionOutputs),
  ]) {
    if (isAttemptLocal(id) && !isFanOutChild(state, id)) {
      const stepId = id.split('/').at(-1);
      if (stepId) affectedStepIds.add(stepId);
    }
  }

  for (const id of [...state.completedExecutionIds]) {
    if (isAttemptLocal(id)) state.completedExecutionIds.delete(id);
  }
  for (const id of snapshot.completedExecutionIds) {
    if (isAttemptLocal(id)) state.completedExecutionIds.add(id);
  }
  for (const id of [...state.failedExecutionIds]) {
    if (isAttemptLocal(id)) state.failedExecutionIds.delete(id);
  }
  for (const id of snapshot.failedExecutionIds) {
    if (isAttemptLocal(id)) state.failedExecutionIds.add(id);
  }
  for (const id of Object.keys(state.executionOutputs)) {
    if (isAttemptLocal(id)) {
      delete state.executionOutputs[id];
      state.executionOutputOrder.delete(id);
    }
  }
  for (const [id, output] of Object.entries(snapshot.executionOutputs)) {
    if (isAttemptLocal(id)) {
      state.executionOutputs[id] = output;
      const order = snapshot.executionOutputOrder.get(id);
      if (order !== undefined) state.executionOutputOrder.set(id, order);
    }
  }

  for (const stepId of affectedStepIds) {
    const currentOwner = state.outputOwners.get(stepId);
    if (currentOwner && !isAttemptLocal(currentOwner)) continue;
    const snapshotOwner = snapshot.outputOwners.get(stepId);
    if (snapshotOwner && Object.prototype.hasOwnProperty.call(snapshot.outputs, stepId)) {
      state.outputs[stepId] = snapshot.outputs[stepId];
      state.outputOwners.set(stepId, snapshotOwner);
    } else {
      const survivingOwner = [...state.completedExecutionIds]
        .filter(
          (id) =>
            id.split('/').at(-1) === stepId &&
            !isFanOutChild(state, id) &&
            Object.hasOwn(state.executionOutputs, id),
        )
        .sort(
          (left, right) =>
            (state.executionOutputOrder.get(right) ?? 0) - (state.executionOutputOrder.get(left) ?? 0),
        )[0];
      if (survivingOwner) {
        state.outputs[stepId] = state.executionOutputs[survivingOwner];
        state.outputOwners.set(stepId, survivingOwner);
      } else {
        delete state.outputs[stepId];
        state.outputOwners.delete(stepId);
      }
    }
  }

  state.hadError = snapshot.hadError || state.failedExecutionIds.size > 0;
  if (state.lastError && isAttemptLocal(state.lastError.executionId)) {
    state.lastError = snapshot.lastError;
  }
  if (state.terminalError && isAttemptLocal(state.terminalError.executionId)) {
    state.terminalError = snapshot.terminalError;
  }
}
