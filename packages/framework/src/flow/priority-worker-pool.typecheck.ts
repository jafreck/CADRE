import { defineFlow, step, subflow } from './dsl.js';
import { PriorityWorkerPool } from './priority-worker-pool.js';
import type { FlowExecutionContext, FlowRunnerOptions, FlowWorkerPool } from './types.js';

type Priority = { rank: number; id: string };

export function verifySubflowAssignability(): void {
  type ParentCtx = { repo: string; count: number };
  type ChildCtx = { item: string };

  const childFlow = defineFlow<ChildCtx>('child', [
    step<ChildCtx>({ id: 'work', run: (ctx) => ctx.context.item.toUpperCase() }),
  ]);

  const parentFlow = defineFlow<ParentCtx>('parent', [
    subflow<ParentCtx, ChildCtx>({
      id: 'sub-plain',
      flow: childFlow,
      contextMap: (ctx) => ({ item: ctx.context.repo }),
    }),
    subflow<ParentCtx, ChildCtx>({
      id: 'sub-with-opts',
      flow: () => childFlow,
      contextMap: (ctx) => ({ item: `${ctx.context.repo}:${ctx.context.count}` }),
      runnerOptions: { concurrency: 2 },
    }),
  ]);

  void parentFlow;
}

export function verifyWorkerPoolTypes(ctx: FlowExecutionContext): void {
  const numeric: FlowWorkerPool<number> | undefined = ctx.getWorkerPool();
  const custom: FlowWorkerPool<Priority> | undefined = ctx.getWorkerPool<Priority>();
  const pool = new PriorityWorkerPool<Priority>({ capacity: 1 });
  const options: FlowRunnerOptions = { workerPool: pool };
  void [numeric, custom, options];

  if (custom) {
    void custom.run({ rank: 1, id: 'work' }, () => true);
    // @ts-expect-error Custom keys are not erased at the flow node boundary.
    void custom.run(1, () => true);
    // @ts-expect-error Missing fields are rejected for custom keys.
    void custom.acquire({ rank: 1 });
    void custom.acquire({ rank: 1, id: 'work' }).then((lease) => {
      // @ts-expect-error Leases retain the configured priority type too.
      void lease.yieldTo(1);
    });
  }
}
