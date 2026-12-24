<div align="center">
  <h1>CADRE Framework</h1>
  <p><strong>Reusable agent orchestration framework and runtime isolation providers</strong></p>
  <p>
    <a href="https://github.com/jafreck/cadre/actions/workflows/ci.yml"><img src="https://github.com/jafreck/cadre/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="https://www.npmjs.com/package/@cadre-dev/framework"><img src="https://img.shields.io/npm/v/@cadre-dev/framework" alt="npm version" /></a>
    <a href="https://codecov.io/gh/jafreck/cadre"><img src="https://img.shields.io/codecov/c/github/jafreck/cadre" alt="Coverage" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-yellow.svg" alt="License: MIT" /></a>
  </p>
</div>

# Overview

This repository houses the reusable packages behind **CADRE** (Coordinated Agent Development Runtime Engine):

- **`@cadre-dev/framework`** (`packages/framework/`): generic agent orchestration primitives published under six subpaths:
  - `@cadre-dev/framework/core`: logging (`Logger`, `LoggerLike`, `RuntimeEvent`), token cost estimation (`CostEstimator`), and generic `Registry`
  - `@cadre-dev/framework/runtime`: unified backend descriptor interface & `BackendRegistry`, `AgentLauncher`, `RetryExecutor`, `RateLimitGate`, process utilities, cross-platform sandboxing (`SandboxService`, `SandboxProvider` for macOS Seatbelt, Linux bubblewrap, Windows AppContainer), unified `CommandExecutor` / isolation providers (`HostProvider`, `ProviderRegistry`), live agent log streaming, and `TokenTracker`
  - `@cadre-dev/framework/diagnostics`: command failure extraction (`extractFailures`), regression diffing (`computeRegressions`), error classification (`classifyCommandError`), and verification loops (`verifyCommand`, `captureBaseline`)
  - `@cadre-dev/framework/flow`: declarative flow DSL and `FlowRunner` execution engine (`defineFlow`, `step`, `parallel`, `loop`, `conditional`, `gate`, `map`, `fanOut`, `catchError`, `sequence`, `subflow`, `gatedStep`, `planDag`, `PriorityWorkerPool`)
  - `@cadre-dev/framework/util/fs`: atomic file/JSON write and generic filesystem helpers
  - `@cadre-dev/framework/workspace`: Git worktree pools (`WorktreePool`, `PrivateWorktreePool`, `GitWorktreeProvisioner`) and CoW seed management (`CowSeedCache`, `cloneDirCow`, `hashLockfiles`)
- **`@cadre-dev/runtime-provider-docker`** (`packages/runtime-provider-docker/`): Docker container isolation provider plugin (`DockerProvider`) for `ProviderRegistry`

The issue-to-PR software factory application (`@cadre-dev/cadre`) built on top of these packages lives in [`jafreck/cadre-factory`](https://github.com/jafreck/cadre-factory).

## Extension Points

- `@cadre-dev/framework/runtime`: `registerAgentBackendFactory()` for backend plugins
- `@cadre-dev/framework/runtime`: `ProviderRegistry` for isolation provider registration and capability discovery
- `@cadre-dev/framework/flow`: composable declarative flow nodes (`defineFlow`, `step`, `parallel`, `loop`, `conditional`, `gate`, `subflow`)

### Ready-node priorities and shared worker slots

With `concurrentNodes: true`, `FlowRunner` admits dependency-ready nodes as soon as their prerequisites finish. Ready nodes keep declaration order by default. Set `priority` on a node for numeric ordering (lower finite values run first; unprioritized nodes follow), or pass `readyNodeComparator(a, b, context)` for domain-specific keys. A negative comparison admits `a` first; ties retain declaration order. The comparator may also be used in sequential flows; explicit priorities recheck readiness after each node.

Use `PriorityWorkerPool` when a flow needs separate admission and execution capacity—for example, to let all ready units enqueue work while bounding expensive nested work globally:

```ts
const workers = new PriorityWorkerPool({ capacity: 3 });
const runner = new FlowRunner();
await runner.run(flow, {}, {
  concurrentNodes: true,
  workerPool: workers,
});

// Inside a node (including a child flow):
// await ctx.getWorkerPool()?.run(0, () => doExpensiveWork(), ctx.signal);
```

The pool also supports custom priority keys via `compare`, stable FIFO ties, cancellation, and `lease.yieldTo(nextPriority, signal, onBeforeWait)`. Use `ctx.getWorkerPool<MyPriority>()` for a custom key; the type must match the pool supplied to the runner.

Call `await ctx.flushCheckpoint()` inside a node to persist current checkpoint metadata before that node completes.

### Weighted DAG planning

`planDag({ nodes, label?, completed? })` is a pure graph helper in `@cadre-dev/framework/flow`. Each node has `id`, optional `dependsOn`, and a single `weight` (default `1`). It returns lexical topological order, priority-ready order, weighted critical tails, downstream reachability, structural depth and width.

## Example

```ts
import {
  FlowRunner,
  conditional,
  defineFlow,
  gate,
  parallel,
  step,
} from '@cadre-dev/framework/flow';

type Ticket = {
  id: string;
  customerId: string;
  plan: 'standard' | 'enterprise';
  severity: 'low' | 'medium' | 'high' | 'urgent';
  summary: string;
};

const flow = defineFlow<{ ticket: Ticket }>('support-escalation', [
  step({
    id: 'intake',
    run: (ctx) => ctx.context.ticket,
  }),
  gate({
    id: 'urgent-only',
    evaluate: (ctx) => {
      const current = ctx.getStepOutput<Ticket>('intake')!;
      return current.severity === 'high' || current.severity === 'urgent';
    },
  }),
  parallel({
    id: 'collect-context',
    concurrency: 2,
    branches: {
      customer: [
        step({
          id: 'load-customer',
          run: async (ctx) => ({ id: ctx.getStepOutput<Ticket>('intake')!.customerId }),
        }),
      ],
      history: [
        step({
          id: 'load-history',
          run: async () => [],
        }),
      ],
    },
  }),
  conditional({
    id: 'route-ticket',
    when: (ctx) => ctx.getStepOutput<Ticket>('intake')!.plan === 'enterprise',
    then: [
      step({
        id: 'page-on-call',
        run: async (ctx) => ({
          routedTo: 'pager',
          context: ctx.getStepOutput('collect-context'),
        }),
      }),
    ],
    else: [
      step({
        id: 'enqueue',
        run: async (ctx) => ({
          routedTo: 'queue',
          context: ctx.getStepOutput('collect-context'),
        }),
      }),
    ],
  }),
]);

const runner = new FlowRunner<{ ticket: Ticket }>({ concurrency: 2 });
await runner.run(flow, {
  ticket: {
    id: 'SUP-1042',
    customerId: 'cust_123',
    plan: 'enterprise',
    severity: 'urgent',
    summary: 'Checkout is timing out for all EU users',
  },
});
```

For the full DSL reference, see [`docs/flow-dsl.md`](docs/flow-dsl.md).

## Development

```bash
npm install
npm run typecheck
npm run build
npm test
```

## License

This project is licensed under the [MIT License](LICENSE).
