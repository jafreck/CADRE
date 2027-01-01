import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import {
  CHECKPOINT_SCHEMA_VERSION,
  GraphCycleError,
  GraphError,
  GraphLoopExhaustionError,
  GraphTimeoutError,
  LanePool,
  Scheduler,
  branch,
  chain,
  cloneJsonData,
  defineGraph,
  executeWithRetry,
  expand,
  forEach,
  invalidateCheckpoint,
  isValidSegment,
  loop,
  planDag,
  task,
  validateCheckpoint,
  type GraphCheckpoint,
  type GraphCheckpointAdapter,
  type GraphEvent,
  type LoopResult,
} from '@cadre-dev/framework/graph';
import { Scheduler as RootScheduler, planDag as rootPlanDag } from '@cadre-dev/framework';

function deferred<T = void>() {
  let resolve!: (value: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('@cadre-dev/framework/graph — planDag & exact decimal parity', () => {
  it('re-exports graph primitives from root @cadre-dev/framework', () => {
    expect(RootScheduler).toBe(Scheduler);
    expect(rootPlanDag).toBe(planDag);
  });

  it('matches all 9 golden plan-dag cases including scientific-notation weights', () => {
    const fixturePath = resolve(
      import.meta.dirname,
      '../../../../fixtures/golden/graph/plan-dag.json',
    );
    const fixture = JSON.parse(readFileSync(fixturePath, 'utf8')) as {
      cases: Array<{
        id: string;
        input: { nodes: Array<{ id: string; dependsOn?: string[]; weight?: number }>; completed?: string[] };
        expected: {
          topologicalOrder: string[];
          readyOrder: string[];
          maxDependencyDepth: number;
          maxConcurrentNodes: number;
          effectiveParallelWidth: number;
          serializationRatio: number;
          nodes: Record<
            string,
            {
              weight: number;
              criticalPathTail: number;
              remainingSerialSteps: number;
              downstreamIds: string[];
              downstreamCount: number;
            }
          >;
        };
      }>;
    };

    expect(fixture.cases).toHaveLength(9);
    for (const c of fixture.cases) {
      const plan = planDag({
        nodes: c.input.nodes,
        completed: c.input.completed ? new Set(c.input.completed) : undefined,
      });
      expect(plan.topologicalOrder, c.id).toEqual(c.expected.topologicalOrder);
      expect(plan.readyOrder, c.id).toEqual(c.expected.readyOrder);
      expect(plan.maxDependencyDepth, c.id).toBe(c.expected.maxDependencyDepth);
      expect(plan.maxConcurrentNodes, c.id).toBe(c.expected.maxConcurrentNodes);
      expect(plan.effectiveParallelWidth, c.id).toBeCloseTo(c.expected.effectiveParallelWidth, 6);
      expect(plan.serializationRatio, c.id).toBeCloseTo(c.expected.serializationRatio, 6);
      for (const [nodeId, exp] of Object.entries(c.expected.nodes)) {
        const actual = plan.nodes.get(nodeId);
        expect(actual, `${c.id}/${nodeId}`).toBeDefined();
        expect(actual!.weight).toBe(exp.weight);
        expect(actual!.criticalPathTail).toBe(exp.criticalPathTail);
        expect(actual!.remainingSerialSteps).toBe(exp.remainingSerialSteps);
        expect(actual!.downstreamIds).toEqual(exp.downstreamIds);
        expect(actual!.downstreamCount).toBe(exp.downstreamCount);
      }
    }
  });

  it('throws typed GraphCycleError and GraphError codes on invalid DAGs', () => {
    let cycleErr: unknown;
    try {
      planDag({
        nodes: [
          { id: 'a', dependsOn: ['b'] },
          { id: 'b', dependsOn: ['a'] },
        ],
      });
    } catch (e) {
      cycleErr = e;
    }
    expect(cycleErr).toBeInstanceOf(GraphCycleError);
    expect(cycleErr).toBeInstanceOf(GraphError);
    expect((cycleErr as GraphError).code).toBe('GRAPH_CYCLE');
    expect((cycleErr as GraphError).stack).toContain('GraphCycleError');

    try {
      planDag({ nodes: [{ id: 'a', weight: -1 }] });
      expect.unreachable();
    } catch (e) {
      expect(e).toBeInstanceOf(GraphError);
      expect((e as GraphError).code).toBe('GRAPH_NON_FINITE_VALUE');
    }

    try {
      planDag({ nodes: [{ id: 'a', weight: Number.NaN }] });
      expect.unreachable();
    } catch (e) {
      expect((e as GraphError).code).toBe('GRAPH_NON_FINITE_VALUE');
    }

    try {
      planDag({ nodes: [{ id: 'a' }, { id: 'a' }] });
      expect.unreachable();
    } catch (e) {
      expect((e as GraphError).code).toBe('GRAPH_DUPLICATE_NODE');
    }

    try {
      planDag({ nodes: [{ id: 'a', dependsOn: ['missing'] }] });
      expect.unreachable();
    } catch (e) {
      expect((e as GraphError).code).toBe('GRAPH_UNKNOWN_DEPENDENCY');
    }
  });
});

describe('@cadre-dev/framework/graph — primitives, typing, native JS outputs, and critical-path scheduling', () => {
  it('admits heavier critical-path tasks ahead of lighter siblings with atomic frontier handoff', async () => {
    const started: string[] = [];
    const graph = defineGraph('weighted-order', [
      task({ id: 'small', weight: 1, run: () => { started.push('small'); return 1; } }),
      task({ id: 'chain-a', weight: 2, run: () => { started.push('chain-a'); return 2; } }),
      task({ id: 'chain-b', dependsOn: ['chain-a'], weight: 5, run: () => { started.push('chain-b'); return 5; } }),
      task({ id: 'medium', weight: 4, run: () => { started.push('medium'); return 4; } }),
    ]);

    const res = await new Scheduler({ concurrency: 1 }).run(graph, {});
    expect(res.status).toBe('completed');
    expect(started).toEqual(['chain-a', 'chain-b', 'medium', 'small']);
  });

  it('preserves arbitrary non-JSON JS outputs (Map, Set, class instances) and full NodeRef<T> type inference', async () => {
    class Widget {
      constructor(readonly label: string, readonly map: Map<string, number>) {}
      double(key: string): number {
        return (this.map.get(key) ?? 0) * 2;
      }
    }

    const producer = task({
      id: 'produce',
      run: () => new Widget('alpha', new Map([['k', 21]])),
    });
    const consumer = task({
      id: 'consume',
      dependsOn: [producer],
      run: (ctx) => {
        const w: Widget | undefined = ctx.output(producer);
        expect(w).toBeInstanceOf(Widget);
        return new Set<number>([w!.double('k')]);
      },
    });
    const pick = branch({
      id: 'decide',
      dependsOn: [consumer],
      select: (ctx) => ctx.output(consumer)?.has(42) ?? false,
      cases: {
        then: [
          task({
            id: 'wrap',
            run: (ctx) => ({ sawSet: ctx.output(consumer) }),
          }),
        ],
        else: [task({ id: 'no', run: () => 'bad' })],
      },
    });

    const res = await new Scheduler().run(
      defineGraph('native-js-objects', [producer, consumer, pick]),
      {},
    );
    expect(res.status).toBe('completed');
    expect(res.rootOutputs['produce']).toBeInstanceOf(Widget);
    expect(res.rootOutputs['consume']).toBeInstanceOf(Set);
    const branchOut = res.rootOutputs['decide'] as { branch: string; outputs: { wrap: { sawSet: Set<number> } } };
    expect(branchOut.branch).toBe('then');
    expect(branchOut.outputs.wrap.sawSet).toBeInstanceOf(Set);
    expect(branchOut.outputs.wrap.sawSet.has(42)).toBe(true);
  });

  it('supports branch (string/boolean/undefined/unknown), loop (while/until/requireConvergence/catch), unified expand, chain, and forEach', async () => {
    // 1. Unified expand (build-only + discover+build), chain, forEach, boolean/undefined branch
    const g = defineGraph('composites', [
      expand({
        id: 'empty-exp',
        build: () => [],
      }),
      forEach({
        id: 'items',
        items: ['x', 'y'],
        build: (item) =>
          expand({
            id: `u-${item}`,
            build: () =>
              chain([
                task({ id: 'step1', run: () => item.toUpperCase() }),
                task({ id: 'step2', run: (ctx) => `${ctx.output<string>('step1')}!` }),
              ]),
          }),
      }),
      branch({
        id: 'skip-branch',
        select: () => undefined,
        cases: { a: [task({ id: 'a1', run: () => 1 })] },
      }),
      loop({
        id: 'while-skip',
        maxIterations: 3,
        while: () => false,
        body: [task({ id: 'never', run: () => 1 })],
      }),
      loop({
        id: 'prev-iter',
        maxIterations: 2,
        body: (i) => [
          task({
            id: 'step',
            run: (ctx) => {
              const prev = ctx.output<string>('step');
              const exactPrev = ctx.outputAt<string>('composites/prev-iter/iter-1/step');
              const exactStatus = ctx.statusAt('composites/prev-iter/iter-1/step');
              return i === 0 ? 'first' : `${prev}|${exactPrev}|${exactStatus}`;
            },
          }),
        ],
      }),
    ]);

    const res = await new Scheduler().run(g, {});
    expect(res.status).toBe('completed');
    expect(res.rootOutputs['empty-exp']).toEqual({});
    expect(res.rootOutputs['items']).toEqual({
      'u-x': { step1: 'X', step2: 'X!' },
      'u-y': { step1: 'Y', step2: 'Y!' },
    });
    expect(res.rootOutputs['skip-branch']).toEqual({ branch: undefined, outputs: {} });
    expect((res.rootOutputs['while-skip'] as LoopResult).skipped).toBe(true);
    expect(res.outputs['composites/prev-iter/iter-2/step']).toBe('first|first|completed');

    // 2. Unknown branch case throws GraphError
    await expect(
      new Scheduler().run(
        defineGraph('bad-branch', [
          branch({
            id: 'pick',
            select: () => 'ghost',
            cases: { a: [task({ id: 'a', run: () => 1 })] },
          }),
        ]),
        {},
      ),
    ).rejects.toThrow(GraphError);

    // 3. requireConvergence loop exhaustion throws GraphLoopExhaustionError with code GRAPH_CONVERGENCE_FAILED
    let exhaustErr: unknown;
    try {
      await new Scheduler().run(
        defineGraph('exhaust-loop', [
          loop({
            id: 'retry',
            maxIterations: 2,
            requireConvergence: true,
            until: () => false,
            body: [task({ id: 'check', run: () => 'not-yet' })],
          }),
        ]),
        {},
      );
    } catch (e) {
      exhaustErr = e;
    }
    expect(exhaustErr).toBeInstanceOf(GraphLoopExhaustionError);
    expect((exhaustErr as GraphError).code).toBe('GRAPH_CONVERGENCE_FAILED');
    expect((exhaustErr as GraphError).executionPath).toBe('exhaust-loop/retry');
  });
});

describe('@cadre-dev/framework/graph — failure policies, runWhen, and catch recovery', () => {
  it('supports fail-fast vs continue, runWhen (any-failed, always, custom predicate), and catch on all 4 primitives', async () => {
    // 1. continue policy + runWhen ('any-failed', 'always', custom predicate)
    const gContinue = defineGraph('failure-modes', [
      task({ id: 'ok', run: () => 'good' }),
      task({ id: 'broken', run: () => { throw new Error('fatal-err'); } }),
      task({ id: 'skipped', dependsOn: ['broken'], run: () => 'never' }),
      task({
        id: 'on-fail',
        dependsOn: ['broken'],
        runWhen: 'any-failed',
        run: (ctx) => `saw:${ctx.error('broken')?.message}`,
      }),
      task({
        id: 'always-report',
        dependsOn: ['ok', 'broken'],
        runWhen: 'always',
        run: (ctx) => ({ ok: ctx.status('ok'), broken: ctx.status('broken') }),
      }),
      task({
        id: 'custom-skip',
        dependsOn: ['ok'],
        runWhen: (ctx) => ctx.output<string>('ok') === 'nope',
        run: () => 'never',
      }),
      task({
        id: 'custom-run',
        dependsOn: ['ok'],
        runWhen: (ctx) => ctx.output<string>('ok') === 'good',
        run: () => 'ran',
      }),
    ]);

    const contRes = await new Scheduler().run(gContinue, {}, { onFailure: 'continue' });
    expect(contRes.status).toBe('failed');
    expect(contRes.statuses['failure-modes/skipped']).toBe('skipped');
    expect(contRes.statuses['failure-modes/custom-skip']).toBe('skipped');
    expect(contRes.rootOutputs['on-fail']).toBe('saw:fatal-err');
    expect(contRes.rootOutputs['always-report']).toEqual({ ok: 'completed', broken: 'failed' });
    expect(contRes.rootOutputs['custom-run']).toBe('ran');

    // 2. catch on task (releases slot before catch even at concurrency: 1!), branch, loop, and expand
    const gCatch = defineGraph('all-catch', [
      task({
        id: 't',
        run: () => { throw new Error('t-boom'); },
        catch: (_ctx, err) => [task({ id: 'fix', run: () => `t:${err.message}` })],
      }),
      branch({
        id: 'b',
        select: () => 'only',
        cases: { only: [task({ id: 'fail', run: () => { throw new Error('b-boom'); } })] },
        catch: (_ctx, err) => [task({ id: 'fix', run: () => `b:${err.causes[0]?.message}` })],
      }),
      loop({
        id: 'l',
        maxIterations: 1,
        body: [task({ id: 'fail', run: () => { throw new Error('l-boom'); } })],
        catch: (_ctx, err) => [task({ id: 'fix', run: () => `l:${err.causes[0]?.message}` })],
      }),
      expand({
        id: 'e',
        onFailure: 'continue',
        build: () => [
          task({ id: 'bad1', run: () => { throw new Error('e1'); } }),
          task({ id: 'bad2', run: () => { throw new Error('e2'); } }),
        ],
        catch: (_ctx, err) => [
          task({ id: 'fix', run: () => err.causes.map((c) => c.message).sort() }),
        ],
      }),
    ]);

    const catchRes = await new Scheduler({ concurrency: 1 }).run(gCatch, {});
    expect(catchRes.status).toBe('completed');
    expect(catchRes.rootOutputs['t']).toEqual({ fix: 't:t-boom' });
    expect(catchRes.rootOutputs['b']).toEqual({ fix: 'b:b-boom' });
    expect(catchRes.rootOutputs['l']).toEqual({ fix: 'l:l-boom' });
    expect(catchRes.rootOutputs['e']).toEqual({ fix: ['e1', 'e2'] });

    // 3. fail-fast aborts running siblings while still executing runWhen: 'any-failed' / 'always' cleanup
    const gate = deferred();
    let siblingAborted = false;
    let cleanupRan = false;
    const gFailFast = defineGraph('ff-cleanup', [
      task({
        id: 'slow-sibling',
        run: (ctx) =>
          new Promise<void>((_res, rej) => {
            gate.resolve();
            ctx.signal.addEventListener('abort', () => {
              siblingAborted = true;
              rej(new Error('sibling-aborted'));
            });
          }),
      }),
      task({
        id: 'boom',
        run: async () => {
          await gate.promise;
          throw new Error('primary-failure');
        },
      }),
      task({
        id: 'cleanup',
        dependsOn: ['slow-sibling', 'boom'],
        runWhen: 'always',
        run: () => {
          cleanupRan = true;
          return 'cleaned';
        },
      }),
    ]);

    let ffErr: unknown;
    try {
      await new Scheduler({ concurrency: 2 }).run(gFailFast, {});
    } catch (e) {
      ffErr = e;
    }
    expect(ffErr).toBeInstanceOf(GraphError);
    expect((ffErr as GraphError).message).toBe('primary-failure');
    expect((ffErr as GraphError).cause).toBeInstanceOf(Error);
    expect((ffErr as GraphError).stack).toBeDefined();
    expect(siblingAborted).toBe(true);
    expect(cleanupRan).toBe(true);
  });
});

describe('@cadre-dev/framework/graph — LanePool, multi-slot reservation, shared Scheduler, and retries', () => {
  it('enforces multi-slot head-of-line reservation, forbids slots: 0, and shares capacity across concurrent runs + runSlot', async () => {
    expect(() => new LanePool({ concurrency: 0 })).toThrow(GraphError);
    expect(() => new LanePool({ lanes: { bad: Number.NaN } })).toThrow(GraphError);

    const scheduler = new Scheduler({ lanes: { compute: 2 } });

    // slots: 0 is rejected upfront with GRAPH_INVALID_SLOTS
    await expect(
      scheduler.run(
        defineGraph('zero-slots', [task({ id: 'z', lane: 'compute', slots: 0, run: () => 1 })]),
        {},
      ),
    ).rejects.toMatchObject({ code: 'GRAPH_INVALID_SLOTS' });

    // unknown lane rejected upfront with GRAPH_INVALID_LANE
    await expect(
      scheduler.run(
        defineGraph('bad-lane', [task({ id: 'x', lane: 'missing', run: () => 1 })]),
        {},
      ),
    ).rejects.toMatchObject({ code: 'GRAPH_INVALID_LANE' });

    // Head-of-line multi-slot reservation: 2-slot heavy task is NOT starved by 1-slot light task
    const order: string[] = [];
    const firstLease = await scheduler.acquireSlot({ lane: 'compute', slots: 1 });
    expect(scheduler.getLaneStats('compute')).toEqual({ capacity: 2, activeSlots: 1, queued: 0 });

    const heavyGraph = scheduler.run(
      defineGraph('heavy-g', [
        task({
          id: 'heavy',
          lane: 'compute',
          slots: 2,
          weight: 10,
          run: () => { order.push('heavy-2slot'); return 'H'; },
        }),
      ]),
      {},
    );
    const lightSlot = scheduler.runSlot(
      () => { order.push('light-1slot'); return 'L'; },
      { lane: 'compute', slots: 1, weight: 1 },
    );

    await new Promise((r) => setTimeout(r, 20));
    expect(order).toEqual([]);
    firstLease.release();
    firstLease.release(); // idempotent

    await Promise.all([heavyGraph, lightSlot]);
    expect(order).toEqual(['heavy-2slot', 'light-1slot']);
    expect(scheduler.getLaneStats('compute').activeSlots).toBe(0);
  });

  it('tracks independent maxAttempts vs maxInfraRetries budgets, retryAfterMs, and backoff curves', async () => {
    // 1. In-graph task retry with independent infra + logical budgets and retryAfterMs
    const retryEvents: Array<{ attempt: number; infra: boolean; delayMs: number }> = [];
    let calls = 0;
    const g = defineGraph('retry-graph', [
      task({
        id: 'flaky',
        retry: {
          maxAttempts: 2,
          maxInfraRetries: 2,
          backoff: 'linear',
          baseDelayMs: 5,
          maxDelayMs: 25,
          isTransient: (e) => Boolean((e as { transient?: boolean }).transient),
          retryAfterMs: (e) => (e as { retryAfter?: number }).retryAfter,
          onRetry: (ev) => {
            retryEvents.push({ attempt: ev.attempt, infra: ev.infra, delayMs: ev.delayMs });
          },
        },
        run: (ctx) => {
          calls += 1;
          if (calls === 1) throw Object.assign(new Error('rate-limit'), { transient: true, retryAfter: 3 });
          if (calls === 2) throw new Error('logical-1');
          return { attempt: ctx.attempt, calls };
        },
      }),
    ]);

    const res = await new Scheduler().run(g, {});
    expect(res.rootOutputs['flaky']).toEqual({ attempt: 2, calls: 3 });
    expect(retryEvents).toEqual([
      { attempt: 1, infra: true, delayMs: 3 },
      { attempt: 1, infra: false, delayMs: 5 },
    ]);

    // 2. Standalone executeWithRetry with injectable zero-delay sleep & exponential backoff
    const sleptMs: number[] = [];
    let standaloneCalls = 0;
    const outcome = await executeWithRetry(
      async () => {
        standaloneCalls += 1;
        if (standaloneCalls <= 2) throw Object.assign(new Error('503'), { transient: true });
        if (standaloneCalls === 3) throw new Error('logical');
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
    expect(outcome).toEqual({ value: 'ok', attempt: 2, infraRetries: 2 });
    expect(sleptMs).toEqual([1_000, 2_000, 1_000]);
  });
});

describe('@cadre-dev/framework/graph — versioned checkpoints, structural validation, and cancellation', () => {
  it('persists schemaVersion: 1 checkpoints, supports FlushCheckpoint, resume without re-running, invalidateCheckpoint, and upfront GRAPH_CHECKPOINT_MISMATCH', async () => {
    // Segment & JSON guards
    expect(isValidSegment('valid_seg-1')).toBe(true);
    for (const bad of ['', '.', '..', '__proto__', 'a/b', 'a\\b', 'a\0b', 42]) {
      expect(isValidSegment(bad)).toBe(false);
    }
    expect(() => cloneJsonData(Number.NaN)).toThrow(GraphError);
    expect(() => cloneJsonData(new Date())).toThrow(GraphError);

    let saved: GraphCheckpoint | null = null;
    const adapter: GraphCheckpointAdapter = {
      load: () => saved,
      save: (snap) => { saved = snap; },
    };

    let discoverCalls = 0;
    let aCalls = 0;
    let bCalls = 0;
    let shouldFailB = true;

    const makeGraph = () =>
      defineGraph('cp-workflow', [
        task({
          id: 'init',
          run: async (ctx) => {
            ctx.setMetadata('owner', 'cadre');
            ctx.setMetadata('keep', 'yes');
            await ctx.flushCheckpoint();
            return ctx.getMetadata<string>('owner');
          },
        }),
        expand({
          id: 'group',
          dependsOn: ['init'],
          discover: () => {
            discoverCalls += 1;
            return ['a', 'b'];
          },
          build: (keys) =>
            keys.map((key) =>
              task({
                id: key,
                dependsOn: key === 'b' ? ['a'] : undefined,
                run: () => {
                  if (key === 'a') {
                    aCalls += 1;
                    return 'A-out';
                  }
                  bCalls += 1;
                  if (shouldFailB) throw new Error('b-boom');
                  return 'B-out';
                },
              }),
            ),
        }),
      ]);

    const scheduler = new Scheduler({ concurrency: 1 });
    await expect(scheduler.run(makeGraph(), {}, { checkpoint: adapter })).rejects.toThrow('b-boom');
    expect(saved).not.toBeNull();
    expect(saved!.schemaVersion).toBe(CHECKPOINT_SCHEMA_VERSION);
    expect(saved!.metadata).toEqual({ owner: 'cadre', keep: 'yes' });
    expect(saved!.manifests['cp-workflow/group']).toEqual(['a', 'b']);
    expect(discoverCalls).toBe(1);
    expect(aCalls).toBe(1);
    expect(bCalls).toBe(1);

    // Upfront structural validation rejects mismatched schemaVersion / graphId / unknown node
    const badVersion = { ...saved!, schemaVersion: 99 as unknown as 1 };
    expect(() => validateCheckpoint(makeGraph(), badVersion)).toThrow(GraphError);
    await expect(scheduler.resume(makeGraph(), badVersion, {})).rejects.toMatchObject({
      code: 'GRAPH_CHECKPOINT_MISMATCH',
    });

    const badGraph = { ...saved!, graphId: 'other-graph' };
    await expect(scheduler.resume(makeGraph(), badGraph, {})).rejects.toMatchObject({
      code: 'GRAPH_CHECKPOINT_MISMATCH',
    });

    // Resume: init, discover, and 'a' must NOT re-run!
    shouldFailB = false;
    const resumed = await scheduler.run(makeGraph(), {}, { checkpoint: adapter });
    expect(resumed.status).toBe('completed');
    expect(discoverCalls).toBe(1);
    expect(aCalls).toBe(1);
    expect(bCalls).toBe(2);
    expect(resumed.rootOutputs['group']).toEqual({ a: 'A-out', b: 'B-out' });

    // Invalidate 'group' and metadata key 'owner'
    const pruned = invalidateCheckpoint(saved!, (seg) => seg === 'group', {
      shouldInvalidateMetadataKey: (k) => k === 'owner',
    });
    expect(pruned.status).toBe('running');
    expect(pruned.manifests['cp-workflow/group']).toBeUndefined();
    expect(pruned.outputs['cp-workflow/group/a']).toBeUndefined();
    expect(pruned.outputs['cp-workflow/init']).toBe('cadre');
    expect(pruned.metadata).toEqual({ keep: 'yes' });
  });

  it('drains AbortSignal cancellation cleanly, enforces task/graph timeouts, and emits structured GraphEvents', async () => {
    const events: GraphEvent[] = [];

    // 1. Pre-aborted AbortSignal -> status: 'cancelled' without executing tasks
    let ran = false;
    const preAborted = new AbortController();
    preAborted.abort(new Error('already-aborted'));
    const preRes = await new Scheduler().run(
      defineGraph('pre-abort', [task({ id: 'a', run: () => { ran = true; } })]),
      {},
      { signal: preAborted.signal },
    );
    expect(preRes.status).toBe('cancelled');
    expect(ran).toBe(false);

    // 2. Mid-run AbortSignal -> cancels in-flight task and frees all lane slots
    const scheduler = new Scheduler({ concurrency: 1 });
    const midAc = new AbortController();
    const started = deferred();
    const runPromise = scheduler.run(
      defineGraph('mid-abort', [
        task({
          id: 'wait',
          run: (ctx) =>
            new Promise<void>((_res, rej) => {
              started.resolve();
              ctx.signal.addEventListener('abort', () => rej(new Error('aborted')));
            }),
        }),
      ]),
      {},
      { signal: midAc.signal, onEvent: (ev) => { events.push(ev); } },
    );
    await started.promise;
    midAc.abort(new Error('user-cancel'));
    const midRes = await runPromise;
    expect(midRes.status).toBe('cancelled');
    expect(scheduler.getLaneStats('default').activeSlots).toBe(0);
    expect(events.some((e) => e.type === 'node-cancelled')).toBe(true);

    // 3. Task timeoutMs triggers GraphTimeoutError even when run() ignores ctx.signal
    let timeoutErr: unknown;
    try {
      await new Scheduler().run(
        defineGraph('uncoop-timeout', [
          task({
            id: 'hang',
            timeoutMs: 30,
            run: () => new Promise(() => undefined),
          }),
        ]),
        {},
      );
    } catch (e) {
      timeoutErr = e;
    }
    expect(timeoutErr).toBeInstanceOf(GraphTimeoutError);
    expect((timeoutErr as GraphError).code).toBe('GRAPH_TIMEOUT');

    // 4. Graph-level timeoutMs returns status: 'timed-out'
    const graphTimeoutRes = await new Scheduler().run(
      defineGraph('graph-timeout', [
        task({
          id: 'slow',
          run: (ctx) =>
            new Promise<void>((_res, rej) => {
              ctx.signal.addEventListener('abort', () => rej(new Error('timed-out')));
            }),
        }),
      ]),
      {},
      { timeoutMs: 30 },
    );
    expect(graphTimeoutRes.status).toBe('timed-out');
  });

  it('replays branch select and re-evaluates loop until on checkpoint resume without re-running completed iterations', async () => {
    let saved: GraphCheckpoint | null = null;
    const adapter: GraphCheckpointAdapter = { load: () => saved, save: (s) => { saved = s; } };

    let selectCalls = 0;
    let workCalls = 0;
    let untilCalls = 0;
    let failFirstUntil = true;

    const makeGraph = () =>
      defineGraph('loop-branch-resume', [
        branch({
          id: 'pick',
          select: () => { selectCalls += 1; return 'go'; },
          cases: {
            go: [
              loop({
                id: 'iter',
                maxIterations: 3,
                until: (ctx, iteration) => {
                  untilCalls += 1;
                  if (failFirstUntil && untilCalls === 1) {
                    throw new Error('crash-during-until');
                  }
                  return iteration >= 1 && ctx.output<string>('work') === 'done-1';
                },
                body: (i) => [
                  task({
                    id: 'work',
                    run: () => {
                      workCalls += 1;
                      return `done-${i + 1}`;
                    },
                  }),
                ],
              }),
            ],
          },
        }),
      ]);

    const scheduler = new Scheduler();
    await expect(scheduler.run(makeGraph(), {}, { checkpoint: adapter })).rejects.toThrow('crash-during-until');
    expect(selectCalls).toBe(1);
    expect(workCalls).toBe(1);
    expect(untilCalls).toBe(1);

    // Resume: select() and iter-1/work MUST NOT re-run; until() re-evaluates and converges immediately!
    failFirstUntil = false;
    const resumed = await scheduler.run(makeGraph(), {}, { checkpoint: adapter });
    expect(resumed.status).toBe('completed');
    expect(selectCalls).toBe(1);
    expect(workCalls).toBe(1);
    expect(untilCalls).toBe(2);
    const branchOut = resumed.rootOutputs['pick'] as { branch: string; outputs: { iter: LoopResult } };
    expect(branchOut.branch).toBe('go');
    expect(branchOut.outputs.iter.converged).toBe(true);
    expect(branchOut.outputs.iter.iterations).toBe(1);
  });

  it('preserves both iter-1 and iter-2 outputs when resuming a multi-iteration dynamic loop', async () => {
    let saved: GraphCheckpoint | null = null;
    const adapter: GraphCheckpointAdapter = { load: () => saved, save: (s) => { saved = s; } };

    let iter1Runs = 0;
    let iter2Runs = 0;
    let failIter2 = true;

    const makeGraph = () =>
      defineGraph('dyn-loop-resume', [
        loop({
          id: 'rounds',
          maxIterations: 2,
          body: (i) => [
            task({
              id: 'work',
              run: () => {
                if (i === 0) {
                  iter1Runs += 1;
                  return { round: 1, tag: 'first' };
                }
                iter2Runs += 1;
                if (failIter2) {
                  throw new Error('iter-2-boom');
                }
                return { round: 2, tag: 'second' };
              },
            }),
          ],
        }),
      ]);

    const scheduler = new Scheduler({ concurrency: 1 });
    await expect(scheduler.run(makeGraph(), {}, { checkpoint: adapter })).rejects.toThrow('iter-2-boom');
    expect(iter1Runs).toBe(1);
    expect(iter2Runs).toBe(1);

    failIter2 = false;
    const resumed = await scheduler.run(makeGraph(), {}, { checkpoint: adapter });
    expect(resumed.status).toBe('completed');
    expect(iter1Runs).toBe(1);
    expect(iter2Runs).toBe(2);

    const loopRes = resumed.rootOutputs['rounds'] as LoopResult;
    expect(loopRes.iterations).toBe(2);
    expect(loopRes.outputs).toEqual([
      { work: { round: 1, tag: 'first' } },
      { work: { round: 2, tag: 'second' } },
    ]);
  });

  it('populates result.checkpoint.outputs without an adapter so invalidateCheckpoint + resume preserves upstream JSON outputs', async () => {
    let upCalls = 0;
    let downCalls = 0;

    const makeGraph = () =>
      defineGraph('no-adapter-cp', [
        task({
          id: 'up',
          run: () => {
            upCalls += 1;
            return { value: 42, label: 'upstream' };
          },
        }),
        task({
          id: 'native-only',
          run: () => new Map([['k', 'v']]),
        }),
        task({
          id: 'down',
          dependsOn: ['up'],
          run: (ctx) => {
            downCalls += 1;
            const up = ctx.output<{ value: number; label: string }>('up');
            return `${up?.label}:${up?.value}:run-${downCalls}`;
          },
        }),
      ]);

    const scheduler = new Scheduler({ concurrency: 2 });
    const first = await scheduler.run(makeGraph(), {});
    expect(first.status).toBe('completed');
    expect(first.rootOutputs['native-only']).toBeInstanceOf(Map);
    expect(first.checkpoint.outputs['no-adapter-cp/up']).toEqual({ value: 42, label: 'upstream' });
    expect(first.checkpoint.outputs['no-adapter-cp/native-only']).toBeUndefined();
    expect(upCalls).toBe(1);
    expect(downCalls).toBe(1);

    const invalidated = invalidateCheckpoint(first.checkpoint, (seg) => seg === 'down');
    const resumed = await scheduler.resume(makeGraph(), invalidated, {});
    expect(resumed.status).toBe('completed');
    expect(upCalls).toBe(1);
    expect(downCalls).toBe(2);
    expect(resumed.rootOutputs['down']).toBe('upstream:42:run-2');
  });

  it('does not hang when retry.onRetry throws or rejects', async () => {
    let calls = 0;
    const scheduler = new Scheduler({ concurrency: 1 });
    const res = await scheduler.run(
      defineGraph('throwing-on-retry', [
        task({
          id: 'flaky',
          retry: {
            maxAttempts: 3,
            backoff: 'fixed',
            baseDelayMs: 1,
            onRetry: ({ attempt }) => {
              if (attempt === 1) throw new Error('sync-on-retry-boom');
              return Promise.reject(new Error('async-on-retry-boom'));
            },
          },
          run: () => {
            calls += 1;
            if (calls < 3) throw new Error(`fail-${calls}`);
            return 'eventually-succeeded';
          },
        }),
      ]),
      {},
    );

    expect(res.status).toBe('completed');
    expect(calls).toBe(3);
    expect(res.rootOutputs['flaky']).toBe('eventually-succeeded');
    expect(scheduler.getLaneStats('default').activeSlots).toBe(0);
  });

  it('supports per-attempt timeoutMs with catch and retry, and lazily registers high-bound static loops', async () => {
    const scheduler = new Scheduler({ concurrency: 2 });

    // 1. timeoutMs + catch receives uncancelled ctx.signal
    let catchSignalAborted: boolean | undefined;
    const catchRes = await scheduler.run(
      defineGraph('ts-timeout-catch', [
        task({
          id: 'slow',
          timeoutMs: 20,
          run: () => new Promise(() => undefined),
          catch: (ctx, err) => {
            catchSignalAborted = ctx.signal.aborted;
            expect(err).toBeInstanceOf(GraphTimeoutError);
            return [
              task({
                id: 'recover',
                run: (c) => {
                  expect(c.signal.aborted).toBe(false);
                  return 'caught-timeout';
                },
              }),
            ];
          },
        }),
      ]),
      {},
    );
    expect(catchRes.status).toBe('completed');
    expect(catchSignalAborted).toBe(false);
    expect(catchRes.rootOutputs['slow']).toEqual({ recover: 'caught-timeout' });

    // 2. timeoutMs + retry honors maxAttempts and shouldRetry
    let timeoutAttempts = 0;
    const retryRes = await scheduler.run(
      defineGraph('ts-timeout-retry', [
        task({
          id: 'retry-timeout',
          timeoutMs: 20,
          retry: {
            maxAttempts: 2,
            backoff: 'fixed',
            baseDelayMs: 1,
            shouldRetry: (err) => err instanceof GraphTimeoutError,
          },
          run: (ctx) => {
            expect(ctx.signal.aborted).toBe(false);
            timeoutAttempts += 1;
            if (timeoutAttempts === 1) {
              return new Promise<string>(() => undefined);
            }
            return `ok-attempt-${ctx.attempt}`;
          },
        }),
      ]),
      {},
    );
    expect(retryRes.status).toBe('completed');
    expect(timeoutAttempts).toBe(2);
    expect(retryRes.rootOutputs['retry-timeout']).toBe('ok-attempt-2');

    // 3. Static loop with huge maxIterations registers lazily without OOM
    const hugeLoopRes = await scheduler.run(
      defineGraph('ts-lazy-loop', [
        loop({
          id: 'huge',
          maxIterations: 1_000_000,
          until: (_ctx, iter) => iter >= 2,
          body: [task({ id: 's', run: () => 'v' })],
        }),
      ]),
      {},
    );
    expect(hugeLoopRes.status).toBe('completed');
    expect((hugeLoopRes.rootOutputs['huge'] as LoopResult).iterations).toBe(2);
    expect(scheduler.getLaneStats('default').activeSlots).toBe(0);
  });
});
