import { describe, expect, it } from 'vitest';
import { PriorityWorkerPool } from '@cadre-dev/framework/flow';

describe('PriorityWorkerPool', () => {
  it('admits numeric priorities in order and keeps equal priorities FIFO', async () => {
    const pool = new PriorityWorkerPool(1);
    const held = await pool.acquire(10);
    const order: string[] = [];
    const enqueue = (priority: number, id: string) => pool.run(priority, () => { order.push(id); });
    const low = enqueue(5, 'low');
    const first = enqueue(1, 'first');
    const second = enqueue(1, 'second');
    const highest = enqueue(0, 'highest');

    expect(pool.activeCount).toBe(1);
    expect(pool.pendingCount).toBe(4);
    held.release();
    held.release();
    await Promise.all([low, first, second, highest]);

    expect(order).toEqual(['highest', 'first', 'second', 'low']);
    expect(pool.activeCount).toBe(0);
    expect(pool.pendingCount).toBe(0);
  });

  it('supports custom keys and yields only to strictly higher-priority waiters', async () => {
    type Key = { rank: number; id: string };
    const pool = new PriorityWorkerPool<Key>({
      capacity: 1,
      compare: (a, b) => a.rank - b.rank || a.id.localeCompare(b.id),
    });
    const held = await pool.acquire({ rank: 2, id: 'held' });
    const order: string[] = [];
    const low = pool.run({ rank: 3, id: 'low' }, () => { order.push('low'); });
    const high = pool.run({ rank: 1, id: 'high' }, () => { order.push('high'); });
    const yielded = held.yieldTo({ rank: 2, id: 'held' });
    const equal = pool.run({ rank: 2, id: 'held' }, () => { order.push('equal'); });
    await yielded;
    expect(order).toEqual(['high']);
    expect(pool.activeCount).toBe(1);
    expect(pool.pendingCount).toBe(2);
    await Promise.resolve();
    await held.yieldTo({ rank: 2, id: 'held' });
    expect(order).toEqual(['high']);
    held.release();
    await Promise.all([low, high, equal]);
    expect(order).toEqual(['high', 'equal', 'low']);
  });

  it('rechecks priority after the before-wait hook and releases on hook failure', async () => {
    const pool = new PriorityWorkerPool(1);
    const held = await pool.acquire(3);
    const high = pool.run(1, () => 'high');
    await held.yieldTo(3);
    expect(await high).toBe('high');

    const controller = new AbortController();
    const cancelled = pool.acquire(0, controller.signal);
    const rejection = expect(cancelled).rejects.toMatchObject({ name: 'AbortError' });
    await held.yieldTo(3, undefined, () => { controller.abort(); });
    await rejection;
    expect(pool.activeCount).toBe(1);

    const queued = pool.acquire(0);
    await expect(held.yieldTo(3, undefined, () => { throw new Error('cleanup failed'); }))
      .rejects.toThrow('cleanup failed');
    const acquired = await queued;
    acquired.release();
    expect(pool.activeCount).toBe(0);
  });

  it('cancels queued and active-acquisition waits without disturbing held slots', async () => {
    const pool = new PriorityWorkerPool(1);
    const held = await pool.acquire(1);
    const queuedController = new AbortController();
    const queued = pool.acquire(0, queuedController.signal);
    const queuedRejection = expect(queued).rejects.toMatchObject({ name: 'AbortError' });
    queuedController.abort();
    await queuedRejection;
    expect(pool.pendingCount).toBe(0);
    expect(pool.activeCount).toBe(1);

    const hookController = new AbortController();
    const waiting = pool.acquire(0, hookController.signal, () => { hookController.abort(); });
    await expect(waiting).rejects.toMatchObject({ name: 'AbortError' });
    expect(pool.activeCount).toBe(1);
    held.release();
    expect(pool.activeCount).toBe(0);
  });

  it('cancels a yielding lease that is released while reacquiring', async () => {
    const pool = new PriorityWorkerPool(1);
    const held = await pool.acquire(5);
    let releaseMiddle!: () => void;
    const middleGate = new Promise<void>(resolve => { releaseMiddle = resolve; });
    const middle = pool.run(0, () => middleGate);
    const yieldResult = held.yieldTo(5);
    const rejection = expect(yieldResult).rejects.toThrow('already been released');
    const last = pool.acquire(4);
    held.release();
    await rejection;
    releaseMiddle();
    await middle;
    const lastLease = await last;
    lastLease.release();
    expect(pool.activeCount).toBe(0);
    expect(pool.pendingCount).toBe(0);
  });

  it('releases on synchronous results, failures, and aborted active work', async () => {
    const pool = new PriorityWorkerPool({ capacity: 2 });
    await expect(pool.run(1, () => 42)).resolves.toBe(42);
    await expect(pool.run(1, () => { throw new Error('failed'); })).rejects.toThrow('failed');
    const controller = new AbortController();
    controller.abort(new Error('custom abort'));
    await expect(pool.run(1, () => 'not run', controller.signal)).rejects.toThrow('custom abort');
    expect(pool.activeCount).toBe(0);
  });

  it('bounds capacity and preserves FIFO for nonnumeric priorities without a comparator', async () => {
    const pool = new PriorityWorkerPool<{ id: string }>(0);
    const held = await pool.acquire({ id: 'held' });
    const first = pool.run({ id: 'first' }, () => 'first');
    const second = pool.run({ id: 'second' }, () => 'second');
    held.release();
    await expect(Promise.all([first, second])).resolves.toEqual(['first', 'second']);
    expect(pool.activeCount).toBe(0);
  });
});
