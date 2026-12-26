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

# Overview

**CADRE** (Coordinated Agent Development Runtime Engine) coordinates safe, concurrent execution of heterogeneous agent invocations and deterministic steps across macOS, Linux, and Windows.

Core design principles:
- **CADRE owns scheduling; users own what is scheduled and how it fits in the graph.**
- **Zero-dependency core** with 3 orthogonal layers and clean public interfaces.
- **Native weighted ready-DAG scheduling** with named concurrency lanes (`agent`, `verify`, etc.).
- **4 composable primitives** (`task`, `branch`, `loop`, `expand`) that treat agent calls and deterministic code identically.
- **Cross-platform OS sandboxing** (macOS Seatbelt, Linux `bwrap`, Windows AppContainer + Job Objects, plus opt-in Docker).

## Packages

- **`@cadre-dev/framework`** (`packages/framework/`, zero runtime dependencies):
  - `@cadre-dev/framework/sandbox`: unified `Sandbox` coordinator, `ProcessRunner` (detached process groups + 3-axis monotonic timeouts), and pluggable drivers (`SeatbeltDriver`, `BwrapDriver`, `AppContainerDriver`, `DirectDriver`)
  - `@cadre-dev/framework/agent`: multi-adapter `AgentRunner`, runtime adapters (`claude`, `copilot`, `deepseek`, `antigravity`), semantic `ToolPolicy`, normalized `McpServerSpec`, unified `AgentEvent` stream, `RateLimitGate`, `FileAgentLogSink`, and `CostEstimator`
  - `@cadre-dev/framework/graph`: dynamic weighted ready-DAG `Scheduler` with lanes, 4 composable primitives (`task`, `branch`, `loop`, `expand`), pure combinators (`chain`, `forEach`, `agentTask`), exact-decimal `planDag`, unified `executeWithRetry`, and prefix-tree checkpointing
- **`@cadre-dev/workspace`** (`packages/workspace/`): unified `WorktreeManager` (detached leases, branch sessions, and single-commit private repositories) and `CowSeedCache`
- **`@cadre-dev/sandbox-docker`** (`packages/sandbox-docker/`): `DockerSandboxDriver` implementing `SandboxDriver` for `@cadre-dev/framework/sandbox`

## Quick Example

```ts
import { Sandbox } from '@cadre-dev/framework/sandbox';
import { AgentRunner, claude, deepseek, antigravity } from '@cadre-dev/framework/agent';
import { Scheduler, defineGraph, task, agentTask, loop, branch, expand } from '@cadre-dev/framework/graph';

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
  },
});

const scheduler = new Scheduler({
  lanes: { agent: 4, verify: 2 },
});

const graph = defineGraph<{ repoDir: string; goal: string }>('implement-feature', [
  agentTask({
    id: 'plan',
    lane: 'agent',
    weight: 3,
    runner: agents,
    request: (ctx) => ({
      adapter: 'planner',
      cwd: ctx.context.repoDir,
      tools: { shell: false, write: false, delegate: false },
      prompt: `Break down into weighted units: ${ctx.context.goal}`,
    }),
  }),
  expand({
    id: 'units',
    dependsOn: ['plan'],
    discover: (ctx) => JSON.parse(ctx.output<{ text: string }>('plan')!.text) as Array<{ id: string; weight: number; dependsOn?: string[] }>,
    build: (units) =>
      units.map((unit) =>
        loop({
          id: unit.id,
          dependsOn: unit.dependsOn,
          weight: unit.weight,
          maxIterations: 3,
          requireConvergence: true,
          until: (ctx) => ctx.output<{ branch?: string }>('verdict')?.branch === 'pass',
          body: () => [
            agentTask({
              id: 'code',
              lane: 'agent',
              weight: unit.weight,
              runner: agents,
              retry: { maxAttempts: 1, maxInfraRetries: 5 },
              request: (ctx) => ({
                adapter: 'coder',
                cwd: ctx.context.repoDir,
                tools: { shell: true, write: true, delegate: false },
                prompt: `Implement ${unit.id}`,
              }),
            }),
            task({
              id: 'verify',
              dependsOn: ['code'],
              lane: 'verify',
              weight: 1,
              run: (ctx) =>
                sandbox.exec({
                  command: 'npm test',
                  shell: true,
                  cwd: ctx.context.repoDir,
                  network: { mode: 'none' },
                  signal: ctx.signal,
                }),
            }),
            branch({
              id: 'verdict',
              dependsOn: ['verify'],
              select: (ctx) => (ctx.output<{ exitCode: number }>('verify')!.exitCode === 0 ? 'pass' : 'retry'),
              cases: {
                pass: [task({ id: 'done', slots: 0, run: () => ({ ok: true }) })],
                retry: [task({ id: 'collect', slots: 0, run: () => ({ ok: false }) })],
              },
            }),
          ],
        }),
      ),
  }),
]);

await scheduler.run(graph, { repoDir: process.cwd(), goal: 'Add caching layer' });
```

See [docs/architecture.md](docs/architecture.md) for the full architecture and API reference.

## Development

```bash
npm install
npm run typecheck
npm run build
npm test
```

## License

MIT — see [LICENSE](LICENSE).
