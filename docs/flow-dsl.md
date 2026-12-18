# `@cadre-dev/framework/flow` DSL and Runner

`@cadre-dev/framework/flow` provides a declarative flow graph DSL and a generic execution engine (`FlowRunner`) for framework-level orchestration.

## Core DSL

- `defineFlow(id, nodes, description?)`
- `step({ id, run, input?, dependsOn?, timeoutMs?, retry? })`
- `gate({ id, evaluate, input?, dependsOn? })`
- `conditional({ id, when, then, else?, input?, dependsOn? })`
- `loop({ id, do, maxIterations, while?, until?, onSkip?, dependsOn? })`
- `parallel({ id, branches, concurrency?, dependsOn? })`
- `sequence({ id }, nodes)` — auto-wires `dependsOn` to the previous sibling
- `map({ id, do, concurrency?, input?, dependsOn? })` — dynamic fan-out over collections
- `fanOut({ id, dependsOn?, expand, run })` — keyed runtime job group on the ready-node scheduler
- `catchError({ id, try, catch, finally? })` — try/catch/finally error handling
- `subflow({ id, flow, contextMap, runnerOptions?, input?, dependsOn? })` — nested flow as a node
- `gatedStep({ id, maxRetries, shouldExecute, run, evaluate })` — convenience combinator for step + gate + retry loop

## Data Routing References

- `fromStep(stepId, path?)`
- `fromSteps(stepIds, path?)`
- `fromContext(path?)`

Path syntax is dot notation (`a.b.c`) and supports array indexes (`items.0.id`).

## Per-Node Timeout and Retry

Ordinary nodes support optional `timeoutMs` and `retry` configuration. A `fanOut` group has no whole-group timeout or retry; its callbacks receive the flow's cancellation signal.

```ts
step({
  id: 'flaky-api-call',
  timeoutMs: 30_000,                         // abort if >30s
  retry: {
    maxAttempts: 3,                           // retry up to 3 times
    backoff: 'exponential',                   // 'fixed' | 'linear' | 'exponential'
    delayMs: 1000,                            // base delay between retries
  },
  run: () => callExternalApi(),
})
```

## Contract Validation

Steps can declare `inputSchema` / `outputSchema` (Zod) for compile-time and runtime contract validation:

```ts
import { z } from 'zod';
import { validateFlowContracts } from '@cadre-dev/framework/flow';

const flow = defineFlow('validated', [
  step({
    id: 'producer',
    outputSchema: z.object({ count: z.number() }),
    run: () => ({ count: 42 }),
  }),
  step({
    id: 'consumer',
    input: { data: fromStep('producer', 'count') },
    inputSchema: z.object({ data: z.number() }),
    run: (_ctx, input) => `Got ${input.data}`,
  }),
]);

const result = validateFlowContracts(flow);
// result.valid === true
```

## Lifecycle Hooks

`FlowRunnerOptions` accepts a `hooks` object for monitoring:

```ts
const runner = new FlowRunner({
  hooks: {
    onNodeStart: (nodeId, node) => console.log(`Starting ${nodeId}`),
    onNodeComplete: (nodeId, node, output) => console.log(`Completed ${nodeId}`),
    onNodeSkip: (nodeId) => console.log(`Skipped ${nodeId} (checkpoint)`),
    onUpstreamFailure: (nodeId, node, failedDeps) => {
      console.log(`${nodeId} skipped due to failed deps: ${failedDeps}`);
      return null; // optional recovery output
    },
  },
});
```

## Flow-Level Timeout and Cancellation

```ts
const controller = new AbortController();

const runner = new FlowRunner();
const result = await runner.run(flow, context, {
  timeoutMs: 300_000,            // 5 minute total timeout
  signal: controller.signal,     // external abort
});

// result.status: 'completed' | 'failed' | 'cancelled' | 'timed-out'
```

## Subflow (Nested Flow as a Node)

The `subflow()` DSL node delegates execution to a child `FlowDefinition`. The child flow runs via a nested `FlowRunner` and its outputs are returned as the node's output. Child step IDs are scoped to the child flow and do not collide with parent IDs.

