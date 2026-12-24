<div align="center">
  <h1>CADRE</h1>
  <p><strong>Coordinated Agent Development Runtime Engine</strong></p>
  <p>Parallel issue-to-PR automation for software teams, plus reusable framework packages for building your own agent workflows.</p>
  <p>
    <a href="https://github.com/jafreck/cadre/actions/workflows/ci.yml"><img src="https://github.com/jafreck/cadre/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="https://www.npmjs.com/package/@cadre-dev/cadre"><img src="https://img.shields.io/npm/v/@cadre-dev/cadre" alt="npm version" /></a>
    <a href="https://www.npmjs.com/package/@cadre-dev/cadre"><img src="https://img.shields.io/npm/dw/@cadre-dev/cadre" alt="npm downloads" /></a>
    <a href="https://codecov.io/gh/jafreck/cadre"><img src="https://img.shields.io/codecov/c/github/jafreck/cadre" alt="Coverage" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-yellow.svg" alt="License: MIT" /></a>
  </p>
</div>

# Overview
CADRE is automation for software development work that starts with an issue and ends with a verified pull request. It is designed for teams that want to move more work in parallel without giving up the structure of their existing repository, build, test, and review process.

CADRE pulls issues from your issue tracker, plans a dependency graph for optimal implementation ordering, launches a fleet of coordinated, specialized agents in parallel to analyze the requirements, plan the implementation, write the code and tests, and review before submitting a pull request. No longer do you need to manually jump between a dozen different sessions to maximize your AI-leverage, CADRE will handle the parallelization, isolation, and verification at a throughput not achievable manually, with a repeatable pipeline that produces auditable outputs instead of one-off agent sessions.

