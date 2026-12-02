import { describe, expect, it } from 'vitest';
import {
  FlowRunner,
  defineFlow,
  invalidateFlowSnapshot,
  step,
  type FlowCheckpointAdapter,
  type FlowCheckpointSnapshot,
} from '@cadre-dev/framework/flow';

describe('FlowCheckpointSnapshot metadata & invalidateFlowSnapshot', () => {
  it('preserves consumer-owned snapshot.metadata across FlowRunner load and save cycles', async () => {
    let stored: FlowCheckpointSnapshot<Record<string, unknown>> | null = {
      flowId: 'meta-flow',
      status: 'running',
      startedAt: '2026-01-01T00:00:00.000Z',
      updatedAt: '2026-01-01T00:00:00.000Z',
      completedExecutionIds: ['meta-flow/step-1'],
      outputs: { 'step-1': 'cached' },
      executionOutputs: { 'meta-flow/step-1': 'cached' },
      metadata: { cursor: { phase5: 2 }, owner: 'aamf' },
    };

    const adapter: FlowCheckpointAdapter<Record<string, unknown>> = {
      load: () => stored,
      save: (snap) => { stored = snap; },
    };

    const flow = defineFlow('meta-flow', [
      step({ id: 'step-1', run: () => 're-ran' }),
      step({ id: 'step-2', run: () => 'second' }),
    ]);

    const result = await new FlowRunner().run(flow, {}, { checkpoint: adapter });
    expect(result.status).toBe('completed');
    expect(result.outputs['step-1']).toBe('cached');
    expect(result.outputs['step-2']).toBe('second');
    expect(stored?.metadata).toEqual({ cursor: { phase5: 2 }, owner: 'aamf' });
  });

  it('invalidates matching execution IDs, outputs, and metadata keys and resets status', () => {
    const snapshot: FlowCheckpointSnapshot<Record<string, unknown>> = {
      flowId: 'mig',
      status: 'completed',
      startedAt: '2026-01-01T00:00:00.000Z',
      updatedAt: '2026-01-01T00:00:00.000Z',
      completedExecutionIds: ['mig/phase-1', 'mig/phase-2', 'mig/phase-3/sub'],
      outputs: { 'phase-1': 1, 'phase-2': 2, 'phase-3': 3 },
      executionOutputs: { 'mig/phase-1': 1, 'mig/phase-2': 2, 'mig/phase-3/sub': 3 },
      metadata: { 'phase-1': 'keep', 'phase-2': 'drop', 'phase-3': 'drop' },
      error: 'old error',
    };

    const invalidated = invalidateFlowSnapshot(
      snapshot,
      (seg) => seg === 'phase-2' || seg === 'phase-3',
      { shouldInvalidateMetadataKey: (k) => k === 'phase-2' || k === 'phase-3' },
    );

    expect(invalidated.completedExecutionIds).toEqual(['mig/phase-1']);
    expect(invalidated.outputs).toEqual({ 'phase-1': 1 });
    expect(invalidated.executionOutputs).toEqual({ 'mig/phase-1': 1 });
    expect(invalidated.metadata).toEqual({ 'phase-1': 'keep' });
    expect(invalidated.status).toBe('running');
    expect(invalidated.error).toBeUndefined();
  });
});
