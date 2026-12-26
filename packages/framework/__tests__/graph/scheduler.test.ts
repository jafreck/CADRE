import { describe, expect, it } from 'vitest';
import type { SandboxExecResult, SandboxExecutor } from '@cadre-dev/framework/sandbox';
import { AgentRunner, claude } from '@cadre-dev/framework/agent';
import {
  agentTask,
  branch,
  chain,
  defineGraph,
  expand,
  forEach,
  GraphCycleError,
  GraphLoopExhaustionError,
  GraphTimeoutError,
  invalidateCheckpoint,
  loop,
  planDag,
  Scheduler,
  task,
  type GraphCheckpoint,
  type GraphCheckpointAdapter,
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
});
