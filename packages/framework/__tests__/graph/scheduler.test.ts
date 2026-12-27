import { describe, expect, it } from 'vitest';
import type { SandboxExecResult, SandboxExecutor } from '@cadre-dev/framework/sandbox';
import { AgentRunner, claude } from '@cadre-dev/framework/agent';
import {
  agentTask,
  branch,
  chain,
  defineGraph,
  executeWithRetry,
  expand,
  forEach,
  GraphCycleError,
  GraphError,
  GraphLoopExhaustionError,
  GraphTimeoutError,
  invalidateCheckpoint,
  loop,
  planDag,
  Scheduler,
  task,
  type GraphCheckpoint,
  type GraphCheckpointAdapter,
  type GraphEvent,
  type LoopResult,
} from '@cadre-dev/framework/graph';

function deferred<T = void>() {
  let resolve!: (value: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('Weighted DAG planning (planDag)', () => {
  it('computes exact decimal critical-path tails and ready ordering', () => {
    const plan = planDag({
      nodes: [
        { id: 'light', weight: 0.1 },
        { id: 'heavy-root', weight: 0.2 },
        { id: 'heavy-leaf', dependsOn: ['heavy-root'], weight: 0.1 },
      ],
    });
    expect(plan.nodes.get('heavy-root')?.criticalPathTail).toBe(0.3);
    expect(plan.nodes.get('heavy-root')?.downstreamIds).toEqual(['heavy-leaf']);
    expect(plan.readyOrder).toEqual(['heavy-root', 'heavy-leaf', 'light']);
  });

  it('rejects dependency cycles with GraphCycleError', () => {
    expect(() =>
      planDag({
        nodes: [
          { id: 'a', dependsOn: ['b'] },
          { id: 'b', dependsOn: ['a'] },
        ],
      }),
    ).toThrow(GraphCycleError);
  });
});

describe('Weighted Ready-DAG Scheduler', () => {
  it('admits heavier critical-path tasks ahead of lighter ready siblings', async () => {
    const started: string[] = [];
    const graph = defineGraph('weighted-order', [
      task({ id: 'small', weight: 1, run: async () => { started.push('small'); return 1; } }),
      task({ id: 'chain-a', weight: 2, run: async () => { started.push('chain-a'); return 2; } }),
      task({ id: 'chain-b', dependsOn: ['chain-a'], weight: 5, run: async () => { started.push('chain-b'); return 5; } }),
      task({ id: 'medium', weight: 4, run: async () => { started.push('medium'); return 4; } }),
    ]);

    const scheduler = new Scheduler({ concurrency: 1 });
    const res = await scheduler.run(graph, {});
    expect(res.status).toBe('completed');
    // chain-a has criticalPathTail = 7 -> runs first, unlocking chain-b (tail=5) ahead of medium (tail=4) and small (tail=1)!
    expect(started).toEqual(['chain-a', 'chain-b', 'medium', 'small']);
  });

  it('supports named concurrency lanes and zero-slot tasks concurrently', async () => {
    let activeAgents = 0;
    let maxAgents = 0;
    let activeVerify = 0;
    let maxVerify = 0;

    const scheduler = new Scheduler({ lanes: { agent: 2, verify: 1 } });
    const graph = defineGraph('lanes', [
      task({
        id: 'prep',
        slots: 0,
        run: () => [1, 2, 3],
      }),
      forEach({
        id: 'items',
        dependsOn: ['prep'],
        items: (ctx) => ctx.output<number[]>('prep')!,
        build: (n) =>
          expand({
            id: `u${n}`,
            plan: () =>
              chain([
                task({
                  id: 'code',
                  lane: 'agent',
                  run: async () => {
                    activeAgents += 1;
                    maxAgents = Math.max(maxAgents, activeAgents);
                    await new Promise((r) => setTimeout(r, 25));
                    activeAgents -= 1;
                    return n * 10;
                  },
                }),
                task({
                  id: 'test',
                  lane: 'verify',
                  run: async (ctx) => {
                    activeVerify += 1;
                    maxVerify = Math.max(maxVerify, activeVerify);
                    await new Promise((r) => setTimeout(r, 20));
                    activeVerify -= 1;
                    return ctx.output<number>('code')! + 1;
                  },
                }),
              ]),
          }),
      }),
    ]);

    const res = await scheduler.run(graph, {});
    expect(res.status).toBe('completed');
    expect(maxAgents).toBe(2);
    expect(maxVerify).toBe(1);
    expect(res.rootOutputs['items']).toEqual({
      u1: { code: 10, test: 11 },
      u2: { code: 20, test: 21 },
      u3: { code: 30, test: 31 },
    });
  });

  it('splices branch, loop, and nested expand->loop->branch into ONE global weighted scheduler', async () => {
    const timeline: string[] = [];
    const attemptsByUnit: Record<string, number> = { heavy: 0, light: 0 };

    const fixedGraph = defineGraph('nested-dynamic', [
      task({
        id: 'plan',
        slots: 0,
        run: () => [
          { id: 'light', weight: 1 },
          { id: 'heavy', weight: 10 },
        ],
      }),
      expand({
        id: 'units',
        dependsOn: ['plan'],
        discover: (ctx) => ctx.output<Array<{ id: string; weight: number }>>('plan')!,
        build: (units) =>
          units.map((u) =>
            loop({
              id: u.id,
              weight: u.weight,
              maxIterations: 3,
              requireConvergence: true,
              until: (ctx) => ctx.output<{ branch?: string }>('verdict')?.branch === 'pass',
              body: () => [
                task({
                  id: 'work',
                  weight: u.weight,
                  run: async () => {
                    attemptsByUnit[u.id] = (attemptsByUnit[u.id] ?? 0) + 1;
                    timeline.push(`${u.id}:iter-${attemptsByUnit[u.id]}`);
                    return attemptsByUnit[u.id];
                  },
                }),
                branch({
                  id: 'verdict',
                  dependsOn: ['work'],
                  select: (ctx) => (ctx.output<number>('work')! >= 2 ? 'pass' : 'fail'),
                  cases: {
                    pass: [task({ id: 'done', slots: 0, run: () => ({ ok: true }) })],
                    fail: [task({ id: 'retry', slots: 0, run: () => ({ ok: false }) })],
                  },
                }),
              ],
            }),
          ),
      }),
    ]);

    const scheduler = new Scheduler({ concurrency: 1 });
    const res = await scheduler.run(fixedGraph, {});
    expect(res.status).toBe('completed');
    // Even though `light` was declared first, `heavy` (weight 10) wins iteration 1 over `light` (weight 1)
    // and wins iteration 2 over `light:iter-2` once both are ready in the global weighted queue!
    expect(timeline[0]).toBe('heavy:iter-1');
    expect(timeline.indexOf('heavy:iter-2')).toBeLessThan(timeline.indexOf('light:iter-2'));
    const unitsOut = res.rootOutputs['units'] as Record<string, LoopResult>;
    expect(unitsOut['heavy']?.converged).toBe(true);
    expect(unitsOut['heavy']?.iterations).toBe(2);
    expect(unitsOut['light']?.converged).toBe(true);
  });

  it('throws GraphLoopExhaustionError when requireConvergence loop exhausts maxIterations', async () => {
    const g = defineGraph('exhaust', [
      loop({
        id: 'retry',
        maxIterations: 2,
        requireConvergence: true,
        until: () => false,
        body: [task({ id: 'step', run: () => 'nope' })],
      }),
    ]);
    await expect(new Scheduler().run(g, {})).rejects.toThrow(GraphLoopExhaustionError);
  });

  it('composes agentTask and deterministic steps with unified transient retry', async () => {
    let agentCalls = 0;
    const mockSandbox: SandboxExecutor = {
      confined: true,
      mechanism: 'seatbelt',
      verify: async () => ({ ok: true, confined: true, platform: process.platform, mechanism: 'seatbelt' }),
      checkHealth: async () => ({ ok: true, confined: true, platform: process.platform, mechanism: 'seatbelt' }),
      exec: async (): Promise<SandboxExecResult> => {
        agentCalls += 1;
        if (agentCalls === 1) {
          return { exitCode: 1, stdout: '', stderr: '503 service unavailable', durationMs: 5, timedOut: false, cancelled: false };
        }
        return {
          exitCode: 0,
          stdout: JSON.stringify({ type: 'result', subtype: 'success', result: 'patched' }),
          stderr: '',
          durationMs: 10,
          timedOut: false,
          cancelled: false,
        };
      },
    };
    const runner = new AgentRunner({
      sandbox: mockSandbox,
      adapters: { claude: claude() },
      rateLimitGate: 'none',
    });

    const g = defineGraph('agent-plus-det', [
      agentTask({
        id: 'write-code',
        runner,
        retry: { maxAttempts: 1, maxInfraRetries: 2, baseDelayMs: 5 },
        request: () => ({ cwd: process.cwd(), prompt: 'implement feature' }),
        mapResult: (res) => res.text,
      }),
      task({
        id: 'verify',
        dependsOn: ['write-code'],
        run: (ctx) => `${ctx.output<string>('write-code')}:verified`,
      }),
    ]);

    const result = await new Scheduler().run(g, {});
    expect(agentCalls).toBe(2); // 1 transient infra retry preserved logical attempt!
    expect(result.rootOutputs['verify']).toBe('patched:verified');
  });

  it('supports runWhen (any-failed / always), onError recovery, and continue failure policy', async () => {
    const g = defineGraph('failure-handling', [
      task({ id: 'ok-branch', run: () => 'good' }),
      task({
        id: 'recovered',
        run: () => { throw new Error('boom'); },
        onError: (_ctx, err) => `recovered:${err.message}`,
      }),
      task({ id: 'broken', run: () => { throw new Error('fatal'); } }),
      task({ id: 'skipped-child', dependsOn: ['broken'], run: () => 'never' }),
      task({
        id: 'on-fail',
        dependsOn: ['broken'],
        runWhen: 'any-failed',
        run: (ctx) => `saw:${ctx.error('broken')?.message}`,
      }),
      task({
        id: 'always-report',
        dependsOn: ['ok-branch', 'broken'],
        runWhen: 'always',
        run: (ctx) => ({
          okStatus: ctx.status('ok-branch'),
          brokenStatus: ctx.status('broken'),
        }),
      }),
    ]);

    const res = await new Scheduler().run(g, {}, { onFailure: 'continue' });
    expect(res.status).toBe('failed');
    expect(res.rootOutputs['recovered']).toBe('recovered:boom');
    expect(res.statuses['failure-handling/skipped-child']).toBe('skipped');
    expect(res.rootOutputs['on-fail']).toBe('saw:fatal');
    expect(res.rootOutputs['always-report']).toEqual({ okStatus: 'completed', brokenStatus: 'failed' });
  });

  it('persists and resumes prefix-tree checkpoints across expand/branch without re-running completed work', async () => {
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
      defineGraph('resume-test', [
        expand({
          id: 'group',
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
                  if (shouldFailB) throw new Error('transient');
                  return 'B-out';
                },
              }),
            ),
        }),
      ]);

    const scheduler = new Scheduler({ concurrency: 1 });
    await expect(scheduler.run(makeGraph(), {}, { checkpoint: adapter })).rejects.toThrow('transient');
    expect(discoverCalls).toBe(1);
    expect(aCalls).toBe(1);
    expect(bCalls).toBe(1);

    // Resume: discover and 'a' must NOT rerun!
    shouldFailB = false;
    const resumed = await scheduler.run(makeGraph(), {}, { checkpoint: adapter });
    expect(resumed.status).toBe('completed');
    expect(discoverCalls).toBe(1);
    expect(aCalls).toBe(1);
    expect(bCalls).toBe(2);
    expect(resumed.rootOutputs['group']).toEqual({ a: 'A-out', b: 'B-out' });

    // Invalidate 'group' segment -> clears group and its children
    const pruned = invalidateCheckpoint(saved!, (seg) => seg === 'group');
    expect(pruned.status).toBe('running');
    expect(Object.keys(pruned.outputs)).toEqual([]);
    expect(Object.keys(pruned.decisions)).toEqual([]);
  });

  it('enforces task timeoutMs and shares slots across concurrent graphs & runSlot', async () => {
    const gTimeout = defineGraph('timeout-graph', [
      task({
        id: 'slow',
        timeoutMs: 40,
        run: (ctx) => new Promise((_res, rej) => {
          ctx.signal.addEventListener('abort', () => rej(new Error('aborted')));
        }),
      }),
    ]);
    await expect(new Scheduler().run(gTimeout, {})).rejects.toThrow(GraphTimeoutError);

    // Shared Scheduler across direct runSlot + graph run
    const shared = new Scheduler({ concurrency: 1 });
    const gate = deferred();
    const order: string[] = [];

    const slotJob = shared.runSlot(async () => {
      order.push('external-start');
      await gate.promise;
      order.push('external-end');
    });

    const graphJob = shared.run(
      defineGraph('shared-graph', [
        task({ id: 't1', run: () => { order.push('graph-t1'); return 'ok'; } }),
      ]),
      {},
    );

    await new Promise((r) => setTimeout(r, 20));
    expect(order).toEqual(['external-start']);
    gate.resolve();
    await Promise.all([slotJob, graphJob]);
    expect(order).toEqual(['external-start', 'external-end', 'graph-t1']);
  });

  it('enforces task timeoutMs even when run() ignores ctx.signal', async () => {
    const g = defineGraph('uncooperative-timeout', [
      task({
        id: 'hang',
        timeoutMs: 35,
        run: () => new Promise(() => {
          // Intentionally never settles and ignores ctx.signal
        }),
      }),
    ]);
    await expect(new Scheduler().run(g, {})).rejects.toThrow(GraphTimeoutError);
  });

  it('re-evaluates loop until on checkpoint resume and preserves ctx.status() for prior iterations', async () => {
    let saved: GraphCheckpoint | null = null;
    const adapter: GraphCheckpointAdapter = {
      load: () => saved,
      save: (snap) => { saved = snap; },
    };

    let workCalls = 0;
    let untilCalls = 0;
    let sawPriorStatus: string | undefined;

    const makeGraph = (throwOnFirstUntil: boolean) =>
      defineGraph('loop-resume', [
        loop({
          id: 'iter-loop',
          maxIterations: 3,
          until: (ctx, iter) => {
            untilCalls += 1;
            sawPriorStatus = ctx.status('work');
            if (throwOnFirstUntil && untilCalls === 1) {
              throw new Error('crash-during-until');
            }
            return iter >= 1 && ctx.output<string>('work') === 'done-1';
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
      ]);

    const scheduler = new Scheduler();
    await expect(scheduler.run(makeGraph(true), {}, { checkpoint: adapter })).rejects.toThrow('crash-during-until');
    expect(workCalls).toBe(1);
    expect(untilCalls).toBe(1);

    // Resume: must re-run `until` for iter-1 (converging immediately!) without executing iter-2!
    const resumed = await scheduler.run(makeGraph(false), {}, { checkpoint: adapter });
    expect(resumed.status).toBe('completed');
    expect(workCalls).toBe(1);
    expect(untilCalls).toBe(2);
    expect(sawPriorStatus).toBe('completed');
    const loopOut = resumed.rootOutputs['iter-loop'] as LoopResult;
    expect(loopOut.converged).toBe(true);
    expect(loopOut.iterations).toBe(1);
  });

  it('does not stall unrelated slotted tasks while an async expand.discover() is awaiting I/O', async () => {
    const discoverGate = deferred<string[]>();
    const timeline: string[] = [];

    const g = defineGraph('no-global-stall', [
      expand({
        id: 'slow-expand',
        discover: async () => {
          timeline.push('discover-start');
          const items = await discoverGate.promise;
          timeline.push('discover-end');
          return items;
        },
        build: (items) => items.map((id) => task({ id, run: () => { timeline.push(id); return id; } })),
      }),
      task({
        id: 'independent',
        run: () => {
          timeline.push('independent-ran');
          discoverGate.resolve(['child-a']);
          return 'ok';
        },
      }),
    ]);

    const res = await new Scheduler({ concurrency: 2 }).run(g, {});
    expect(res.status).toBe('completed');
    expect(timeline.indexOf('independent-ran')).toBeLessThan(timeline.indexOf('discover-end'));
    expect(timeline).toContain('child-a');
  });

  it('rejects unknown branch keys, supports boolean/undefined branches, and handles large checkpoint chains without stack overflow', async () => {
    // Unknown branch key throws GraphError
    const badBranch = defineGraph('bad-branch', [
      branch({
        id: 'pick',
        select: () => 'nonexistent',
        cases: { a: [task({ id: 'a1', run: () => 1 })] },
      }),
    ]);
    await expect(new Scheduler().run(badBranch, {})).rejects.toThrow(GraphError);

    // Boolean + undefined branch skip
    const okBranch = defineGraph('ok-branch', [
      branch({
        id: 'bool',
        select: () => true,
        cases: {
          then: [task({ id: 'yes', run: () => 'Y' })],
          else: [task({ id: 'no', run: () => 'N' })],
        },
      }),
      branch({
        id: 'skip',
        select: () => undefined,
        cases: { a: [task({ id: 'a', run: () => 'A' })] },
      }),
    ]);
    const branchRes = await new Scheduler().run(okBranch, {});
    expect(branchRes.rootOutputs['bool']).toEqual({ branch: 'then', outputs: { yes: 'Y' } });
    expect(branchRes.rootOutputs['skip']).toEqual({ branch: undefined, outputs: {} });

    // 1,500 pre-checkpointed chained nodes restore iteratively without stack overflow
    const count = 1_500;
    const nodes = chain(
      Array.from({ length: count }, (_, i) => task({ id: `n${i}`, run: () => i })),
    );
    const outputs: Record<string, unknown> = {};
    for (let i = 0; i < count - 1; i++) {
      outputs[`deep-chain/n${i}`] = i;
    }
    const checkpoint: GraphCheckpointAdapter = {
      load: () => ({
        graphId: 'deep-chain',
        status: 'running',
        startedAt: new Date().toISOString(),
        updatedAt: new Date().toISOString(),
        outputs,
        decisions: {},
      }),
      save: () => undefined,
    };
    const deepRes = await new Scheduler().run(defineGraph('deep-chain', nodes), {}, { checkpoint });
    expect(deepRes.status).toBe('completed');
    expect(deepRes.rootOutputs[`n${count - 1}`]).toBe(count - 1);
  });

  it('prevents multi-slot starvation, isolates checkpoint save failures from task onError, and covers executeWithRetry/metadata/fail-fast', async () => {
    // Multi-slot head-of-line reservation: high-priority 2-slot task runs before lower-priority 1-slot task
    const scheduler = new Scheduler({ lanes: { compute: 2 } });
    const g1Gate = deferred();
    const order: string[] = [];

    const firstLease = await scheduler.acquireSlot({ lane: 'compute', slots: 1 });
    expect(scheduler.getLaneStats('compute')).toEqual({ capacity: 2, activeSlots: 1, queued: 0 });

    const heavyJob = scheduler.runSlot(async () => {
      order.push('heavy-2slot');
    }, { lane: 'compute', slots: 2, weight: 10 });

    const lightJob = scheduler.runSlot(async () => {
      order.push('light-1slot');
    }, { lane: 'compute', slots: 1, weight: 1 });

    // Light 1-slot task must NOT jump ahead of the higher-priority 2-slot task
    await new Promise((r) => setTimeout(r, 20));
    expect(order).toEqual([]);
    firstLease.release();
    await Promise.all([heavyJob, lightJob]);
    expect(order).toEqual(['heavy-2slot', 'light-1slot']);

    // Checkpoint save error does NOT trigger taskNode.onError
    let onErrorCalled = false;
    const failingCheckpoint: GraphCheckpointAdapter = {
      load: () => null,
      save: () => { throw new Error('disk-full'); },
    };
    const gPersist = defineGraph('persist-fail', [
      task({
        id: 'ok-work',
        run: () => 'computed',
        onError: () => {
          onErrorCalled = true;
          return 'recovered';
        },
      }),
    ]);
    await expect(new Scheduler().run(gPersist, {}, { checkpoint: failingCheckpoint })).rejects.toThrow('disk-full');
    expect(onErrorCalled).toBe(false);

    // Metadata + fail-fast sibling abort + events + while loop
    const events: GraphEvent[] = [];
    let siblingAborted = false;
    const gFailFast = defineGraph('fail-fast', [
      task({
        id: 'meta',
        slots: 0,
        run: async (ctx) => {
          ctx.setMetadata('owner', 'cadre');
          await ctx.flushCheckpoint();
          return ctx.getMetadata<string>('owner');
        },
      }),
      task({
        id: 'slow-sibling',
        dependsOn: ['meta'],
        run: (ctx) =>
          new Promise<void>((_res, rej) => {
            g1Gate.resolve();
            ctx.signal.addEventListener('abort', () => {
              siblingAborted = true;
              rej(new Error('sibling-aborted'));
            });
          }),
      }),
      task({
        id: 'boom',
        dependsOn: ['meta'],
        run: async () => {
          await g1Gate.promise;
          throw new Error('kaboom');
        },
      }),
    ]);
    await expect(
      new Scheduler({ concurrency: 2 }).run(gFailFast, {}, { onEvent: (e) => { events.push(e); } }),
    ).rejects.toThrow('kaboom');
    expect(siblingAborted).toBe(true);
    expect(events.some((e) => e.type === 'node-failed' && e.nodeId === 'boom')).toBe(true);

    // Loop with while returning false immediately (skipped = true)
    const gWhile = defineGraph('while-loop', [
      loop({
        id: 'w',
        maxIterations: 3,
        while: () => false,
        body: [task({ id: 'never', run: () => 1 })],
      }),
    ]);
    const whileRes = await new Scheduler().run(gWhile, {});
    expect((whileRes.rootOutputs['w'] as LoopResult).skipped).toBe(true);

    // executeWithRetry backoff strategies + shouldRetry
    const delays: number[] = [];
    let tries = 0;
    const retryRes = await executeWithRetry(
      async (attempt) => {
        tries = attempt;
        if (attempt < 3) throw new Error('flaky');
        return 'ok';
      },
      {
        maxAttempts: 4,
        backoff: 'linear',
        baseDelayMs: 2,
        maxDelayMs: 10,
        onRetry: (ev) => { delays.push(ev.delayMs); },
      },
    );
    expect(retryRes.value).toBe('ok');
    expect(tries).toBe(3);
    expect(delays).toEqual([2, 4]);
  });

  it('supports typed NodeRef references in dependsOn, ctx.output, ctx.status, and ctx.error', async () => {
    const producer = task({
      id: 'produce',
      run: () => ({ count: 41, label: 'widgets' }),
    });
    const consumer = task({
      id: 'consume',
      dependsOn: [producer],
      run: (ctx) => {
        const produced = ctx.output(producer);
        // Compile-time type check: `produced` is inferred as `{ count: number; label: string } | undefined`
        const nextCount: number = (produced?.count ?? 0) + 1;
        const label: string = produced?.label ?? '';
        return { nextCount, label, producerStatus: ctx.status(producer) };
      },
    });
    const branchNode = branch({
      id: 'decide',
      dependsOn: [consumer],
      select: (ctx) => (ctx.output(consumer)?.nextCount === 42 ? 'then' : 'else'),
      cases: {
        then: [task({ id: 'yes', run: () => 'ok' })],
        else: [task({ id: 'no', run: () => 'bad' })],
      },
    });
    const summary = task({
      id: 'summary',
      dependsOn: [branchNode],
      run: (ctx) => {
        // Compile-time type check: `ctx.output(branchNode)` is inferred as `BranchResult | undefined`
        const picked: string | undefined = ctx.output(branchNode)?.branch;
        return { picked };
      },
    });

    const res = await new Scheduler().run(
      defineGraph('typed-refs', chain([producer, consumer, branchNode, summary])),
      {},
    );
    expect(res.status).toBe('completed');
    expect(res.rootOutputs['consume']).toEqual({
      nextCount: 42,
      label: 'widgets',
      producerStatus: 'completed',
    });
    expect(res.rootOutputs['summary']).toEqual({ picked: 'then' });
  });

  it('supports owner-side loop.recover with scoped isolation and auto-convergence', async () => {
    const attempts: Record<string, number> = { core: 0, cli: 0 };
    const repairs: string[] = [];
    let cliAborted = false;
    const coreFailedGate = deferred();

    const modules = forEach({
      id: 'modules',
      items: ['core', 'cli'],
      build: (mod) =>
        loop({
          id: `fix-${mod}`,
          maxIterations: 3,
          requireConvergence: true,
          body: () =>
            chain([
              task({
                id: 'build',
                lane: 'verify',
                run: async (ctx) => {
                  attempts[mod] = (attempts[mod] ?? 0) + 1;
                  if (mod === 'cli') {
                    ctx.signal.addEventListener('abort', () => { cliAborted = true; });
                    await coreFailedGate.promise;
                    return 'cli-built';
                  }
                  if (attempts[mod] === 1) {
                    coreFailedGate.resolve();
                    throw new Error('core-build-err');
                  }
                  return `core-built-${attempts[mod]}`;
                },
              }),
              task({
                id: 'test',
                lane: 'verify',
                run: () => {
                  if (mod === 'core' && attempts[mod] === 2) {
                    throw new Error('core-test-err');
                  }
                  return `${mod}-passed`;
                },
              }),
            ]),
          // No custom `until` needed: converges automatically once `body` succeeds cleanly!
          recover: (_ctx, err, iteration) => [
            task({
              id: 'repair',
              lane: 'agent',
              run: () => {
                repairs.push(`${mod}:iter-${iteration + 1}:${err.causes.map((c) => c.message).join(',')}`);
                return 'repaired';
              },
            }),
          ],
        }),
    });

    const res = await new Scheduler({ lanes: { verify: 2, agent: 1 } }).run(
      defineGraph('scoped-repair-loops', [modules]),
      {},
    );
    expect(res.status).toBe('completed');
    // Failure in `core` must NOT abort sibling `cli` even under default fail-fast!
    expect(cliAborted).toBe(false);
    expect(repairs).toEqual([
      'core:iter-1:core-build-err',
      'core:iter-2:core-test-err',
    ]);
    const out = res.rootOutputs['modules'] as Record<string, LoopResult>;
    expect(out['fix-core']?.converged).toBe(true);
    expect(out['fix-core']?.iterations).toBe(3);
    expect(out['fix-cli']?.converged).toBe(true);
    expect(out['fix-cli']?.iterations).toBe(1);
  });

  it('supports fan-in recovery via expand({ onFailure: continue }) + loop.recover with aggregated causes', async () => {
    const fixedModules = new Set<string>();
    const seenBatchErrors: string[][] = [];

    const workspaceFix = loop({
      id: 'fix-workspace',
      maxIterations: 3,
      requireConvergence: true,
      body: () => [
        expand({
          id: 'verify-all',
          onFailure: 'continue',
          plan: () =>
            ['modA', 'modB', 'modC'].map((mod) =>
              task({
                id: mod,
                lane: 'verify',
                run: () => {
                  if ((mod === 'modA' || mod === 'modC') && !fixedModules.has(mod)) {
                    throw new Error(`${mod}-broken`);
                  }
                  return `${mod}-ok`;
                },
              }),
            ),
        }),
      ],
      recover: (_ctx, err) => [
        task({
          id: 'joint-repair',
          lane: 'agent',
          run: () => {
            const messages = err.causes.map((c) => c.message).sort();
            seenBatchErrors.push(messages);
            fixedModules.add('modA');
            fixedModules.add('modC');
            return { repaired: messages };
          },
        }),
      ],
    });

    // Graph runs with default fail-fast; inner expand overrides onFailure: 'continue' for fan-in!
    const res = await new Scheduler({ lanes: { verify: 3, agent: 1 } }).run(
      defineGraph('fan-in-recovery', [workspaceFix]),
      {},
    );
    expect(res.status).toBe('completed');
    expect(seenBatchErrors).toEqual([['modA-broken', 'modC-broken']]);
    const loopOut = res.rootOutputs['fix-workspace'] as LoopResult;
    expect(loopOut.converged).toBe(true);
    expect(loopOut.iterations).toBe(2);
  });

  it('supports owner-side catch subgraphs on task and expand, and enforces exhaustion/failure propagation', async () => {
    // 1. Task with scheduled `catch` subgraph works even under concurrency: 1 (releases slot before catch runs)
    const caughtTask = task({
      id: 'flaky',
      run: () => { throw new Error('primary-down'); },
      catch: (_ctx, err) => [
        task({
          id: 'fallback',
          run: () => `fallback-for:${err.message}`,
        }),
      ],
    });
    const afterCatch = task({
      id: 'after',
      dependsOn: [caughtTask],
      run: (ctx) => ctx.output(caughtTask),
    });
    const taskCatchRes = await new Scheduler({ concurrency: 1 }).run(
      defineGraph('task-catch', [caughtTask, afterCatch]),
      {},
    );
    expect(taskCatchRes.status).toBe('completed');
    expect(taskCatchRes.rootOutputs['after']).toEqual({ fallback: 'fallback-for:primary-down' });

    // 2. Expand with `onFailure: 'continue'` + `catch` receives all child errors in `err.causes`
    const caughtExpand = expand({
      id: 'batch',
      onFailure: 'continue',
      plan: () => [
        task({ id: 'ok', run: () => 'fine' }),
        task({ id: 'bad1', run: () => { throw new Error('e1'); } }),
        task({ id: 'bad2', run: () => { throw new Error('e2'); } }),
      ],
      catch: (_ctx, err) => [
        task({
          id: 'recover-all',
          run: () => err.causes.map((c) => c.message).sort(),
        }),
      ],
    });
    const expandCatchRes = await new Scheduler().run(defineGraph('expand-catch', [caughtExpand]), {});
    expect(expandCatchRes.status).toBe('completed');
    expect(expandCatchRes.rootOutputs['batch']).toEqual({ 'recover-all': ['e1', 'e2'] });

    // 3. If `catch` itself fails, the error propagates without recursing
    const brokenCatch = task({
      id: 'broken',
      run: () => { throw new Error('first'); },
      catch: () => [task({ id: 'bad-fallback', run: () => { throw new Error('catch-failed'); } })],
    });
    await expect(new Scheduler().run(defineGraph('broken-catch', [brokenCatch]), {})).rejects.toThrow('catch-failed');

    // 4. `loop.recover` skips wasted recovery on the final exhausted iteration and throws GraphLoopExhaustionError with causes
    let recoverRuns = 0;
    const exhaustedLoop = loop({
      id: 'exhausted',
      maxIterations: 2,
      requireConvergence: true,
      body: () => [task({ id: 'verify', run: () => { throw new Error('still-red'); } })],
      recover: () => [
        task({
          id: 'repair',
          run: () => {
            recoverRuns += 1;
            return 'tried';
          },
        }),
      ],
    });
    let thrown: unknown;
    try {
      await new Scheduler().run(defineGraph('loop-exhaust', [exhaustedLoop]), {});
    } catch (err) {
      thrown = err;
    }
    expect(thrown).toBeInstanceOf(GraphLoopExhaustionError);
    expect(recoverRuns).toBe(1); // Only ran after iter-1, NOT wasted after final iter-2!
    expect((thrown as GraphLoopExhaustionError).causes.map((c) => c.message)).toEqual(['still-red']);

    // 5. If `loop.recover` itself fails, the loop fails immediately
    const brokenLoopRecover = loop({
      id: 'broken-recover',
      maxIterations: 3,
      body: () => [task({ id: 'verify', run: () => { throw new Error('tests-red'); } })],
      recover: () => [task({ id: 'repair', run: () => { throw new Error('agent-crashed'); } })],
    });
    await expect(new Scheduler().run(defineGraph('broken-loop-recover', [brokenLoopRecover]), {})).rejects.toThrow('agent-crashed');
  });

  it('checkpoints completed loop.recover iterations and resumes directly at the next iteration', async () => {
    let saved: GraphCheckpoint | null = null;
    const adapter: GraphCheckpointAdapter = {
      load: () => saved,
      save: (snap) => { saved = snap; },
    };

    let verifyCalls = 0;
    let repairCalls = 0;
    let crashOnIter2 = true;

    const makeGraph = () =>
      defineGraph('loop-recover-resume', [
        loop({
          id: 'fix',
          maxIterations: 3,
          requireConvergence: true,
          body: (iter) => [
            task({
              id: 'verify',
              run: () => {
                verifyCalls += 1;
                if (iter === 0) throw new Error('fail-iter-1');
                if (iter === 1 && crashOnIter2) throw new Error('transient-iter-2');
                return 'green';
              },
            }),
          ],
          recover: (_ctx, err, iter) => [
            task({
              id: 'repair',
              run: () => {
                repairCalls += 1;
                if (iter === 1 && crashOnIter2) throw new Error('crash-during-iter-2-recover');
                return `fixed:${err.causes[0]?.message}`;
              },
            }),
          ],
        }),
      ]);

    const scheduler = new Scheduler();
    await expect(scheduler.run(makeGraph(), {}, { checkpoint: adapter })).rejects.toThrow('crash-during-iter-2-recover');
    expect(verifyCalls).toBe(2); // iter-1 + iter-2
    expect(repairCalls).toBe(2); // iter-1 repair completed, iter-2 repair crashed

    // Resume: iter-1 (verify + repair) is already checkpointed; resumes directly at iter-2!
    crashOnIter2 = false;
    const resumed = await scheduler.run(makeGraph(), {}, { checkpoint: adapter });
    expect(resumed.status).toBe('completed');
    expect(verifyCalls).toBe(3); // only iter-2 re-ran and passed
    expect(repairCalls).toBe(2); // iter-1 repair did NOT re-run
    expect((resumed.rootOutputs['fix'] as LoopResult).iterations).toBe(2);
  });

  it('runs runWhen any-failed and always fan-in cleanup handlers under default fail-fast while aborting unrelated siblings', async () => {
    const gate = deferred();
    let siblingAborted = false;
    let onFailRan = false;
    let alwaysRan = false;
    let cleanupChildRan = false;
    let normalDownstreamRan = false;

    const slowSibling = task({
      id: 'slow-sibling',
      run: (ctx) =>
        new Promise<void>((_res, rej) => {
          gate.resolve();
          ctx.signal.addEventListener('abort', () => {
            siblingAborted = true;
            rej(new Error('aborted'));
          });
        }),
    });
    const boom = task({
      id: 'boom',
      run: async () => {
        await gate.promise;
        throw new Error('primary-failure');
      },
    });
    const normalAfter = task({
      id: 'normal-after',
      dependsOn: [boom],
      run: () => {
        normalDownstreamRan = true;
      },
    });
    const onFail = task({
      id: 'on-fail',
      dependsOn: [boom],
      runWhen: 'any-failed',
      run: (ctx) => {
        onFailRan = true;
        return ctx.error(boom)?.message;
      },
    });
    const alwaysCleanup = expand({
      id: 'always-cleanup',
      dependsOn: [slowSibling, boom],
      runWhen: 'always',
      plan: () => [
        task({
          id: 'teardown',
          run: () => {
            cleanupChildRan = true;
            alwaysRan = true;
            return 'cleaned';
          },
        }),
      ],
    });

    await expect(
      new Scheduler({ concurrency: 2 }).run(
        defineGraph('fail-fast-cleanup', [slowSibling, boom, normalAfter, onFail, alwaysCleanup]),
        {},
      ),
    ).rejects.toThrow('primary-failure');

    expect(siblingAborted).toBe(true);
    expect(normalDownstreamRan).toBe(false);
    expect(onFailRan).toBe(true);
    expect(alwaysRan).toBe(true);
    expect(cleanupChildRan).toBe(true);
  });
});
