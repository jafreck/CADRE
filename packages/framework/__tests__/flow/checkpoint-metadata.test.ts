import { describe, expect, it, vi } from 'vitest';
import {
  FlowRunner,
  catchError,
  defineFlow,
  fanOut,
  invalidateFlowSnapshot,
  loop,
  step,
  type FlowCheckpointAdapter,
  type FlowCheckpointSnapshot,
  type FlowFanOutJob,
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

  it('awaits mid-step checkpoint flushes without completing the active node', async () => {
    let unblock!: () => void;
    let started!: () => void;
    const gate = new Promise<void>(resolve => { unblock = resolve; });
    const flushing = new Promise<void>(resolve => { started = resolve; });
    const snapshots: FlowCheckpointSnapshot[] = [];
    let afterFlush = false;
    const flow = defineFlow('explicit-flush', [
      step({ id: 'prior', run: () => 'cached' }),
      step({ id: 'current', run: async (ctx) => {
        ctx.setCheckpointMetadata('cursor', 42);
        await ctx.flushCheckpoint();
        afterFlush = true;
      } }),
    ]);
    const running = new FlowRunner().run(flow, {}, {
      checkpoint: {
        load: () => null,
        save: async (snapshot) => {
          snapshots.push(snapshot);
          if (snapshot.status === 'running') {
            started();
            await gate;
          }
        },
      },
    });
    await flushing;
    expect(afterFlush).toBe(false);
    expect(snapshots.at(-1)).toMatchObject({
      status: 'running',
      completedExecutionIds: ['explicit-flush/prior'],
      metadata: { cursor: 42 },
    });
    unblock();
    await running;
    expect(afterFlush).toBe(true);
    expect(snapshots.at(-1)?.status).toBe('completed');
  });

  it('propagates explicit flush failures and is a no-op without an adapter', async () => {
    const flow = defineFlow('flush-failure', [step({
      id: 'work',
      run: async (ctx) => { await ctx.flushCheckpoint(); },
    })]);
    await expect(new FlowRunner().run(flow, {})).resolves.toMatchObject({ status: 'completed' });
    const statuses: string[] = [];
    await expect(new FlowRunner().run(flow, {}, {
      checkpoint: {
        load: () => null,
        save: (snapshot) => {
          statuses.push(snapshot.status);
          if (snapshot.status === 'running') throw new Error('checkpoint unavailable');
        },
      },
    })).rejects.toThrow('checkpoint unavailable');
    expect(statuses).toEqual(['running', 'failed']);
  });

  it('orders explicit and automatic writes and preserves metadata on resume', async () => {
    let stored: FlowCheckpointSnapshot | null = null;
    const statuses: string[] = [];
    let fail = true;
    const flow = defineFlow('flush-resume', [
      step({ id: 'first', run: async (ctx) => {
        ctx.setCheckpointMetadata('cursor', 1);
        await ctx.flushCheckpoint();
        ctx.setCheckpointMetadata('cursor', 2);
        await ctx.flushCheckpoint();
      } }),
      step({ id: 'last', run: (ctx) => {
        if (fail) throw new Error('retry');
        return ctx.getCheckpointMetadata<number>('cursor');
      } }),
    ]);
    const adapter: FlowCheckpointAdapter = {
      load: () => stored,
      save: async (snapshot) => {
        await Promise.resolve();
        stored = snapshot;
        statuses.push(snapshot.status);
      },
    };
    await expect(new FlowRunner().run(flow, {}, { checkpoint: adapter })).rejects.toThrow('retry');
    expect(statuses).toEqual(['running', 'running', 'completed', 'failed']);
    expect(stored?.metadata).toEqual({ cursor: 2 });
    fail = false;
    const resumed = await new FlowRunner().run(flow, {}, { checkpoint: adapter });
    expect(resumed.outputs['last']).toBe(2);
  });

  it('rejects explicit flushing in catch try scopes without checkpointing tentative state', async () => {
    const snapshots: FlowCheckpointSnapshot[] = [];
    let caught: Error | undefined;
    const flow = defineFlow('catch-flush', [catchError({
      id: 'recovery',
      try: [step({ id: 'tentative', run: async (ctx) => {
        ctx.setCheckpointMetadata('tentative', true);
        await ctx.flushCheckpoint();
        return 'unexpected';
      } })],
      catch: async (ctx, error) => {
        caught = error;
        expect(ctx.getCheckpointMetadata('tentative')).toBeUndefined();
        ctx.setCheckpointMetadata('recovered', true);
        await ctx.flushCheckpoint();
        return 'handled';
      },
    })]);

    const result = await new FlowRunner().run(flow, {}, {
      checkpoint: {
        load: () => null,
        save: (snapshot) => { snapshots.push(snapshot); },
      },
    });

    expect(caught?.message).toMatch(/unavailable inside a catchError try scope/);
    expect(result.status).toBe('completed');
    expect(snapshots.map((s) => s.status)).toEqual(['running', 'completed', 'completed']);
    expect(snapshots[0]?.metadata).toEqual({ recovered: true });
    expect(snapshots.every((s) => s.metadata?.['tentative'] === undefined)).toBe(true);
  });

  it('supports explicit flushing in catch finally and keeps the no-adapter no-op in catch try', async () => {
    const snapshots: FlowCheckpointSnapshot[] = [];
    const flow = defineFlow('finally-flush', [catchError({
      id: 'scope',
      try: [step({ id: 'work', run: () => 'ok' })],
      catch: () => 'caught',
      finally: [step({ id: 'cleanup', run: async (ctx) => {
        ctx.setCheckpointMetadata('cleanup', true);
        await ctx.flushCheckpoint();
      } })],
    })]);
    await new FlowRunner().run(flow, {}, {
      checkpoint: { load: () => null, save: (snapshot) => { snapshots.push(snapshot); } },
    });
    expect(snapshots[0]).toMatchObject({ status: 'running', metadata: { cleanup: true } });
    expect(snapshots.slice(1).every((s) => s.status === 'completed')).toBe(true);
    expect(snapshots.at(-1)?.completedExecutionIds).toContain('finally-flush/scope');

    let continued = false;
    const withoutAdapter = defineFlow('catch-no-adapter', [catchError({
      id: 'scope',
      try: [step({ id: 'work', run: async (ctx) => {
        await ctx.flushCheckpoint();
        continued = true;
      } })],
      catch: () => { throw new Error('unexpected recovery'); },
    })]);
    await expect(new FlowRunner().run(withoutAdapter, {})).resolves.toMatchObject({ status: 'completed' });
    expect(continued).toBe(true);
  });
});