```ts
import { defineFlow, step, subflow, fromStep, fromContext, FlowRunner } from '@cadre-dev/framework/flow';

const analysisFlow = defineFlow<{ issueNumber: number }>('analysis', [
  step({
    id: 'scan',
    input: fromContext('issueNumber'),
    run: (_ctx, num) => ({ files: ['src/index.ts'], issue: num }),
  }),
]);

const pipeline = defineFlow<{ issue: number }>('pipeline', [
  step({ id: 'prepare', run: () => ({ ready: true }) }),
  subflow({
    id: 'run-analysis',
    flow: analysisFlow,
    contextMap: (ctx) => ({ issueNumber: ctx.context.issue }),
    dependsOn: ['prepare'],
  }),
]);

const result = await new FlowRunner<{ issue: number }>().run(pipeline, { issue: 42 });
// result.outputs['run-analysis'] → { flowId: 'analysis', status: 'completed', outputs: { scan: { files: [...], issue: 42 } } }
```

The `flow` property accepts either a `FlowDefinition` or a thunk `(ctx) => FlowDefinition` for lazy/dynamic resolution. The `contextMap` function bridges the parent execution context to the child's context. An optional `runnerOptions` property forwards configuration (hooks, concurrency, etc.) to the child runner.

Abort signals from the parent are automatically propagated to the child. If the child flow fails, the error propagates to the parent.

## Concurrent Execution Mode

By default, nodes execute in declaration order. Set `concurrentNodes: true` to schedule nodes by dependency graph:

```ts
const runner = new FlowRunner({
  concurrency: 4,
  concurrentNodes: true,
});
```

### Keyed Runtime Fan-Out

Use `fanOut()` with `concurrentNodes: true` when a declared stage will discover a set of jobs at runtime. Return the complete set of `FlowFanOutJob` descriptors, not just the ready jobs. A frozen leaf DAG can be returned as-is after adapting its IDs to keys:

```ts
import { defineFlow, fanOut, FlowRunner, step, type FlowFanOutJob } from '@cadre-dev/framework/flow';

type Payload = { file: string };
const flow = defineFlow('repair', [
  step({
    id: 'audit',
    run: (): FlowFanOutJob<Payload>[] => [
      { key: 'prepare', payload: { file: 'one.ts' }, priority: 1 },
      { key: 'apply', payload: { file: 'two.ts' }, dependsOn: ['prepare'], priority: 0 },
    ],
  }),
  fanOut<Record<string, unknown>, Payload>({
    id: 'repairs',
    dependsOn: ['audit'],
    expand: ctx => ctx.getStepOutput<FlowFanOutJob<Payload>[]>('audit') ?? [],
    run: (_ctx, { payload }) => payload.file, // Call the registered worker here.
  }),
  step({ id: 'report', dependsOn: ['repairs'], run: ctx => ctx.getStepOutput('repairs') }),
]);

const result = await new FlowRunner().run(flow, {}, { concurrentNodes: true, concurrency: 2 });
// result.outputs.repairs → { prepare: 'one.ts', apply: 'two.ts' }
```

The group's `dependsOn` names predecessor siblings. A job's optional `dependsOn` names keys **within the same group**. The group is a join, not a worker: it admits no callback until the complete manifest is registered, waits without taking a worker slot, and resolves to `{}` for an empty group. Children and ordinary ready nodes in the same sibling list share one `concurrency` limit and one priority order. Lower finite priorities run first; ties retain declaration order unless a `readyNodeComparator` overrides priorities. Admission is non-preemptive. Legacy `map`, `parallel`, and `subflow` retain their existing behavior and scope boundaries.

The execution ID of a child is `<group executionId>/<key>` (for example `repair/repairs/prepare`). Job keys are unique within a group; two groups may use the same key. Flows using `fanOut` require unambiguous single path segments for execution prefixes, flow and node IDs, branch names and child keys. Empty segments, `/`, `\`, NUL, `.`, `..`, and `__proto__` are not allowed. Child results are available via `ctx.getExecutionOutput(childExecutionId)`, not flattened into `ctx.outputs`. Lifecycle hooks see children as scoped step executions.

With a checkpoint adapter, the manifest is saved before any child is admitted. `expand` runs only for an uncommitted group; resuming a committed group uses the persisted keys, payloads, edges and priorities, skips completed children, and reuses their results. Payloads must be JSON data; callbacks receive a copy. Return JSON-compatible results (or `undefined`) for a JSON checkpoint adapter. Invalid manifests, ambiguous IDs and malformed checkpoint identities fail rather than replan. An enclosing node retry can roll back its attempt's results but does not rerun a committed expansion. `invalidateFlowSnapshot` drops the entire group and manifest if any group or child segment matches; also invalidate any downstream static consumers whose outputs need recomputing. `fanOut` is not available in a `catchError` try scope, where interim checkpoints are deliberately disabled.

Callbacks should honor `ctx.signal`. On cancellation or fail-fast failure, pending jobs do not start and active work is drained. With `continueOnError`, independent jobs can still complete; a failed child blocks its dependents and causes the join to fail rather than publishing a partial group result. Checkpointing does not make side effects exactly-once: callbacks remain responsible for their write and evidence rules.

### Sharing a PriorityWorkerPool

To share capacity with existing direct pool callers, supply a `PriorityWorkerPool` and opt into pool admission with `admissionPriority`. Use a flow made of `step`, `gate` and `fanOut` nodes. The pool's capacity and comparator replace the flow's `concurrency` and `readyNodeComparator`; the selector maps each runnable node's priority (such as a plan-derived cost rank) and execution ID to the pool's key type:

```ts
import { PriorityWorkerPool } from '@cadre-dev/framework/flow';

