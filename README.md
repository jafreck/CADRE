<div align="center">
  <h1>CADRE</h1>
  <p><strong>Minimal, composable agent orchestration: sandboxed execution, multi-runtime adapters, and weighted ready-DAG scheduling</strong></p>
  <p>
    <a href="https://github.com/jafreck/cadre/actions/workflows/ci.yml"><img src="https://github.com/jafreck/cadre/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="https://www.npmjs.com/package/@cadre-dev/framework"><img src="https://img.shields.io/npm/v/@cadre-dev/framework" alt="npm version" /></a>
    <a href="https://codecov.io/gh/jafreck/cadre"><img src="https://codecov.io/gh/jafreck/cadre/branch/main/graph/badge.svg" alt="Coverage" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-yellow.svg" alt="License: MIT" /></a>
  </p>
</div>

**CADRE** (Coordinated Agent Development Runtime Engine) coordinates safe, concurrent execution of heterogeneous agent invocations and deterministic code across macOS, Linux, and Windows.

- **CADRE owns scheduling; you own the graph.** Define work with 4 composable primitives (`task`, `branch`, `loop`, `expand`) plus thin combinators (`chain`, `forEach`, `agentTask`).
- **Agents and deterministic steps are first-class peers.** Mix headless coding agents and sandboxed commands in the same DAG, scheduled across named concurrency lanes by weighted critical path.
- **Zero-dependency core.** `@cadre-dev/framework` ships 3 orthogonal layers (`sandbox`, `agent`, `graph`) with zero external runtime dependencies.
- **Cross-platform OS confinement.** macOS Seatbelt, Linux `bwrap`, Windows AppContainer + Job Objects, and opt-in Docker.

## Packages & Installation

Requires **Node.js >= 26**.

```bash
npm install @cadre-dev/framework
# Optional companion packages:
npm install @cadre-dev/workspace @cadre-dev/sandbox-docker
```

| Package / Subpath | Purpose |
| --- | --- |
| `@cadre-dev/framework/sandbox` | `Sandbox`, `runProcess`, 3-axis timeouts, `NetworkPolicy`, and OS drivers (`SeatbeltDriver`, `BwrapDriver`, `AppContainerDriver`, `DirectDriver`) |
| `@cadre-dev/framework/agent` | Multi-adapter `AgentRunner` (`claude`, `copilot`, `deepseek`, `antigravity`), semantic `ToolPolicy`, `McpServerSpec`, `AgentEvent` streaming, `RateLimitGate`, `FileAgentLogSink`, `CostEstimator` |
| `@cadre-dev/framework/graph` | Dynamic weighted ready-DAG `Scheduler` with named lanes, 4 primitives (`task`, `branch`, `loop`, `expand`), combinators (`chain`, `forEach`, `agentTask`), typed `NodeRef`, `planDag`, `executeWithRetry`, and prefix-tree checkpointing |
| `@cadre-dev/workspace` | `WorktreeManager` (detached leases, branch sessions, single-commit private checkouts) and `CowSeedCache` |
| `@cadre-dev/sandbox-docker` | `DockerSandboxDriver` plugging into `@cadre-dev/framework/sandbox` |

## Shared Runtime Setup

All scenarios below share one `Sandbox`, one multi-adapter `AgentRunner`, and one `Scheduler` with named concurrency lanes:

```ts
import { Sandbox } from '@cadre-dev/framework/sandbox';
import { AgentRunner, claude, copilot, deepseek, antigravity } from '@cadre-dev/framework/agent';
import { Scheduler } from '@cadre-dev/framework/graph';

type RepoCtx = { repoDir: string; goal: string };

const sandbox = new Sandbox({
  scratchBaseDir: '.cadre/scratch',
  protectedRoots: { defaultDenyParentRoots: ['.cadre'] },
});
await sandbox.verify();

const agents = new AgentRunner({
  sandbox,
  adapters: {
    planner: claude({ model: 'claude-sonnet-4-6' }),
    coder: deepseek({ profile: 'headless' }),
    reviewer: antigravity({ mode: 'auto' }),
    helper: copilot(),
  },
});

const scheduler = new Scheduler({
  lanes: { agent: 4, verify: 2 },
});

async function runChecked(cwd: string, command: string, signal: AbortSignal): Promise<string> {
  const res = await sandbox.exec({
    command,
    shell: true,
    cwd,
    network: { mode: 'none' },
    signal,
  });
  if (res.exitCode !== 0) {
    throw new Error(`${command} failed (${res.exitCode}):\n${res.stderr || res.stdout}`);
  }
  return res.stdout;
}
```

## Scenarios

### 1. Agent & Deterministic Pipeline (`chain` + typed `NodeRef`)

Compose agent invocations and deterministic checks in one graph. Pass node references directly to `dependsOn` and `ctx.output(ref)` for full output type inference without casts; `agentTask` wires transient rate-limit/transport retries into `maxInfraRetries` automatically.

