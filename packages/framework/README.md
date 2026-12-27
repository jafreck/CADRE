# `@cadre-dev/framework`

Minimal, zero-dependency agent orchestration core with 3 orthogonal layers:

- **`@cadre-dev/framework/sandbox`** — cross-platform OS confinement (`SeatbeltDriver`, `BwrapDriver`, `AppContainerDriver`, `DirectDriver`), `runProcess`, 3-axis timeouts, and `NetworkPolicy`.
- **`@cadre-dev/framework/agent`** — multi-adapter `AgentRunner` (`claude`, `copilot`, `deepseek`, `antigravity`), semantic `ToolPolicy`, normalized `McpServerSpec`, unified `AgentEvent` streaming, per-adapter `RateLimitGate`, `FileAgentLogSink`, and `CostEstimator`.
- **`@cadre-dev/framework/graph`** — dynamic weighted ready-DAG `Scheduler` with named concurrency lanes, 4 composable primitives (`task`, `branch`, `loop`, `expand`), combinators (`chain`, `forEach`, `agentTask`), typed `NodeRef`, `loop.recover` / `catch` failure recovery, `planDag`, and prefix-tree checkpointing.

## Install

Requires **Node.js >= 26**.

```bash
npm install @cadre-dev/framework
```

## Quick Start

```ts
import { Sandbox } from '@cadre-dev/framework/sandbox';
import { AgentRunner, claude } from '@cadre-dev/framework/agent';
import { Scheduler, agentTask, chain, defineGraph, task, type TaskContext } from '@cadre-dev/framework/graph';

type Ctx = { repoDir: string };

const sandbox = new Sandbox({ scratchBaseDir: '.cadre/scratch' });
await sandbox.verify();

const agents = new AgentRunner({ sandbox, adapters: { claude: claude() } });
const scheduler = new Scheduler({ lanes: { agent: 4, verify: 2 } });

const code = agentTask({
  id: 'code',
  lane: 'agent',
  runner: agents,
  request: (ctx: TaskContext<Ctx>) => ({ cwd: ctx.context.repoDir, prompt: 'Add unit tests for parser.ts' }),
});

const verify = task({
  id: 'verify',
  lane: 'verify',
  run: (ctx: TaskContext<Ctx>) =>
    sandbox.exec({ command: 'npm test', shell: true, cwd: ctx.context.repoDir, network: { mode: 'none' }, signal: ctx.signal }),
});

await scheduler.run(defineGraph<Ctx>('code-and-test', chain([code, verify])), { repoDir: process.cwd() });
```

See the [CADRE README](https://github.com/jafreck/CADRE/blob/main/README.md) for scenario guides (fan-out/fan-in, individual & grouped repair, branching, cleanup, checkpointing) and [docs/architecture.md](https://github.com/jafreck/CADRE/blob/main/docs/architecture.md) for the full API reference.
