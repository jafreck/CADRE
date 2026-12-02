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

  it('omits context from checkpoints by default (serializeContext=false) and preserves live context on resume', async () => {
    const snapshots: FlowCheckpointSnapshot<{ service: () => string; tag: string }>[] = [];
    const liveService = () => 'live';
    const stored: FlowCheckpointSnapshot<{ service: () => string; tag: string }> = {
      flowId: 'ctx-default',
      status: 'running',
      startedAt: '2026-01-01T00:00:00.000Z',
      updatedAt: '2026-01-01T00:00:00.000Z',
      completedExecutionIds: ['ctx-default/step-1'],
      outputs: { 'step-1': 'cached' },
      executionOutputs: { 'ctx-default/step-1': 'cached' },
      context: { service: () => 'stale', tag: 'stale' },
    };

    const adapter: FlowCheckpointAdapter<{ service: () => string; tag: string }> = {
      load: () => stored,
      save: (snap) => { snapshots.push(snap); },
    };

    const flow = defineFlow<{ service: () => string; tag: string }>('ctx-default', [
      step({ id: 'step-1', run: () => 're-ran' }),
      step({ id: 'step-2', run: (ctx) => `${ctx.context.service()}:${ctx.context.tag}` }),
    ]);

    const result = await new FlowRunner<{ service: () => string; tag: string }>().run(
      flow,
      { service: liveService, tag: 'fresh' },
      { checkpoint: adapter },
    );

    expect(result.outputs['step-2']).toBe('live:fresh');
    expect(snapshots.every((s) => s.context === undefined)).toBe(true);
  });

  it('persists and restores context when serializeContext is enabled', async () => {
    let saved: FlowCheckpointSnapshot<{ count: number }> | null = null;
    const adapter: FlowCheckpointAdapter<{ count: number }> = {
      load: () => saved,
      save: (snap) => { saved = snap; },
    };

    const flow = defineFlow<{ count: number }>('ctx-opt-in', [
      step({
        id: 'step-1',
        run: (ctx) => {
          ctx.context.count += 10;
          return ctx.context.count;
        },
      }),
      step({
        id: 'step-2',
        run: (ctx) => {
          if (ctx.context.count === 10) {
            throw new Error('fail first run');
          }
          return ctx.context.count;
        },
      }),
    ]);

    await expect(
      new FlowRunner<{ count: number }>().run(flow, { count: 0 }, { checkpoint: adapter, serializeContext: true }),
    ).rejects.toThrow('fail first run');

    expect(saved?.context).toEqual({ count: 10 });

    // Simulate second run where step-2 reads restored count
    const flow2 = defineFlow<{ count: number }>('ctx-opt-in', [
      step({ id: 'step-1', run: () => 999 }),
      step({ id: 'step-2', run: (ctx) => ctx.context.count + 5 }),
    ]);

    const resumed = await new FlowRunner<{ count: number }>().run(
      flow2,
      { count: 0 },
      { checkpoint: adapter, serializeContext: true },
    );
    expect(resumed.outputs['step-1']).toBe(10);
    expect(resumed.outputs['step-2']).toBe(15);
  });

  it('exposes getCheckpointMetadata and setCheckpointMetadata on FlowExecutionContext across resume', async () => {
    let stored: FlowCheckpointSnapshot<Record<string, unknown>> | null = null;
    const adapter: FlowCheckpointAdapter<Record<string, unknown>> = {
      load: () => stored,
      save: (snap) => { stored = snap; },
    };

    let shouldFail = true;
    const flow = defineFlow('meta-ctx', [
      step({
        id: 'step-1',
        run: (ctx) => {
          ctx.setCheckpointMetadata('cursor', 42);
          return 'ok';
        },
      }),
      step({
        id: 'step-2',
        run: (ctx) => {
          if (shouldFail) {
            shouldFail = false;
            throw new Error('boom');
          }
          return ctx.getCheckpointMetadata<number>('cursor');
        },
      }),
    ]);

    await expect(new FlowRunner().run(flow, {}, { checkpoint: adapter })).rejects.toThrow('boom');
    expect(stored?.metadata).toEqual({ cursor: 42 });

    const resumed = await new FlowRunner().run(flow, {}, { checkpoint: adapter });
    expect(resumed.status).toBe('completed');
    expect(resumed.outputs['step-2']).toBe(42);
    expect(stored?.metadata).toEqual({ cursor: 42 });
  });
});