```ts
import { agentTask, chain, defineGraph, task, type TaskContext } from '@cadre-dev/framework/graph';

const implement = agentTask({
  id: 'implement',
  lane: 'agent',
  runner: agents,
  retry: { maxAttempts: 1, maxInfraRetries: 4 },
  request: (ctx: TaskContext<RepoCtx>) => ({
    adapter: 'coder',
    cwd: ctx.context.repoDir,
    tools: { shell: true, write: true, delegate: false },
    prompt: `Implement: ${ctx.context.goal}`,
  }),
  mapResult: (res) => ({ summary: res.text, costUsd: res.costUsd ?? 0 }),
});

const test = task({
  id: 'test',
  lane: 'verify',
  run: (ctx: TaskContext<RepoCtx>) => runChecked(ctx.context.repoDir, 'npm test', ctx.signal),
});

const report = task({
  id: 'report',
  slots: 0,
  run: (ctx: TaskContext<RepoCtx>) => ({
    summary: ctx.output(implement)?.summary, // inferred as string | undefined
    testOutput: ctx.output(test),            // inferred as string | undefined
  }),
});

await scheduler.run(defineGraph<RepoCtx>('implement-and-test', chain([implement, test, report])), {
  repoDir: process.cwd(),
  goal: 'Add LRU caching to the config loader',
});
```

### 2. Fan-Out & Fan-In (`expand` / `forEach`)

An agent plans weighted work units, `expand` fans them out dynamically into the global weighted scheduler (heavier critical-path units run first), and a downstream node fans in all outputs to produce a final review. `discover` persists the manifest in checkpoints so resumes never re-plan.

```ts
import { agentTask, chain, defineGraph, expand, task, type TaskContext } from '@cadre-dev/framework/graph';

type WorkUnit = { id: string; weight: number; dependsOn?: string[]; prompt: string };

const plan = agentTask({
  id: 'plan',
  lane: 'agent',
  weight: 3,
  runner: agents,
  request: (ctx: TaskContext<RepoCtx>) => ({
    adapter: 'planner',
    cwd: ctx.context.repoDir,
    tools: { shell: false, write: false, delegate: false },
    prompt: `Return JSON WorkUnit[] for: ${ctx.context.goal}`,
  }),
  mapResult: (res) => JSON.parse(res.text) as WorkUnit[],
});

const units = expand<RepoCtx, WorkUnit[]>({
  id: 'units',
  dependsOn: [plan],
  discover: (ctx) => ctx.output(plan) ?? [],
  build: (manifest) =>
    manifest.map((unit) =>
      expand<RepoCtx>({
        id: unit.id,
        dependsOn: unit.dependsOn,
        weight: unit.weight,
        plan: () =>
          chain([
            agentTask({
              id: 'code',
              lane: 'agent',
              weight: unit.weight,
              runner: agents,
              request: (ctx: TaskContext<RepoCtx>) => ({
                adapter: 'coder',
                cwd: ctx.context.repoDir,
                prompt: unit.prompt,
              }),
            }),
            task({
              id: 'check',
              lane: 'verify',
              run: (ctx: TaskContext<RepoCtx>) =>
                runChecked(ctx.context.repoDir, `npm test -- ${unit.id}`, ctx.signal),
            }),
          ]),
      }),
    ),
});

const review = agentTask({
  id: 'review',
  dependsOn: [units], // fan-in barrier: runs after all expanded units complete
  lane: 'agent',
  runner: agents,
  request: (ctx: TaskContext<RepoCtx>) => ({
    adapter: 'reviewer',
    cwd: ctx.context.repoDir,
    tools: { shell: false, write: false, delegate: false },
    prompt: `Review completed units:\n${JSON.stringify(ctx.output(units))}`,
  }),
});

await scheduler.run(defineGraph<RepoCtx>('fan-out-fan-in', [plan, units, review]), {
  repoDir: process.cwd(),
  goal: 'Migrate parser and formatter to streaming API',
});
```

### 3. Individual Task Repair (`loop.recover`)

Wrap each unit in its own `loop` with `recover`. When a deterministic check fails, `loop.recover` splices a repair agent into the global queue, re-runs the body, and auto-converges once the body succeeds cleanly — without aborting sibling modules even under default `fail-fast`.