describe('fan-out checkpoints', () => {
  it('commits the manifest before admission and resumes the frozen group after a completed leaf', async () => {
    const root = 'migration/unit';
    const group = `${root}/fanout-resume/repair/iteration-1/jobs`;
    const controller = new AbortController();
    const saving = Promise.withResolvers<void>();
    const allowSave = Promise.withResolvers<void>();
    let stored: FlowCheckpointSnapshot | null = null;
    const checkpoint: FlowCheckpointAdapter = {
      load: () => stored,
      save: async snapshot => {
        if (snapshot.fanOuts?.[group] && !stored?.fanOuts?.[group]) {
          saving.resolve();
          await allowSave.promise;
        }
        stored = JSON.parse(JSON.stringify(snapshot)) as FlowCheckpointSnapshot;
        if (stored.completedExecutionIds.includes(`${group}/head`)) controller.abort();
      },
    };
    const plan: FlowFanOutJob<{ label: string }>[] = [
      { key: 'head', payload: { label: 'original' }, priority: 1 },
      { key: 'tail', payload: { label: 'finish' }, dependsOn: ['head'], priority: 2 },
    ];
    const expand = vi.fn(() => plan);
    const called: string[] = [];
    const flow = defineFlow('fanout-resume', [
      loop({
        id: 'repair', maxIterations: 1, do: [fanOut({
          id: 'jobs',
          expand: () => expand(),
          run: (ctx, job) => {
            called.push(ctx.executionId);
            expect(stored?.fanOuts?.[group]).toHaveLength(2);
            if (job.key === 'head') {
              const { label } = job.payload;
              job.payload.label = 'callback mutation';
              return label;
            }
            expect(ctx.getExecutionOutput(`${group}/head`)).toBe('original');
            expect(job.payload.label).toBe('finish');
          },
        })],
      }),
    ]);

    const options = { concurrentNodes: true, concurrency: 1, executionPathPrefix: root.split('/'), checkpoint };
    const running = new FlowRunner().run(flow, {}, { ...options, signal: controller.signal });
    await saving.promise;
    try {
      expect(called).toEqual([]);
      plan[0].payload.label = 'planner mutation';
    } finally {
      allowSave.resolve();
    }
    await expect(running).resolves.toMatchObject({ status: 'cancelled', completedExecutionIds: [`${group}/head`] });
    expect(stored?.fanOuts?.[group]?.[0].payload).toEqual({ label: 'original' });

    expand.mockReturnValue([{ key: 'replacement', payload: { label: 'changed plan' } }]);
    const resumed = await new FlowRunner().run(flow, {}, options);
    expect(expand).toHaveBeenCalledTimes(1);
    expect(called).toEqual([`${group}/head`, `${group}/tail`]);
    expect(resumed.outputs.jobs).toStrictEqual({ head: 'original', tail: undefined });
    expect(Object.hasOwn(resumed.executionOutputs, `${group}/tail`)).toBe(true);
    expect(resumed.outputs).not.toHaveProperty('head');

    const completed = await new FlowRunner().run(flow, {}, options);
    expect(completed.outputs.jobs).toStrictEqual({ head: 'original', tail: undefined });
    expect(expand).toHaveBeenCalledTimes(1);
    expect(called).toEqual([`${group}/head`, `${group}/tail`]);
  });

  it('does not admit a child if saving the manifest fails', async () => {
    const run = vi.fn();
    const flow = defineFlow('commit-failure', [fanOut({
      id: 'jobs', expand: () => [{ key: 'child', payload: null }], run,
    })]);
    await expect(new FlowRunner().run(flow, {}, {
      concurrentNodes: true,
      checkpoint: {
        load: () => null,
        save: snapshot => {
          if (snapshot.status === 'running') throw new Error('manifest could not be saved');
        },
      },
    })).rejects.toThrow('manifest could not be saved');
    expect(run).not.toHaveBeenCalled();
  });

  it.each([
    [[{ key: 'dup', payload: null }, { key: 'dup', payload: null }], /duplicate job key/],
    [[{ key: 'invalid/key', payload: null }], /invalid job descriptor/],
    [[{ key: 'dangling', payload: null, dependsOn: ['outer'] }], /unknown job 'outer'/],
    [[{ key: 'cycle', payload: null, dependsOn: ['cycle'] }], /dependency cycle/],
    [[{ key: 'callback', payload: () => null }], /payload must be JSON data/],
  ] as const)('rejects invalid planned jobs (%j) before saving or running them', async (jobs, error) => {
    const child = vi.fn();
    const flow = defineFlow('invalid-plan', [
      step({ id: 'outer', run: () => true }),
      fanOut({ id: 'jobs', expand: () => jobs as readonly FlowFanOutJob[], run: child }),
    ]);
    const save = vi.fn();
    await expect(new FlowRunner().run(flow, {}, { concurrentNodes: true, checkpoint: { load: () => null, save } }))
      .rejects.toThrow(error);
    expect(child).not.toHaveBeenCalled();
    expect(save.mock.calls.every(([snapshot]) => snapshot.fanOuts === undefined)).toBe(true);
  });

  it.each([
    ['missing manifest', undefined, ['bad-snapshot/jobs/one']],
    ['unknown group', { 'bad-snapshot/renamed': [] }, []],
    ['unknown child', { 'bad-snapshot/jobs': [{ key: 'one', payload: null }] }, ['bad-snapshot/jobs/extra']],
    ['unfinished child', { 'bad-snapshot/jobs': [{ key: 'one', payload: null }] }, ['bad-snapshot/jobs']],
  ] as const)('rejects a checkpoint with %s without replanning', async (error, fanOuts, completed) => {
    const expand = vi.fn(() => []);
    const flow = defineFlow('bad-snapshot', [fanOut({ id: 'jobs', expand, run: () => null })]);
    const snapshot: FlowCheckpointSnapshot = {
      flowId: flow.id, status: 'running', startedAt: '', updatedAt: '',
      fanOuts, completedExecutionIds: [...completed], outputs: {}, executionOutputs: {},
    };
    await expect(new FlowRunner().run(flow, {}, {
      concurrentNodes: true,
      checkpoint: { load: () => snapshot, save: vi.fn() },
    })).rejects.toThrow(error);
    expect(expand).not.toHaveBeenCalled();
  });

  it('invalidates a committed group atomically even if only one child key matches', () => {
    const snapshot: FlowCheckpointSnapshot = {
      flowId: 'fanout-invalidate', status: 'completed', startedAt: '', updatedAt: '',
      fanOuts: {
        'fanout-invalidate/jobs': [{ key: 'keep', payload: null }, { key: 'stale', payload: null }],
        'fanout-invalidate/other': [],
      },
      completedExecutionIds: ['fanout-invalidate/jobs/keep', 'fanout-invalidate/jobs/stale', 'fanout-invalidate/jobs', 'fanout-invalidate/other'],
      outputs: { jobs: { keep: 1, stale: 2 }, other: {} },
      executionOutputs: {
        'fanout-invalidate/jobs/keep': 1,
        'fanout-invalidate/jobs/stale': 2,
        'fanout-invalidate/jobs': { keep: 1, stale: 2 },
        'fanout-invalidate/other': {},
      },
    };
    const invalidated = invalidateFlowSnapshot(snapshot, segment => segment === 'stale');
    expect(invalidated).toMatchObject({
      status: 'running',
      completedExecutionIds: ['fanout-invalidate/other'],
      fanOuts: { 'fanout-invalidate/other': [] },
      outputs: { other: {} },
    });
    expect(Object.keys(invalidated.fanOuts ?? {})).toEqual(['fanout-invalidate/other']);
    expect(Object.keys(invalidated.executionOutputs)).toEqual(['fanout-invalidate/other']);
    expect(invalidated.outputs).not.toHaveProperty('jobs');
  });
});
