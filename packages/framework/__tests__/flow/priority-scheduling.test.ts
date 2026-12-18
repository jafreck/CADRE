import { describe, expect, it } from 'vitest';
import { FlowRunner, PriorityWorkerPool, defineFlow, fanOut, step, subflow } from '@cadre-dev/framework/flow';

describe('FlowRunner ready-node priorities', () => {
  it('preserves declaration order by default for concurrent ready siblings', async () => {
    const order: string[] = [];
    const flow = defineFlow('default-order', [
      step({ id: 'first', run: () => { order.push('first'); } }),
      step({ id: 'second', run: () => { order.push('second'); } }),
      step({ id: 'third', dependsOn: ['first'], run: () => { order.push('third'); } }),
    ]);
    await new FlowRunner().run(flow, {}, { concurrentNodes: true, concurrency: 1 });
    expect(order).toEqual(['first', 'second', 'third']);
  });

  it('orders numeric priorities and continuously rechecks newly ready work', async () => {
    const order: string[] = [];
    const flow = defineFlow('numeric-priority', [
      step({ id: 'ordinary', priority: 5, run: () => { order.push('ordinary'); } }),
      step({ id: 'urgent', priority: 0, dependsOn: ['root'], run: () => { order.push('urgent'); } }),
      step({ id: 'root', priority: -1, run: () => { order.push('root'); } }),
      step({ id: 'equal', priority: 5, run: () => { order.push('equal'); } }),
      step({ id: 'unprioritized', run: () => { order.push('unprioritized'); } }),
    ]);
    await new FlowRunner().run(flow, {}, { concurrentNodes: true, concurrency: 1 });
    expect(order).toEqual(['root', 'urgent', 'ordinary', 'equal', 'unprioritized']);
  });

  it('admits newly expanded jobs and their successors before a lower-priority ready sibling', async () => {
    const order: string[] = [];
    const flow = defineFlow('expanded-priority', [
      step({ id: 'a_iso', priority: 10, run: () => { order.push('a_iso'); } }),
      step({ id: 'prepare', priority: -1, run: () => 'plan' }),
      fanOut({
        id: 'leaves',
        dependsOn: ['prepare'],
        expand: async (ctx) => {
          expect(ctx.getStepOutput('prepare')).toBe('plan');
          await Promise.resolve();
          return [
            { key: 'z_mid', dependsOn: ['z_head'], payload: 2, priority: 0 },
            { key: 'z_head', payload: 1, priority: 1 },
          ];
        },
        run: (_ctx, job) => {
          order.push(job.key);
          return job.payload;
        },
      }),
      fanOut({ id: 'no-repairs', dependsOn: ['leaves'], expand: () => [], run: () => { throw new Error('empty group ran'); } }),
      step({ id: 'publish', dependsOn: ['no-repairs'], priority: 2, run: () => { order.push('publish'); } }),
    ]);

    const result = await new FlowRunner().run(flow, {}, { concurrentNodes: true, concurrency: 1 });
    expect(order).toEqual(['z_head', 'z_mid', 'publish', 'a_iso']);
    expect(result.outputs).toMatchObject({ leaves: { z_head: 1, z_mid: 2 }, 'no-repairs': {} });
  });

  it('hands off a shared pool slot to newly ready higher-priority jobs before a direct waiter', async () => {
    type Priority = { rank: number; id: string };
    const pool = new PriorityWorkerPool<Priority>({
      capacity: 1,
      compare: (a, b) => a.rank - b.rank || a.id.localeCompare(b.id),
    });
    const prepStarted = Promise.withResolvers<void>();
    const finishPrep = Promise.withResolvers<void>();
    const order: string[] = [];
    const flow = defineFlow('shared-admission', [
      step({ id: 'ordinary', priority: 8, run: () => { order.push('ordinary'); } }),
      step({ id: 'prepare', priority: 0, run: async () => {
        order.push('prepare');
        prepStarted.resolve();
        await finishPrep.promise;
      } }),
      fanOut({
        id: 'leaves',
        dependsOn: ['prepare'],
        expand: () => [
          { key: 'z_head', payload: null, priority: 1 },
          { key: 'z_mid', dependsOn: ['z_head'], payload: null, priority: 2 },
        ],
        run: (ctx, job) => {
          expect(pool.activeCount).toBe(1);
          expect(ctx.getWorkerPool()).toBeUndefined();
          order.push(job.key);
        },
      }),
    ]);

    const running = new FlowRunner().run(flow, {}, {
      concurrentNodes: true,
      workerPool: pool,
      admissionPriority: (node, _ctx, id): Priority => ({ rank: node.priority ?? Infinity, id }),
    });
    await prepStarted.promise;
    const direct = pool.run({ rank: 6, id: 'a_iso' }, () => { order.push('a_iso'); });
    finishPrep.resolve();
    await Promise.all([running, direct]);

    expect(order).toEqual(['prepare', 'z_head', 'z_mid', 'a_iso', 'ordinary']);
    expect([pool.activeCount, pool.pendingCount]).toEqual([0, 0]);
  });

  it('joins an empty group while all shared pool capacity is held elsewhere', async () => {
    const pool = new PriorityWorkerPool(1);
    const lease = await pool.acquire(0);
    try {
      const flow = defineFlow('no-jobs', [
        fanOut({ id: 'empty', expand: () => [], run: () => { throw new Error('empty group ran'); } }),
      ]);
      const result = await new FlowRunner().run(flow, {}, {
        concurrentNodes: true, workerPool: pool, admissionPriority: () => 0, timeoutMs: 1_000,
      });
      expect(result).toMatchObject({ status: 'completed', outputs: { empty: {} } });
      expect(pool.activeCount).toBe(1);
    } finally {
      lease.release();
    }
  });

  it.each(['local', 'pool'] as const)('bounds sibling fan-outs by the same %s capacity', async (admission) => {
    const pool = new PriorityWorkerPool(2);
    const started = Promise.withResolvers<void>();
    const finish = Promise.withResolvers<void>();
    let active = 0;
    let peak = 0;
    const order: string[] = [];
    const run = async (label: string, hold = false) => {
      peak = Math.max(peak, ++active);
      order.push(label);
      if (active === 2) started.resolve();
      if (hold) await finish.promise;
      active -= 1;
      return label;
    };
    const flow = defineFlow('siblings', [
      fanOut({
        id: 'first',
        expand: () => [{ key: 'same', payload: 'first', priority: 2 }],
        run: (_ctx, job) => run(job.payload, true),
      }),
      fanOut({
        id: 'second',
        expand: () => [{ key: 'same', payload: 'second', priority: 1 }],
        run: (_ctx, job) => run(job.payload, true),
      }),
      step({ id: 'same', priority: 10, run: () => run('ordinary') }),
    ]);
    const running = new FlowRunner().run(flow, {}, {
      concurrentNodes: true,
      concurrency: admission === 'pool' ? 1 : 2,
      ...(admission === 'pool' ? { workerPool: pool, admissionPriority: node => node.priority } : {}),
    });
    const timeout = setTimeout(finish.resolve, 1_000);
    try {
      await Promise.race([started.promise, running.then(() => { throw new Error('sibling jobs did not overlap'); })]);
      expect(order).toEqual(['second', 'first']);
    } finally {
      clearTimeout(timeout);
      finish.resolve();
    }
    const result = await running;

    expect(peak).toBe(2);
    expect(result.outputs).toEqual({ first: { same: 'first' }, second: { same: 'second' }, same: 'ordinary' });
    expect(result.executionOutputs).toMatchObject({ 'siblings/first/same': 'first', 'siblings/second/same': 'second' });
  });

  it('rejects a static execution ID that can alias a generated child', async () => {
    const flow = defineFlow('ambiguous', [
      step({ id: 'group/job', run: () => { throw new Error('must not start'); } }),
      fanOut({ id: 'group', expand: () => [{ key: 'job', payload: null }], run: () => null }),
    ]);
    await expect(new FlowRunner().run(flow, {}, { concurrentNodes: true })).rejects.toThrow('Invalid execution path segment');
  });

  it('uses a custom comparator with the live context and stable ties, including sequential flows', async () => {
    const order: string[] = [];
    const context: { ranks: Record<string, number> } = { ranks: { a: 2, b: 1, c: 1 } };
    const flow = defineFlow<typeof context>('custom-priority', [
      step({ id: 'a', priority: 0, run: () => { order.push('a'); } }),
      step({ id: 'b', priority: 9, run: () => { order.push('b'); } }),
      step({ id: 'c', priority: 8, run: () => { order.push('c'); } }),
    ]);
    await new FlowRunner<typeof context>().run(flow, context, {
      readyNodeComparator: (a, b, ctx) => (ctx.ranks[a.id] ?? 0) - (ctx.ranks[b.id] ?? 0),
    });
    expect(order).toEqual(['b', 'c', 'a']);
  });

  it('rejects invalid numeric priorities without running nodes', async () => {
    const flow = defineFlow('bad-priority', [
      step({ id: 'bad', priority: Number.NaN, run: () => true }),
    ]);
    await expect(new FlowRunner().run(flow, {}, { concurrentNodes: true })).rejects.toThrow('priority must be finite');
  });

  it('shares an explicitly supplied pool through nested flows and supports child overrides', async () => {
    const parentPool = new PriorityWorkerPool(1);
    const childPool = new PriorityWorkerPool(1);
    const seen: unknown[] = [];
    const child = defineFlow('child', [step({
      id: 'child-work',
      run: async (ctx) => {
        seen.push(ctx.getWorkerPool());
        return ctx.getWorkerPool()?.run(1, () => 'child');
      },
    })]);
    const flow = defineFlow('pool', [
      step({ id: 'parent', run: async (ctx) => {
        seen.push(ctx.getWorkerPool());
        return ctx.getWorkerPool()?.run(1, () => 'parent');
      } }),
      subflow({ id: 'inherited', flow: child, contextMap: () => ({}) }),
      subflow({ id: 'overridden', flow: child, contextMap: () => ({}), runnerOptions: { workerPool: childPool } }),
    ]);
    const result = await new FlowRunner().run(flow, {}, { workerPool: parentPool });
    expect(seen).toEqual([parentPool, parentPool, childPool]);
    expect(result.outputs['parent']).toBe('parent');
  });

  it('exposes typed custom priority keys without erasing them at the node boundary', async () => {
    type Priority = { rank: number; id: string };
    const pool = new PriorityWorkerPool<Priority>({
      capacity: 1,
      compare: (a, b) => a.rank - b.rank || a.id.localeCompare(b.id),
    });
    const flow = defineFlow('custom-pool', [step({
      id: 'work',
      run: async (ctx) => {
        const shared = ctx.getWorkerPool<Priority>();
        const lease = await shared?.acquire({ rank: 1, id: 'first' });
        await lease?.yieldTo({ rank: 2, id: 'second' });
        lease?.release();
        return shared?.run({ rank: 3, id: 'third' }, () => 'ok');
      },
    })]);
    const result = await new FlowRunner().run(flow, {}, { workerPool: pool });
    expect(result.outputs['work']).toBe('ok');
    expect(pool.activeCount).toBe(0);
  });
});