```ts
import { agentTask, chain, defineGraph, forEach, loop, task, type TaskContext } from '@cadre-dev/framework/graph';

const repairEach = forEach<RepoCtx, string>({
  id: 'packages',
  items: ['core', 'cli', 'sdk'],
  build: (pkg) =>
    loop<RepoCtx>({
      id: `verify-${pkg}`,
      maxIterations: 3,
      requireConvergence: true,
      body: () =>
        chain([
          task({
            id: 'build',
            lane: 'verify',
            run: (ctx: TaskContext<RepoCtx>) =>
              runChecked(ctx.context.repoDir, `npm run build -w packages/${pkg}`, ctx.signal),
          }),
          task({
            id: 'test',
            lane: 'verify',
            run: (ctx: TaskContext<RepoCtx>) =>
              runChecked(ctx.context.repoDir, `npm test -w packages/${pkg}`, ctx.signal),
          }),
        ]),
      // Auto-converges once `body` passes cleanly; skipped on the final exhausted iteration
      recover: (_ctx, err) => [
        agentTask({
          id: 'repair',
          lane: 'agent',
          runner: agents,
          request: (ctx: TaskContext<RepoCtx>) => ({
            adapter: 'coder',
            cwd: ctx.context.repoDir,
            prompt: `Fix packages/${pkg}:\n${err.causes.map((c) => c.message).join('\n')}`,
          }),
        }),
      ],
    }),
});

await scheduler.run(defineGraph<RepoCtx>('individual-repair', [repairEach]), {
  repoDir: process.cwd(),
  goal: 'Keep all workspace packages green',
});
```

### 4. Grouped Task Repair (`onFailure: 'continue'` + `loop.recover`)

When sibling checks can fail together and need one coordinated fix, put `expand({ onFailure: 'continue' })` inside a `loop`. All checks finish, their failures aggregate into `err.causes`, and a single repair agent fixes the whole batch before the next verification pass.

```ts
import { agentTask, defineGraph, expand, loop, task, type TaskContext } from '@cadre-dev/framework/graph';

const groupedRepair = loop<RepoCtx>({
  id: 'verify-workspace',
  maxIterations: 3,
  requireConvergence: true,
  body: () => [
    expand<RepoCtx>({
      id: 'checks',
      onFailure: 'continue', // let every check finish so all causes fan in together
      plan: () => [
        task({
          id: 'typecheck',
          lane: 'verify',
          run: (ctx: TaskContext<RepoCtx>) => runChecked(ctx.context.repoDir, 'npm run typecheck', ctx.signal),
        }),
        task({
          id: 'lint',
          lane: 'verify',
          run: (ctx: TaskContext<RepoCtx>) => runChecked(ctx.context.repoDir, 'npm run lint', ctx.signal),
        }),
        task({
          id: 'test',
          lane: 'verify',
          run: (ctx: TaskContext<RepoCtx>) => runChecked(ctx.context.repoDir, 'npm test', ctx.signal),
        }),
      ],
    }),
  ],
  recover: (_ctx, err) => [
    agentTask({
      id: 'joint-repair',
      lane: 'agent',
      runner: agents,
      request: (ctx: TaskContext<RepoCtx>) => ({
        adapter: 'coder',
        cwd: ctx.context.repoDir,
        prompt: `Fix all verification failures together:\n${err.causes.map((c) => `- ${c.nodeId}: ${c.message}`).join('\n')}`,
      }),
    }),
  ],
});

await scheduler.run(defineGraph<RepoCtx>('grouped-repair', [groupedRepair]), {
  repoDir: process.cwd(),
  goal: 'Repair cross-cutting build, lint, and test issues',
});
```

### 5. One-Shot Fallback, Branching & Guaranteed Cleanup (`catch`, `branch`, `runWhen`)

