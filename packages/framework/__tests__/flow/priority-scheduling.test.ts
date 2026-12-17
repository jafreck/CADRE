import { describe, expect, it } from 'vitest';
import { FlowRunner, PriorityWorkerPool, defineFlow, step, subflow } from '@cadre-dev/framework/flow';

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
