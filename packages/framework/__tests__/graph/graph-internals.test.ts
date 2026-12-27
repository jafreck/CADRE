import { describe, expect, it } from 'vitest';
import type { SandboxExecResult, SandboxExecutor } from '@cadre-dev/framework/sandbox';
import { AgentRunner, claude } from '@cadre-dev/framework/agent';
import {
  agentTask,
  AgentTaskError,
  branch,
  chain,
  defineGraph,
  executeWithRetry,
  expand,
  GraphError,
  GraphTimeoutError,
  invalidateCheckpoint,
  isValidSegment,
  loop,
  planDag,
  Scheduler,
  task,
  type GraphCheckpoint,
  type GraphCheckpointAdapter,
} from '@cadre-dev/framework/graph';
import { cloneJsonData } from '../../src/graph/checkpoint.js';
import { LanePool } from '../../src/graph/lane-pool.js';

function deferred<T = void>() {
  let resolve!: (value: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('graph/dag, lane-pool, retry, and checkpoint edge cases', () => {
  it('validates planDag errors, empty graphs, and tie-breaking metrics', () => {
    expect(planDag({ nodes: [] }).readyOrder).toEqual([]);
    expect(() => planDag({ nodes: [{ id: 'a', weight: -1 }] })).toThrow();
    expect(() => planDag({ nodes: [{ id: 'a', weight: Number.NaN }] })).toThrow();
    expect(() => planDag({ nodes: [{ id: 'a', dependsOn: ['missing'] }] })).toThrow();
    expect(() => planDag({ nodes: [{ id: 'a' }, { id: 'a' }] })).toThrow();

    // Tie-breaking: same tail weight (2), but chain-head has remainingSerialSteps=2 vs solo=1
    const plan = planDag({
      nodes: [
        { id: 'solo', weight: 2 },
        { id: 'head', weight: 1 },
        { id: 'tail', dependsOn: ['head'], weight: 1 },
      ],
    });
    expect(plan.readyOrder[0]).toBe('head');
  });

  it('validates LanePool capacities, unknown lanes, slot bounds, custom compareReady, and queued aborts', async () => {
    expect(() => new LanePool({ concurrency: 0 })).toThrow(RangeError);
    expect(() => new LanePool({ concurrency: -5 })).toThrow(RangeError);
    expect(() => new LanePool({ lanes: { bad: Number.NaN } })).toThrow(RangeError);

    const pool = new LanePool({
      lanes: { fast: 1 },
      concurrency: Number.POSITIVE_INFINITY,
      compareReady: (a, b) => a.nodeId.localeCompare(b.nodeId),
    });
    expect(pool.getLaneStats('default').capacity).toBe(Number.POSITIVE_INFINITY);
    expect(() => pool.getLane('nonexistent')).toThrow(/Unknown scheduler lane/);
    await expect(pool.acquireSlot({ lane: 'fast', slots: 2 })).rejects.toThrow(RangeError);
    await expect(pool.acquireSlot({ lane: 'fast', slots: 0 })).rejects.toThrow(RangeError);

    // Pre-aborted acquireSlot rejects immediately
    const preAborted = new AbortController();
    preAborted.abort(new Error('nope'));
    await expect(pool.acquireSlot({ lane: 'fast', signal: preAborted.signal })).rejects.toThrow('nope');

    // Queued waiter aborted while waiting does not block subsequent waiter
    const hold = await pool.acquireSlot({ lane: 'fast' });
    const ac = new AbortController();
    const abortedWait = pool.acquireSlot({ lane: 'fast', signal: ac.signal });
    const nextWait = pool.acquireSlot({ lane: 'fast' });
    expect(pool.getLaneStats('fast').queued).toBe(2);

    ac.abort();
    await expect(abortedWait).rejects.toThrow();
    expect(pool.getLaneStats('fast').queued).toBe(1);

    hold.release();
    const granted = await nextWait;
    // Double release is idempotent
    granted.release();
    granted.release();
    expect(pool.getLaneStats('fast').activeSlots).toBe(0);
  });

  it('validates executeWithRetry policies, strategies, shouldRetry, retryAfterMs, and abort during backoff', async () => {
    await expect(executeWithRetry(async () => 1, { maxAttempts: 0 })).rejects.toThrow(RangeError);
    await expect(executeWithRetry(async () => 1, { maxInfraRetries: -1 })).rejects.toThrow(RangeError);

    const preAborted = new AbortController();
    preAborted.abort(new Error('pre-abort'));
    await expect(executeWithRetry(async () => 1, undefined, preAborted.signal)).rejects.toThrow('pre-abort');

    // fixed backoff + retryAfterMs override + shouldRetry returning false
    const delays: number[] = [];
    await expect(
      executeWithRetry(
        async (attempt) => {
          throw new Error(`err-${attempt}`);
        },
        {
          maxAttempts: 4,
          backoff: 'fixed',
          baseDelayMs: 5,
          maxDelayMs: 50,
          retryAfterMs: () => 3,
          shouldRetry: (_err, attempt) => attempt < 2,
          onRetry: (ev) => { delays.push(ev.delayMs); },
        },
      ),
    ).rejects.toThrow('err-2');
    expect(delays).toEqual([3]);

    // Abort during backoff sleep rejects promptly
    const ac = new AbortController();
    setTimeout(() => ac.abort(new Error('sleep-cancelled')), 15);
    await expect(
      executeWithRetry(
        async () => { throw new Error('retry-me'); },
        { maxAttempts: 3, backoff: 'exponential', baseDelayMs: 2_000 },
        ac.signal,
      ),
    ).rejects.toThrow('sleep-cancelled');

    // #583: Injectable sleep allows zero-delay deterministic testing of computed backoff delays
    const sleptMs: number[] = [];
    let calls = 0;
    const retried = await executeWithRetry(
      async () => {
        calls += 1;
        if (calls === 1) throw Object.assign(new Error('transient'), { transient: true });
        if (calls === 2) throw new Error('logical');
        return 'ok';
      },
      {
        maxAttempts: 2,
        maxInfraRetries: 2,
        isTransient: (e) => Boolean((e as { transient?: boolean }).transient),
        backoff: 'exponential',
        baseDelayMs: 1_000,
        maxDelayMs: 10_000,
        sleep: async (ms) => { sleptMs.push(ms); },
      },
    );
    expect(retried).toEqual({ value: 'ok', attempt: 2, infraRetries: 1 });
    expect(sleptMs).toEqual([1_000, 1_000]);
  });

  it('validates checkpoint segments, cloneJsonData guards, and invalidateCheckpoint options', () => {
    expect(isValidSegment('valid_seg-1')).toBe(true);
    for (const bad of ['', '.', '..', '__proto__', 'a/b', 'a\\b', 'a\0b', 42]) {
      expect(isValidSegment(bad)).toBe(false);
    }

    expect(cloneJsonData({ a: [1, true, null, 's'] })).toEqual({ a: [1, true, null, 's'] });
    expect(() => cloneJsonData(Number.NaN)).toThrow(/finite JSON/);
    expect(() => cloneJsonData(new Date())).toThrow(/plain JSON/);
    const cyclic: Record<string, unknown> = {};
    cyclic['self'] = cyclic;
    expect(() => cloneJsonData(cyclic)).toThrow(/finite JSON/);

    const snap: GraphCheckpoint = {
      graphId: 'g',
      status: 'completed',
      startedAt: '2026-01-01T00:00:00Z',
      updatedAt: '2026-01-01T00:00:00Z',
      outputs: { 'g/a': 1, 'g/b/c': 2 },
      decisions: { 'g/b': ['c'] },
      metadata: { keep: true, drop: true },
    };

    // No match -> returns snapshot unchanged
    const unchanged = invalidateCheckpoint(snap, () => false);
    expect(unchanged.status).toBe('completed');
    expect(unchanged.updatedAt).toBe(snap.updatedAt);

    // Metadata key invalidation + forceResetStatus
    const pruned = invalidateCheckpoint(snap, () => false, {
      shouldInvalidateMetadataKey: (k) => k === 'drop',
      forceResetStatus: true,
    });
    expect(pruned.status).toBe('running');
    expect(pruned.metadata).toEqual({ keep: true });
  });
});

describe('Scheduler lifecycle, validation, scoping, and agentTask edge cases', () => {
  it('enforces graph-level timeoutMs and external AbortSignal (pre-aborted and mid-run)', async () => {
    // 1. Pre-aborted external signal -> status: 'cancelled' without running tasks
    let ran = false;
    const preAborted = new AbortController();
    preAborted.abort();
    const cancelledRes = await new Scheduler().run(
      defineGraph('pre-abort', [task({ id: 'a', run: () => { ran = true; } })]),
      {},
      { signal: preAborted.signal },
    );
    expect(cancelledRes.status).toBe('cancelled');
    expect(ran).toBe(false);

    // 2. Mid-run external abort -> cancels in-flight task
    const midAc = new AbortController();
    const started = deferred();
    const midGraph = defineGraph('mid-abort', [
      task({
        id: 'wait',
        run: (ctx) => new Promise((_res, rej) => {
          started.resolve();
          ctx.signal.addEventListener('abort', () => rej(new Error('cancelled')));
        }),
      }),
    ]);
    const runPromise = new Scheduler().run(midGraph, {}, { signal: midAc.signal });
    await started.promise;
    midAc.abort();
    const midRes = await runPromise;
    expect(midRes.status).toBe('cancelled');

    // 3. Graph-level timeoutMs -> status: 'timed-out'
    const timeoutGraph = defineGraph('graph-timeout', [
      task({
        id: 'slow',
        run: (ctx) => new Promise((_res, rej) => {
          ctx.signal.addEventListener('abort', () => rej(new Error('timed out')));
        }),
      }),
    ]);
    const timedOutRes = await new Scheduler().run(timeoutGraph, {}, { timeoutMs: 35 });
    expect(timedOutRes.status).toBe('timed-out');
  });

  it('rejects invalid graph definitions and mismatched checkpoint graphId', async () => {
    const s = new Scheduler({ lanes: { only: 1 } });

    await expect(
      s.run(defineGraph('bad/id', [task({ id: 'a', run: () => 1 })]), {}),
    ).rejects.toThrow();

    await expect(
      s.run(defineGraph('dup', [task({ id: 'a', run: () => 1 }), task({ id: 'a', run: () => 2 })]), {}),
    ).rejects.toThrow();

    await expect(
      s.run(defineGraph('dangling', [task({ id: 'a', dependsOn: ['missing'], run: () => 1 })]), {}),
    ).rejects.toThrow();

    await expect(
      s.run(defineGraph('bad-lane', [task({ id: 'a', lane: 'nope', run: () => 1 })]), {}),
    ).rejects.toThrow(/Unknown scheduler lane/);

    await expect(
      s.run(defineGraph('too-many-slots', [task({ id: 'a', lane: 'only', slots: 2, run: () => 1 })]), {}),
    ).rejects.toThrow();

    const wrongCheckpoint: GraphCheckpointAdapter = {
      load: () => ({
        graphId: 'other-graph',
        status: 'running',
        startedAt: new Date().toISOString(),
        updatedAt: new Date().toISOString(),
        outputs: {},
        decisions: {},
      }),
      save: () => undefined,
    };
    await expect(
      s.run(defineGraph('expected-graph', [task({ id: 'a', run: () => 1 })]), {}, { checkpoint: wrongCheckpoint }),
    ).rejects.toThrow(/does not match/);
  });

  it('supports outputAt/statusAt, previous-iteration lexical lookup, branch checkpoint resume, and branch/loop catch', async () => {
    // 1. Previous-iteration lexical lookup + outputAt/statusAt
    const loopGraph = defineGraph('lex-loop', [
      loop({
        id: 'iter',
        maxIterations: 2,
        body: (i) => [
          task({
            id: 'step',
            run: (ctx) => {
              const prev = ctx.output<string>('step');
              const exactPrev = ctx.outputAt<string>('lex-loop/iter/iter-1/step');
              const exactStatus = ctx.statusAt('lex-loop/iter/iter-1/step');
              return i === 0 ? 'first' : `${prev}|${exactPrev}|${exactStatus}`;
            },
          }),
        ],
      }),
    ]);
    const loopRes = await new Scheduler().run(loopGraph, {});
    expect(loopRes.outputs['lex-loop/iter/iter-2/step']).toBe('first|first|completed');

    // 2. Branch checkpoint resume (skips select() on resume)
    let saved: GraphCheckpoint | null = null;
    const cp: GraphCheckpointAdapter = { load: () => saved, save: (s) => { saved = s; } };
    let selectCalls = 0;
    let failStep2 = true;
    const makeBranchGraph = () =>
      defineGraph('branch-resume', [
        branch({
          id: 'pick',
          select: () => { selectCalls += 1; return 'a'; },
          cases: {
            a: chain([
              task({ id: 's1', run: () => 'one' }),
              task({
                id: 's2',
                run: () => {
                  if (failStep2) throw new Error('s2-err');
                  return 'two';
                },
              }),
            ]),
          },
        }),
      ]);
    await expect(new Scheduler().run(makeBranchGraph(), {}, { checkpoint: cp })).rejects.toThrow('s2-err');
    expect(selectCalls).toBe(1);
    failStep2 = false;
    const resumed = await new Scheduler().run(makeBranchGraph(), {}, { checkpoint: cp });
    expect(selectCalls).toBe(1); // Branch decision replayed from checkpoint!
    expect(resumed.rootOutputs['pick']).toEqual({ branch: 'a', outputs: { s1: 'one', s2: 'two' } });

    // 3. Catch on branch and loop
    const catchGraph = defineGraph('composite-catch', [
      branch({
        id: 'b',
        select: () => 'only',
        cases: { only: [task({ id: 'fail', run: () => { throw new Error('b-fail'); } })] },
        catch: (_ctx, err) => [task({ id: 'recover', run: () => `caught:${err.causes[0]?.message}` })],
      }),
      loop({
        id: 'l',
        maxIterations: 1,
        body: [task({ id: 'fail', run: () => { throw new Error('l-fail'); } })],
        catch: (_ctx, err) => [task({ id: 'recover', run: () => `caught:${err.causes[0]?.message}` })],
      }),
    ]);
    const catchRes = await new Scheduler().run(catchGraph, {});
    expect(catchRes.status).toBe('completed');
    expect(catchRes.rootOutputs['b']).toEqual({ recover: 'caught:b-fail' });
    expect(catchRes.rootOutputs['l']).toEqual({ recover: 'caught:l-fail' });

    // 4. Empty expand, boolean false branch (else + missing else skip), non-converging loop without requireConvergence,
    //    and runWhen: 'any-failed' skipped when dependencies succeed
    const edgeGraph = defineGraph('edge-composites', [
      expand({ id: 'empty-exp', plan: () => [] }),
      branch({
        id: 'bool-false',
        select: () => false,
        cases: {
          then: [task({ id: 't', run: () => 1 })],
          else: [task({ id: 'e', run: () => 2 })],
        },
      }),
      loop({
        id: 'soft-loop',
        maxIterations: 2,
        until: () => false,
        body: [task({ id: 'tick', run: () => 't' })],
      }),
      task({ id: 'ok-dep', run: () => 'ok' }),
      task({ id: 'only-on-fail', dependsOn: ['ok-dep'], runWhen: 'any-failed', run: () => 'should-skip' }),
    ]);
    const edgeRes = await new Scheduler().run(edgeGraph, {});
    expect(edgeRes.status).toBe('completed');
    expect(edgeRes.rootOutputs['empty-exp']).toEqual({});
    expect(edgeRes.rootOutputs['bool-false']).toEqual({ branch: 'else', outputs: { e: 2 } });
    expect(edgeRes.rootOutputs['soft-loop']).toMatchObject({ converged: false, iterations: 2 });
    expect(edgeRes.statuses['edge-composites/only-on-fail']).toBe('skipped');

    // Boolean false without an `else` case throws GraphError
    await expect(
      new Scheduler().run(
        defineGraph('bool-no-else', [
          branch({
            id: 'b',
            select: () => false,
            cases: { then: [task({ id: 't', run: () => 1 })] },
          }),
        ]),
        {},
      ),
    ).rejects.toThrow(GraphError);
  });

  it('covers agentTask throwOnFailure: false and AgentTaskError propagation on failure', async () => {
    const failingSandbox: SandboxExecutor = {
      confined: true,
      mechanism: 'seatbelt',
      verify: async () => ({ ok: true, confined: true, platform: process.platform, mechanism: 'seatbelt' }),
      checkHealth: async () => ({ ok: true, confined: true, platform: process.platform, mechanism: 'seatbelt' }),
      exec: async (): Promise<SandboxExecResult> => ({
        exitCode: 1,
        stdout: '',
        stderr: 'invalid api key',
        durationMs: 5,
        timedOut: false,
        cancelled: false,
      }),
    };
    const runner = new AgentRunner({ sandbox: failingSandbox, adapters: { claude: claude() }, rateLimitGate: 'none' });

    // throwOnFailure: false returns the failed AgentResponse directly
    const nonThrowing = defineGraph('agent-no-throw', [
      agentTask({
        id: 'ask',
        runner,
        throwOnFailure: false,
        request: () => ({ cwd: process.cwd(), prompt: 'hi' }),
      }),
    ]);
    const res = await new Scheduler().run(nonThrowing, {});
    expect(res.status).toBe('completed');
    expect((res.rootOutputs['ask'] as { ok: boolean }).ok).toBe(false);

    // Default throwOnFailure: true throws AgentTaskError (wrapped in GraphError)
    const throwing = defineGraph('agent-throws', [
      agentTask({
        id: 'ask',
        runner,
        request: () => ({ cwd: process.cwd(), prompt: 'hi' }),
      }),
    ]);
    let caught: unknown;
    try {
      await new Scheduler().run(throwing, {});
    } catch (err) {
      caught = err;
    }
    expect(caught).toBeInstanceOf(GraphError);
    expect((caught as GraphError).cause).toBeInstanceOf(AgentTaskError);
    expect(((caught as GraphError).cause as AgentTaskError).response.error?.kind).toBe('auth');
  });
});