- **`catch`** attaches an owner-side recovery subgraph to any node (releasing the failed task's slot before splicing, so it never deadlocks).
- **`branch`** splices one matching case into the live DAG (`string`, `boolean` -> `'then'`/`'else'`, or `undefined` to skip).
- **`runWhen: 'always' | 'any-failed'`** runs read-only fan-in observation or cleanup even under default `fail-fast`, without swallowing upstream errors.

```ts
import { agentTask, branch, defineGraph, task, type TaskContext } from '@cadre-dev/framework/graph';

const draft = agentTask({
  id: 'draft',
  lane: 'agent',
  runner: agents,
  request: (ctx: TaskContext<RepoCtx>) => ({
    adapter: 'coder',
    cwd: ctx.context.repoDir,
    prompt: `Draft patch for: ${ctx.context.goal}`,
  }),
  // Scheduled one-shot fallback onto a different adapter if primary fails
  catch: (_ctx, err) => [
    agentTask({
      id: 'fallback-draft',
      lane: 'agent',
      runner: agents,
      request: (ctx: TaskContext<RepoCtx>) => ({
        adapter: 'planner',
        cwd: ctx.context.repoDir,
        prompt: `Primary draft failed (${err.message}). Draft patch for: ${ctx.context.goal}`,
      }),
    }),
  ],
});

const diffSize = task({
  id: 'diff-size',
  dependsOn: [draft],
  lane: 'verify',
  run: async (ctx: TaskContext<RepoCtx>) => {
    const stat = await runChecked(ctx.context.repoDir, 'git diff --stat', ctx.signal);
    return stat.split('\n').length;
  },
});

const reviewGate = branch<RepoCtx>({
  id: 'review-gate',
  dependsOn: [diffSize],
  select: (ctx) => ((ctx.output(diffSize) ?? 0) > 20 ? 'deep' : 'quick'),
  cases: {
    deep: [
      agentTask({
        id: 'deep-review',
        lane: 'agent',
        runner: agents,
        request: (ctx: TaskContext<RepoCtx>) => ({
          adapter: 'reviewer',
          cwd: ctx.context.repoDir,
          tools: { shell: false, write: false, delegate: false },
          prompt: 'Perform a thorough security and architecture review of git diff.',
        }),
      }),
    ],
    quick: [
      task({
        id: 'quick-check',
        lane: 'verify',
        run: (ctx: TaskContext<RepoCtx>) => runChecked(ctx.context.repoDir, 'npm test', ctx.signal),
      }),
    ],
  },
});

const cleanup = task({
  id: 'cleanup',
  dependsOn: [draft, reviewGate],
  runWhen: 'always', // runs even if upstream fails under default fail-fast
  slots: 0,
  run: (ctx: TaskContext<RepoCtx>) => ({
    draftStatus: ctx.status(draft),
    reviewStatus: ctx.status(reviewGate),
    error: ctx.error(reviewGate)?.message,
  }),
});

await scheduler.run(defineGraph<RepoCtx>('branch-and-cleanup', [draft, diffSize, reviewGate, cleanup]), {
  repoDir: process.cwd(),
  goal: 'Refactor auth middleware',
});
```

## Checkpointing & Companion Packages

### Prefix-Tree Checkpointing

Pass any `GraphCheckpointAdapter` to `scheduler.run()` to resume completed tasks, `expand.discover` manifests, and `loop.recover` iterations without re-running finished work. Use `invalidateCheckpoint()` to prune specific subtrees before re-running.

```ts
import { invalidateCheckpoint, type GraphCheckpoint, type GraphCheckpointAdapter } from '@cadre-dev/framework/graph';

let snapshot: GraphCheckpoint | null = null;
const checkpoint: GraphCheckpointAdapter = {
  load: () => snapshot,
  save: (next) => { snapshot = next; },
};

await scheduler.run(graph, ctx, { checkpoint });
if (snapshot) {
  snapshot = invalidateCheckpoint(snapshot, (segment) => segment === 'review');
}
```

### Isolated Git Worktrees (`@cadre-dev/workspace`)

```ts
import { WorktreeManager } from '@cadre-dev/workspace';

await using worktrees = new WorktreeManager({ gitDir: process.cwd(), stateDir: '.cadre/state' });
const lease = await worktrees.acquireDetached('HEAD');
try {
  // Run agents or verification in lease.path with CoW-accelerated checkouts
} finally {
  await lease.release();
}
```

### Docker Sandbox Driver (`@cadre-dev/sandbox-docker`)

```ts
import { Sandbox } from '@cadre-dev/framework/sandbox';
import { DockerSandboxDriver } from '@cadre-dev/sandbox-docker';

const dockerSandbox = new Sandbox({
  scratchBaseDir: '.cadre/scratch',
  driver: new DockerSandboxDriver({
    image: 'node:26-slim',
    resources: { memoryMb: 2048, pidsLimit: 256 },
  }),
});
await dockerSandbox.verify();
```

## Documentation

- [Architecture & API Reference](docs/architecture.md) — detailed reference for all 3 core layers (`sandbox`, `agent`, `graph`), platform confinement differences, adapter capabilities, failure/recovery semantics, and companion packages.

## Development & Testing

```bash
npm install
npm run typecheck
npm run build
npm test                  # unit, contract, fake-CLI full-stack, and OS confinement suites
npm run test:coverage     # full suite with enforced V8 coverage thresholds
npm run test:rust         # Rust unit tests for Windows AppContainer helper
npm run test:docker       # real Docker container E2E (requires Docker daemon)
```

Set `CADRE_REQUIRE_CONFINEMENT=1` (enabled in CI) to fail instead of skipping when host OS confinement preflight fails.

### Local Live-Agent Testing (Opt-In, Never Run in CI)

```bash
npm run test:live                                    # auto-detect installed CLIs on PATH
CADRE_LIVE_ADAPTERS=claude,copilot npm run test:live # run specific adapters (fails if missing)
CADRE_LIVE_RECORD=1 npm run test:live                # save redacted transcripts for parser fixtures
```

Overrides: `CADRE_LIVE_<ADAPTER>_BIN`, `CADRE_LIVE_<ADAPTER>_MODEL`, `CADRE_LIVE_SANDBOX_MODE=confined|disabled`.

## License

MIT — see [LICENSE](LICENSE).