type Priority = { rank: number; executionId: string };
const pool = new PriorityWorkerPool<Priority>({
  capacity: 2,
  compare: (a, b) => a.rank - b.rank || a.executionId.localeCompare(b.executionId),
});

const result = await new FlowRunner().run(flow, {}, {
  concurrentNodes: true,
  workerPool: pool,
  admissionPriority: (node, _context, executionId): Priority => ({
    rank: node.priority ?? Number.MAX_VALUE,
    executionId,
  }),
});
```

Long-lived coordinators await the flow **outside** the pool. Independent stateful work may still call `pool.run` directly; FlowRunner submits a completed worker's newly ready successors, including jobs from a newly enabled expansion, before handing its slot back to the pool. If a newly discovered group must compete immediately after a stage, declare that stage as a predecessor step in this flow. Starting a new flow after awaiting a direct pool job cannot replace an admission the pool has already made. Admitted callbacks already own a slot: do not call `pool.run` or `acquire` again in them. `getWorkerPool()` is unavailable in this mode. Resolvers, joins and their hooks are control work, not places to launch or wait for pool jobs.

## Example

```ts
import {
  FlowRunner,
  defineFlow,
  step,
  gate,
  conditional,
  loop,
  parallel,
  fromStep,
  fromSteps,
  fromContext,
} from '@cadre-dev/framework/flow';

type Context = {
  attempts: number;
  payload: { issueNumber: number; labels: string[] };
};

const flow = defineFlow<Context>('issue-pipeline', [
  step({
    id: 'extract-issue',
    input: fromContext('payload.issueNumber'),
    run: (_ctx, issueNumber) => ({ issueNumber, ready: true }),
  }),
  gate({
    id: 'ready-gate',
    input: fromStep('extract-issue.ready'),
    evaluate: (_ctx, ready) => Boolean(ready),
  }),
  parallel({
    id: 'fan-out',
    concurrency: 2,
    branches: {
      files: [
        step({
          id: 'scan-files',
          run: () => ['src/index.ts', 'src/core/runtime.ts'],
        }),
      ],
      deps: [
        step({
          id: 'scan-deps',
          run: () => ['@cadre/observability', '@cadre/execution'],
        }),
      ],
    },
  }),
  loop({
    id: 'retry-loop',
    maxIterations: 3,
    do: [
      conditional({
        id: 'retry-check',
        when: (ctx) => Number(ctx.context.attempts) > 0,
        then: [
          step({
            id: 'stabilize',
            input: fromSteps(['scan-files', 'scan-deps']),
            run: (ctx, refs) => {
              ctx.context.attempts -= 1;
              return refs;
            },
          }),
        ],
        else: [
          step({
            id: 'done',
            run: () => true,
          }),
        ],
      }),
    ],
    until: (ctx) => Boolean(ctx.getStepOutput('done')),
  }),
]);

const runner = new FlowRunner<Context>({ concurrency: 2 });
await runner.run(flow, {
  attempts: 2,
  payload: { issueNumber: 293, labels: ['flow', 'framework'] },
});
```

## Checkpoint Integration

`FlowRunner` accepts a `checkpoint` adapter via options. The adapter can persist snapshots after node completion and at terminal states.

```ts
import type { FlowCheckpointAdapter } from '@cadre-dev/framework/flow';

const checkpoint: FlowCheckpointAdapter = {
  async load(flowId) {
    return null;
  },
  async save(snapshot) {
    // persist snapshot
  },
};

const runner = new FlowRunner({ checkpoint });
```

This package is framework-only for now. Cadre app orchestration migration is tracked separately.