CADRE also ships with a generic agent orchestration framework that can be used to build any other multi-agent or multi-step systems. The CADRE framework combines workflow orchestration, supports multiple agent runtime backends, checkpointing, notifications, and validation into a system that can reliably coordinate complex work from intake through completion. See [CADRE The Framework](#cadre-the-framework) for more.


## How does it work?

`@cadre-dev/cadre` is opinionated about software delivery because effective teams use a structured process to avoid common pitfalls. They plan before implementing, verify that the result matches the requirements, make sure there is test coverage, and have teammates review the work before it is merged.

CADRE automates that same loop. Instead of manually iterating back and forth with an agent across multiple sessions, CADRE coordinates specialized agents through planning, implementation, testing, verification, and review so work moves through a repeatable pipeline from issue to pull request.

At a high level, CADRE:

- pulls work from your issue tracker
- analyzes the issue and plans an implementation order
- runs specialized agents in parallel inside isolated git worktrees
- writes code and tests, then verifies the results against your build and test commands
- prepares the final change for pull request creation and review

## Artifact Layout

By default, CADRE keeps all runtime state outside the target repository under `~/.cadre/<projectName>/` (configurable via `stateDir`). Worktrees, checkpoints, reports, fleet logs, and unified per-issue artifacts live there so the repo under development stays clean.

```text
~/.cadre/<projectName>/
  fleet-checkpoint.json
  fleet-progress.json
  agents/                           # scaffolded agent instruction templates
  agents-cache-<backend>/           # enriched agent files symlinked into worktrees
  logs/                             # fleet-level log files
  reports/
    run-report-<timestamp>.json
  worktrees/
    issue-<N>/                      # isolated git worktree for the issue
      .github/agents/               # symlinks to agents-cache-copilot (or .claude/agents/)
  issues/
    <N>/
      checkpoint.json
      checkpoint.backup.json
      issue.json
      repo-file-tree.txt
      analysis.md
      scout-report.md
      implementation-plan.md
      session-<id>.md
      diff-<id>.patch
      review-<id>.md
      review-<id>-summary.json
      whole-pr-diff.patch
      whole-pr-review.md
      integration-report.md
      pr-content.md
      contexts/
        <agent>-<timestamp>.json
      logs/                         # per-issue agent invocation logs
```

The exact files present depend on how far a run has progressed, but this is the normal text-based layout for checkpoints, reports, and intermediate artifacts.

## Install The Application

### Shared prerequisites

- Node.js 26+
- Git
- A local clone of the repository you want CADRE to work on
- A GitHub token in `GITHUB_TOKEN` when `platform` is `github`, or an Azure DevOps PAT when `platform` is `azure-devops`
- An agent backend CLI on `PATH`. CADRE defaults to `copilot`; `claude`, `deepseek` (`dsh`), and `antigravity` (`agy`) are also built in. If your install exposes a different command such as `gh copilot`, set the backend's `cliCommand` accordingly.
- A GitHub MCP server command when `platform` is `github`. The default is `github-mcp-server stdio`, but a Docker-backed local server also works well on every OS.

### macOS

Install the default prerequisites with Homebrew:

```bash
brew install node git github/gh-mcp/github-mcp-server
npm install -g @cadre-dev/cadre
export GITHUB_TOKEN=ghp_your_token
```

If you want to use Claude instead of the default Copilot backend:

```bash
npm install -g @anthropic-ai/claude-code
claude login
```

### Ubuntu

For a native Ubuntu install, install Node.js 26 and Git, then install CADRE:

```bash
sudo apt-get update
sudo apt-get install -y curl git
curl -fsSL https://deb.nodesource.com/setup_26.x | sudo -E bash -
sudo apt-get install -y nodejs
npm install -g @cadre-dev/cadre
export GITHUB_TOKEN=ghp_your_token
```

If you are using GitHub, make sure `github-mcp-server` is available on your `PATH` so CADRE can use the default `github-mcp-server stdio` configuration.

If you do not want to install the GitHub MCP server binary directly, use the Docker-backed option in [GitHub MCP Server Setup](#github-mcp-server-setup).

### Windows

The recommended setup is WSL2 with Ubuntu plus Docker Desktop. CADRE's current validation path uses Unix-style `which` lookups, so WSL2 is the practical path today.

Install the host-side pieces from PowerShell:

```powershell
wsl --install -d Ubuntu
winget install Docker.DockerDesktop
```

Then open the Ubuntu shell inside WSL2 and run the Ubuntu setup commands from the previous section.

If you prefer to stay outside WSL2, Git Bash is a better fit than plain PowerShell, but WSL2 is the recommended configuration.

## GitHub MCP Server Setup

If you install the `github-mcp-server` binary directly and keep it on `PATH`, the default configuration works.

If you want a cross-platform local server without installing the binary, use Docker and add this to `cadre.config.json`:

```json
{
  "github": {
    "auth": { "token": "${GITHUB_TOKEN}" },
    "mcpServer": {
      "command": "docker",
      "args": [
        "run",
        "-i",
        "--rm",
        "-e",
        "GITHUB_PERSONAL_ACCESS_TOKEN",
        "ghcr.io/github/github-mcp-server"
      ]
    }
  }
}
```

Before running CADRE with that configuration, make sure `GITHUB_PERSONAL_ACCESS_TOKEN` is set in the shell you are using:

```bash
export GITHUB_PERSONAL_ACCESS_TOKEN="$GITHUB_TOKEN"
```

GitHub App authentication is also supported if you do not want to use a token. See `docs/config-schema.md` for the full auth options.

## Quick Start

Install globally or use `npx`:

```bash
npm install -g @cadre-dev/cadre
```

Create a `cadre.config.json` in the repository you want CADRE to work on:

```json
{
  "projectName": "my-project",
  "platform": "github",
  "repository": "owner/repo",
  "repoPath": ".",
  "baseBranch": "main",
  "issues": {
    "ids": [42, 57, 61]
  },
  "options": {
    "maxParallelIssues": 3,
    "maxParallelAgents": 3
  },
  "commands": {
    "install": "npm install",
    "build": "npm run build",
    "test": "npm test"
  },
  "github": {
    "auth": { "token": "${GITHUB_TOKEN}" },
    "mcpServer": {
      "command": "docker",
      "args": [
        "run",
        "-i",
        "--rm",
        "-e",
        "GITHUB_PERSONAL_ACCESS_TOKEN",
        "ghcr.io/github/github-mcp-server"
      ]
    }
  }
}
```

Run the pipeline:

```bash
cadre run -c cadre.config.json
cadre status -c cadre.config.json
cadre run -c cadre.config.json --resume
cadre worktrees -c cadre.config.json
```

If you do not want a global install, the same commands work with `npx @cadre-dev/cadre`.

## Using Claude Instead Of Copilot

CADRE defaults to the Copilot backend. To switch to Claude, install the Claude CLI and set `agent.backend` to `claude`.

```bash
npm install -g @anthropic-ai/claude-code
claude login
```

```json
{
  "agent": {
    "backend": "claude",
    "model": "claude-opus-4-5",
    "timeout": 600000,
    "claude": {
      "cliCommand": "claude"
    }
  }
}
```

Common agent fields:

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `agent.backend` | `"copilot" \| "claude" \| "deepseek" \| "antigravity"` | `"copilot"` | Which AI backend CADRE uses for agent invocations |
| `agent.model` | `string` | backend default | Model override |
| `agent.timeout` | `number` | backend default | Timeout in milliseconds |
| `agent.copilot.cliCommand` | `string` | `"copilot"` | Copilot CLI executable |
| `agent.claude.cliCommand` | `string` | `"claude"` | Claude CLI executable |

## Using DeepSeek Harness

DeepSeek Harness is available through its `dsh` CLI. Install and authenticate `dsh`, then select the `deepseek` backend:

```json
{
  "agent": {
    "backend": "deepseek",
    "timeout": 600000,
    "deepseek": {
      "cliCommand": "dsh",
      "profile": "headless",
      "permissionMode": "workspace-write",
      "approvalPolicy": "never",
      "provider": "deepseek-official",
      "model": "deepseek-v4.1-flash",
      "reasoningEffort": "high"
    }
  }
}
```

The backend runs `dsh --profile headless --json`, sends the task over stdin, and reads DSH's newline-delimited JSON events. It prepends the active CADRE role instructions from `agent.deepseek.agentDir` (`{name}.md`) to each task because DSH headless has no named-agent discovery flag.

The example uses `deepseek-v4.1-flash` at `high` reasoning effort. The other supported model option in this example is `deepseek-v4-pro`:

| Model option | `agent.deepseek.model` | `agent.deepseek.reasoningEffort` |
| --- | --- | --- |
| DeepSeek V4.1 Flash (high) | `deepseek-v4.1-flash` | `high` |
| DeepSeek V4 Pro | `deepseek-v4-pro` | — |

- `agent.deepseek.provider`, `agent.deepseek.model`, and `agent.deepseek.reasoningEffort` are optional. When a model override (or invocation-level model override) is set, CADRE supplies a temporary DSH profile patch. No model override is emitted by default, so the active DSH headless profile's model selection is used. The generic `agent.model` setting is not passed to DSH.
- `agent.deepseek.permissionMode` defaults to `workspace-write`; `agent.deepseek.approvalPolicy` defaults to `never`, which is suitable for unattended runs.
- `agent.deepseek.agentDir` defaults to `agents` and resolves like the Copilot and Claude agent directories. CADRE's generated role files are read directly by the backend rather than copied into a CLI-specific worktree directory.
- MCP entries from the worktree's `.dsh/mcp.json` (including the `lore` entry CADRE writes) and `invocation.mcpServers` become a temporary DSH `mcp-client` patch for the run.

Relevant `deepseek` options:

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `agent.backend` | `"copilot" \| "claude" \| "deepseek"` | `"copilot"` | Agent backend identifier |
| `agent.deepseek.cliCommand` | `string` | `"dsh"` | DeepSeek Harness CLI executable |
| `agent.deepseek.profile` | `string` | `"headless"` | `dsh` profile to boot |
| `agent.deepseek.agentDir` | `string` | `"agents"` | Directory containing plain `{agent}.md` role instructions |
| `agent.deepseek.permissionMode` | `string` | `"workspace-write"` | Permission preset passed as `--permission-mode` |
| `agent.deepseek.approvalPolicy` | `"ask" \| "never"` | `"never"` | Approval policy passed as `--approval-policy` |
| `agent.deepseek.provider` | `string` | `"deepseek-official"` when a model is set | DSH provider route for a model override |
| `agent.deepseek.model` | `string` | — | DSH model id (`deepseek-v4.1-flash` or `deepseek-v4-pro`); omitted means use the profile selection |
| `agent.deepseek.reasoningEffort` | `string` | — | DSH reasoning effort used with a model override (for example, `high` with `deepseek-v4.1-flash`) |
| `agent.deepseek.extraArgs` | `string[]` | `[]` | Extra DSH arguments inserted before CADRE-managed arguments |
| `agent.deepseek.structuredUsageOnly` | `boolean` | `false` | Disable plain-text token-usage fallback output |

## Using Google Antigravity CLI

Google Antigravity CLI is available through `agy`. Install and authenticate `agy`, then select the `antigravity` backend:

```json
{
  "agent": {
    "backend": "antigravity",
    "timeout": 600000,
    "antigravity": {
      "cliCommand": "agy",
      "outputFormat": "json",
      "mode": "auto",
      "dangerouslySkipPermissions": true
    }
  }
}
```

The backend runs `agy -p <prompt> --output-format json` (or `stream-json`), prepends the active CADRE role instructions from `agent.antigravity.agentDir` (`{name}.md`), syncs custom agents into `.agents/agents/{name}.md`, and writes Lore MCP configuration to `.agents/mcp_config.json`.

Relevant `antigravity` options:

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `agent.backend` | `"copilot" \| "claude" \| "deepseek" \| "antigravity"` | `"copilot"` | Agent backend identifier |
| `agent.antigravity.cliCommand` | `string` | `"agy"` | Antigravity CLI executable |
| `agent.antigravity.agentDir` | `string` | `"agents"` | Directory containing plain `{agent}.md` role instructions |
| `agent.antigravity.outputFormat` | `"json" \| "stream-json"` | `"json"` | Headless output format forwarded as `--output-format` |
| `agent.antigravity.mode` | `"accept-edits" \| "auto" \| "plan"` | — | Agent execution mode passed as `--mode` |
| `agent.antigravity.model` | `string` | — | Antigravity model id; omitted means use the CLI default |
| `agent.antigravity.effort` | `"none" \| "low" \| "medium" \| "high" \| "xhigh" \| "max"` | — | Optional reasoning effort passed as `--effort` |
| `agent.antigravity.sandbox` | `boolean` | `false` | Pass `--sandbox` to `agy` |
| `agent.antigravity.dangerouslySkipPermissions` | `boolean` | `false` | Pass `--dangerously-skip-permissions` for unattended runs |
| `agent.antigravity.disableSlashCommands` | `boolean` | `false` | Pass `--disable-slash-commands` in print mode |
| `agent.antigravity.noServer` | `boolean` | `false` | Pass `--no-server` to use an embedded language server |
| `agent.antigravity.printTimeout` | `string` | — | Optional headless timeout passed as `--print-timeout` (e.g. `"10m"`) |
| `agent.antigravity.extraArgs` | `string[]` | `[]` | Extra arguments inserted before CADRE-managed arguments |
| `agent.antigravity.structuredUsageOnly` | `boolean` | `false` | Disable plain-text token-usage fallback output |

## How The Application Works

CADRE processes each issue through a five-phase pipeline:

1. Analysis and scouting
2. Planning
3. Implementation
4. Integration verification
5. Pull request composition

Each issue runs in its own git worktree. Multiple issues run in parallel up to your configured concurrency limit.

### Built-in agent roster

All 14 built-in agents are registered in the compile-time typed `AGENT_REGISTRY` (`src/agents/registry.ts`):

| Agent | Phase | Purpose |
| --- | --- | --- |
| `issue-analyst` | 1 | Analyze issue requirements, change type, and scope |
| `codebase-scout` | 1 | Locate relevant files, dependencies, and tests |
| `dependency-analyst` | 1 | Infer cross-issue dependency DAG relationships |
| `implementation-planner` | 2 | Break work into dependency-aware sessions and steps |
| `adjudicator` | 2 | Choose between competing implementation plans |
| `code-writer` | 3 | Implement code changes for a session |
| `test-writer` | 3 | Write unit and integration tests for session changes |
| `code-reviewer` | 3 | Review session changes for correctness |
| `whole-pr-reviewer` | 3 | Review the full PR diff across all sessions |
| `fix-surgeon` | 3 / 4 | Apply targeted fixes for review, build, lint, or test failures |
| `integration-checker` | 4 | Verify build, test, and lint commands pass |
| `pr-composer` | 5 | Draft the pull request title, body, and labels |
| `conflict-resolver` | 0 | Resolve git rebase/merge conflicts for PR branches |
| `dep-conflict-resolver` | 0 | Resolve merge conflicts when composing DAG dependency branches |

## Packages & CADRE The Framework

This repository is organized into three packages:

- `@cadre-dev/cadre` (root): the CLI application, issue-to-PR pipeline, GitHub/Azure DevOps providers, git worktree management, and built-in agent templates
- `@cadre-dev/framework`: the generic orchestration framework exposing four subpaths:
  - `@cadre-dev/framework/core`: logging (`Logger`, `LoggerLike`, `RuntimeEvent`) and token cost estimation (`CostEstimator`)
  - `@cadre-dev/framework/runtime`: agent backends, launchers, retry logic, process utilities, isolation providers (`HostProvider`, `ProviderRegistry`), command diagnostics, and token tracking
  - `@cadre-dev/framework/flow`: a declarative flow DSL and the `FlowRunner` execution engine
  - `@cadre-dev/framework/util/fs`: atomic file/JSON write and directory utilities
- `@cadre-dev/runtime-provider-docker`: Docker container isolation provider plugin (`DockerProvider`) registered with `ProviderRegistry` when `isolation.provider` is `"docker"`

Use `@cadre-dev/framework` when you want to coordinate agents or workflow steps in any domain.

## Framework Packages And Extension Points

The framework exposes reusable extension points without patching CADRE core:

- `@cadre-dev/framework/runtime`: `registerAgentBackendFactory()` for backend plugins
- `@cadre-dev/framework/runtime`: `ProviderRegistry` for isolation provider registration and capability discovery
- `@cadre-dev/framework/flow`: composable declarative flow nodes (`defineFlow`, `step`, `parallel`, `loop`, `conditional`, `gate`, `subflow`)

The application uses those primitives to build the software-development workflow. The framework lets you use the same primitives for a completely different workflow.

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

The pool also supports custom priority keys via `compare`, stable FIFO ties, cancellation, and `lease.yieldTo(nextPriority, signal, onBeforeWait)`. Use `ctx.getWorkerPool<MyPriority>()` for a custom key; the type must match the pool supplied to the runner. The accessor defaults to numeric priorities and returns `undefined` when no pool is configured. Yielding retains the slot unless a strictly higher-priority waiter is queued; the optional hook can release a worktree or another expensive resource before waiting again. A child flow inherits its parent's pool unless it supplies its own.

Call `await ctx.flushCheckpoint()` inside a node to persist current checkpoint metadata before that node completes. It waits for the adapter write, propagates failures, and is a no-op when no checkpoint adapter is configured. It does not mark the current node complete; automatic checkpointing still records completion separately. `catchError` deliberately disables checkpointing in its `try` scope: when an outer adapter is configured, an explicit flush there rejects with a descriptive error (which the catch handler can intercept). Flush from the catch handler, `finally`, or the outer flow when persistence is required.

### Weighted DAG planning

`planDag({ nodes, label?, completed? })` is a pure graph helper in `@cadre-dev/framework/flow`. Each node has `id`, optional `dependsOn`, and a single `weight` (default `1`). It returns lexical topological order, priority-ready order, weighted critical tails, downstream reachability, structural depth and width. `maxDependencyDepth` reports the longest chain regardless of weights; `remainingSerialSteps` is the maximum downstream node count, including the node itself. Ready work is ordered by weighted tail, remaining serial steps, downstream reach, own weight, then lexical ID. `completed` nodes satisfy dependencies but are omitted from `readyOrder`. The helper does not execute nodes: use its ranks with `FlowRunner.readyNodeComparator` when you need execution.

## A More Realistic Framework Example

The example below is intentionally not about code generation. It shows a support escalation workflow that filters for urgent incidents, gathers customer context in parallel, builds a briefing packet, and routes enterprise customers directly to an on-call response.

That is an easy-to-evaluate example because the value is obvious: less manual triage, faster response time, and better context when a human needs to step in.

```ts
import {
  FlowRunner,
  conditional,
  defineFlow,
  fromContext,
  fromStep,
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

async function getCustomerProfile(customerId: string) {
  return { customerId, name: 'Acme Corp', owner: 'oncall-enterprise' };
}

async function getRecentIncidents(customerId: string) {
  return [{ id: 'INC-991', status: 'resolved' }, { id: 'INC-1040', status: 'open' }];
}

async function notifyOnCall(brief: unknown) {
  return { routedTo: 'pager', brief };
}

async function enqueueForFollowUp(brief: unknown) {
  return { routedTo: 'priority-queue', brief };
}

const flow = defineFlow<{ ticket: Ticket }>('support-escalation', [
  step({
    id: 'intake',
    input: fromContext('ticket'),
    run: (_ctx, ticket) => ticket as Ticket,
  }),
  gate({
    id: 'urgent-only',
    input: fromStep('intake'),
    evaluate: (_ctx, ticket) => {
      const current = ticket as Ticket;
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
          input: fromStep('intake'),
          run: async (_ctx, ticket) => getCustomerProfile((ticket as Ticket).customerId),
        }),
      ],
      history: [
        step({
          id: 'load-history',
          input: fromStep('intake'),
          run: async (_ctx, ticket) => getRecentIncidents((ticket as Ticket).customerId),
        }),
      ],
    },
  }),
  step({
    id: 'build-brief',
    input: {
      ticket: fromStep('intake'),
      context: fromStep('collect-context'),
    },
    run: (_ctx, input) => {
      const ticket = input.ticket as Ticket;
      const context = input.context as {
        customer: { 'load-customer': unknown };
        history: { 'load-history': unknown };
      };

      return {
        ticketId: ticket.id,
        plan: ticket.plan,
        summary: ticket.summary,
        customer: context.customer['load-customer'],
        recentIncidents: context.history['load-history'],
      };
    },
  }),
  conditional({
    id: 'route-ticket',
    when: (ctx) => {
      const brief = ctx.getStepOutput('build-brief') as { plan: string };
      return brief.plan === 'enterprise';
    },
    then: [
      step({
        id: 'page-on-call',
        input: fromStep('build-brief'),
        run: async (_ctx, brief) => notifyOnCall(brief),
      }),
    ],
    else: [
      step({
        id: 'create-priority-queue-item',
        input: fromStep('build-brief'),
        run: async (_ctx, brief) => enqueueForFollowUp(brief),
      }),
    ],
  }),
]);

const runner = new FlowRunner({ concurrency: 2 });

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

For the full DSL reference, see `docs/flow-dsl.md`.

## CLI Commands

- `cadre run`: process issues with the agent pipeline (`-c/--config`, `-r/--resume`, `-d/--dry-run`, `-i/--issue`, `-p/--parallel`, `--no-pr`, `--respond-to-reviews`, `--skip-agent-validation`, `--skip-validation`, `--no-autoscaffold`, `--refresh-agents`, `--dag`)
- `cadre status`: show fleet and issue progress (`-c/--config`, `-i/--issue`)
- `cadre reset`: reset fleet or issue state (`-c/--config`, `-i/--issue`, `-p/--phase`)
- `cadre report`: show a summary report of pipeline runs (`-c/--config`, `-f/--format`, `--history`)
- `cadre worktrees`: list or prune CADRE-managed worktrees (`-c/--config`, `--prune`)
- `cadre init`: initialize CADRE in the current repository (`-y/--yes`, `--repo-path`)
- `cadre agents list | scaffold | validate`: inspect, scaffold (`-f/--force`), or validate agent instruction files (`-c/--config`)
- `cadre validate`: run pre-flight validation checks against the configuration (`-c/--config`)

## Design Principles

1. No AI logic in the runtime. The runtime manages processes, git, files, and orchestration.
2. File-based IPC. Agents communicate through files, not in-process APIs.
3. Worktree isolation. Each issue gets its own git worktree.
4. Idempotent resume. Re-running with `--resume` is safe.
5. Git operations belong to the runtime. Agents write files, while CADRE handles the git lifecycle.
6. Flow-first pipeline execution. Per-issue phases, gates, retries, and commits are declared in `buildIssueFlow()` and executed by `FlowRunner`.

## Docs

- `docs/config-schema.md`: full configuration schema
- `docs/architecture.md`: high-level architecture and package boundaries
- `docs/flow-dsl.md`: framework flow DSL reference
- `docs/container-usage.md`: containerized usage
- `docs/security.md`: security model and isolation notes

## License

This project is licensed under the [MIT License](LICENSE).
