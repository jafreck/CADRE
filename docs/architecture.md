# Cadre Architecture

**Cadre** (Coordinated Agent Development Runtime Engine) is a multi-phase, AI-agent pipeline that autonomously resolves GitHub/ADO issues by coordinating a fleet of specialized agents across a structured 5-phase workflow.

---

## 1. High-Level Component Architecture

### Package Boundaries

This monorepo is split into three packages with clear boundaries:

- **`@cadre-dev/cadre`** (`src/`): the CADRE CLI and software-delivery application (issue-to-PR pipeline, GitHub/Azure DevOps providers, git worktree management, Lore integration, notifications, validation, and built-in agent templates).

- **`@cadre-dev/framework`** (`packages/framework/`): generic agent orchestration primitives published under five subpaths:
  - `@cadre-dev/framework/core`: logger (with `flush()`), generic `RuntimeEvent`, and `CostEstimator` (configurable input/output split and cache pricing)
  - `@cadre-dev/framework/runtime`: agent backends (`CopilotBackend`, `ClaudeBackend`, `DeepSeekHarnessBackend`), backend factory registry, launcher, retry executor, process utilities (`exec`, `execShell`, `spawnProcess`, `killAllTrackedProcesses`), isolation providers (`HostProvider`, `ProviderRegistry`), command diagnostics, contract validation, and token tracking
  - `@cadre-dev/framework/flow`: declarative flow/graph DSL and `FlowRunner` with loops, conditionals, parallel fan-out/fan-in, `map` (dynamic fan-out), `catchError` (try/catch/finally), `sequence`, `gatedStep`, per-node timeout/retry, flow-level timeout, abort/cancellation, and checkpoint snapshots
  - `@cadre-dev/framework/util/fs`: atomic JSON/file write and directory filesystem helpers
  - `@cadre-dev/framework/workspace`: Git worktrees, isolated checkouts and CoW seed management
- **`@cadre-dev/runtime-provider-docker`** (`packages/runtime-provider-docker/`): Docker container isolation provider (`DockerProvider`) loaded via `src/platform/provider-loader.ts` when `isolation.provider` is `"docker"`.

Framework consumers can pass `initialTreeOid` to `WorktreePool.acquire(baseCommit, options)` to populate a private detached lease directly from a Git tree without checking out the base first. `HEAD` remains at the base commit, while the index and working tree start at the requested tree (its differences from the base are staged). The exact-tree path does not run checkout hooks. Where available, fresh leases use a CoW seed keyed by the tree object ID; writable leases are never shared or reused.

When a checkout must not share the source repository's refs, history or writable Git metadata, use `PrivateWorktreePool` instead. Open one pool per exclusively owned, run-specific state directory:

```ts
await using pool = await PrivateWorktreePool.open({ gitDir, stateDir });
await pool.checkout({ commit, tree }, async ({ path }) => {
  await work(path);
});
```

Each callback gets a fresh shallow repository containing only the requested commit and tree. Grant workers access only to the checkout, not its parent. `auto` shares a CoW seed for the same commit where supported, with Git checkout as fallback. A CoW checkout is accepted only if `git status --porcelain --ignored` is empty, so a checkout contains exactly the commit's files, including no extra ignored files. The pool retains the latest requested base and any bases still in use. It removes each private repository on callback exit, including failures. Opening a pool removes abandoned pools from earlier processes in that run-specific state directory while preserving pools still open in this process; therefore callers must hold their run's exclusive lock before opening it. `dispose()` closes admission, drains outstanding checkouts, removes the pool and its seeds, then removes the empty run state directory.

Cadre-specific subsystems live in `src/`:
- **CLI & runtime wiring**: `src/index.ts`, `src/cli/` (`agents.ts`, `init.ts`, `prompts.ts`, `status-renderer.ts`, `command-error-handler.ts`), `src/core/runtime.ts` (lazy service wiring for all commands), `src/core/run-coordinator.ts`, `src/core/services/` (`status-service.ts`, `reset-service.ts`, `report-service.ts`, `worktree-lifecycle-service.ts`)
- **Fleet orchestration**: `src/core/fleet/` (`fleet-orchestrator.ts`, `fleet-scheduler.ts`, `fleet-reporter.ts`, `fleet-event-bus.ts`, `checkpoint-reconciler.ts`, `merge-conflict-resolver.ts`, `dependency-resolver.ts`, `work-item-dag.ts`) and `src/core/merge/` (`pr-completion-queue.ts`, `merge-retry.ts`)
- **Flow-first per-issue pipeline**: `src/core/pipeline/` (`issue-orchestrator.ts`, `issue-flow.ts`, `phase-registry.ts`, `phase-executor.ts`, `phase-gate.ts`), `src/executors/` (5 phase executors), `src/core/issue/` (`issue-budget-guard.ts`, `issue-notifier.ts`), `src/core/checkpoint.ts`, `src/core/progress.ts`, `src/core/task-queue.ts`
- **Agents & schemas**: `src/agents/registry.ts` (single compile-time typed `AGENT_REGISTRY` + derived `AGENT_DEFINITIONS`), `src/agents/schemas.ts` (consolidated Zod schemas), `src/agents/context-builder.ts`, `src/agents/result-parser.ts`, `src/agents/types.ts`, `src/core/agent-launcher.ts`
- **Platform & Git**: `src/platform/` (`github-provider.ts` directly backed by `@octokit/rest`, `azure-devops-provider.ts`, `factory.ts`, `provider.ts`, `provider-loader.ts`) and `src/git/` (`worktree.ts` with canonical `WorktreeManager`, `agent-file-sync.ts`, `worktree-cleaner.ts`, `dependency-branch-merger.ts`, `commit.ts`)
- **Lore, notifications, validation**: `src/core/lore/` (`lore-index-builder.ts`, `lore-mcp-config.ts`), `src/notifications/`, `src/validation/`

### Extension Model (Plugin APIs)

Cadre exposes extension points across the framework and application:

- **Agent backends**: register backend factories with `registerAgentBackendFactory()` and resolve via `createAgentBackend()` from `@cadre-dev/framework/runtime`.
- **Token accounting**: `parseCopilotUsageFile`, `parseCopilotJsonl`, `parseClaudeJsonEnvelope`, and `parseDshJsonl` report inclusive `input`: cache reads and writes are disjoint subsets, not additional tokens. Do not add a separate `reasoning` count to `output`. JSONL can use a terminal token total or recover a **partial** lower bound from calls, messages and checkpoints. Replayed snapshots are not additional calls. DSH `step_end` usage samples are summed across disjoint steps, with `inputTokens` mapped to `freshInput` plus cache buckets; any missing step sample marks the aggregate partial. No recognized counters means no measured usage; an explicit zero is valid.
- **Reconciling sources**: `reconcileTokenUsage(receipt, stream)` from `@cadre-dev/framework/runtime` combines overlapping observations of **one invocation**, without adding their totals. Prefer the receipt's label when complete, or a complete alternate source covering the same evidence. Contradictions produce a partial result retaining measured lower bounds. Sum results only across disjoint invocations.
- **Confined Copilot receipts**: `withCopilotUsageReceipt(async receipt => …)` gives each invocation a private `path` for `--usage-output-file`. Grant only its `writableRoot` alongside the existing sandbox roots, never the temporary directory or the workspace of a read-only role. Call `await receipt.read()` after the process exits, inside the callback. Missing, unsafe or oversized receipts supply no evidence; host I/O errors surface. The helper cleans up on success and failure.
- **Model attribution**: use optional `TokenUsageDetail.byModel` for a disjoint, balanced breakdown. An `unknown` row is measured but unattributed usage. Without a balanced split, only aggregate counters are returned; `model` is a display label that may be the selected or fallback model, not proof it incurred every token. `status` describes completeness of aggregate token counts, not billing or attribution.
- **Token limits**: `TokenTracker.isWithinBudget` includes equality. Fleet/work-item thresholds warn from 80% through 100%; only usage above the limit is exceeded. An unset or zero limit is unlimited.
- **Isolation providers**: register instances/factories via `ProviderRegistry` (`HostProvider` built in; `DockerProvider` via `@cadre-dev/runtime-provider-docker`), discover capabilities (`describe()`, `getCapabilities()`), and optionally expose readiness probes via `healthCheck()`.
- **Checkpoint storage**: `CheckpointManager` / `FleetCheckpointManager` accept a pluggable `CheckpointStore`; default is `FileSystemCheckpointStore`.
- **Notifications**: register provider factories with `registerNotificationProviderFactory()` (built-ins remain `webhook`, `slack`, `log`).
- **Phase manifest & flow**: `PHASE_MANIFEST` in `src/core/pipeline/phase-registry.ts` declares all 5 phases, executors, and gates; `buildIssueFlow()` in `src/core/pipeline/issue-flow.ts` wires them directly into a `FlowRunner` flow.
- **Static agent registry**: `AGENT_REGISTRY: Readonly<Record<AgentName, AgentSpec>>` in `src/agents/registry.ts` enforces at compile time that every `AgentName` defines both agent metadata and its context descriptor.

```mermaid
graph TD
    CLI["CLI<br/>(index.ts · cli/agents.ts · cli/init.ts)"]

    subgraph Config
        CL["ConfigLoader<br/>(config/loader.ts)"]
        Schema["CadreConfig Schema<br/>(config/schema.ts)"]
    end

    subgraph Runtime ["Core Runtime"]
        CR["CadreRuntime (lazy)<br/>(core/runtime.ts)"]
        RC["RunCoordinator"]
        FO["FleetOrchestrator"]
        FRec["CheckpointReconciler"]
        MCR["MergeConflictResolver"]
        IO["IssueOrchestrator<br/>(FlowRunner + buildIssueFlow)"]
        RRO["ReviewResponseOrchestrator"]
        PM["PHASE_MANIFEST<br/>(core/pipeline/phase-registry.ts)"]
        FCM["FleetCheckpointManager"]
        CM["CheckpointManager"]
        PRG["PhaseGates (x4)"]
    end

    subgraph Executors ["Phase Executors (1-5)"]
        APE["AnalysisPhaseExecutor (1)"]
        PPE["PlanningPhaseExecutor (2)"]
        IPE["ImplementationPhaseExecutor (3)"]
        IVE["IntegrationPhaseExecutor (4)"]
        PCE["PRCompositionPhaseExecutor (5)"]
    end

    subgraph Agents ["Agent Layer"]
        REG["AGENT_REGISTRY<br/>(agents/registry.ts)"]
        SCH["Zod Schemas<br/>(agents/schemas.ts)"]
        AB["AgentBackend (@cadre-dev/framework/runtime)"]
        CB["ClaudeBackend"]
        CPB["CopilotBackend"]
        DSB["DeepSeekHarnessBackend"]
        AL["AgentLauncher"]
        CTX["ContextBuilder"]
        RP["ResultParser"]
        SQ["SessionQueue"]
    end

    subgraph Platform
        PP["PlatformProvider"]
        GHP["GitHubProvider (Octokit)"]
        ADOP["AzureDevOpsProvider"]
        ISO["Isolation (Host / Docker)"]
    end

    subgraph Git
        WM["WorktreeManager<br/>(git/worktree.ts)"]
        AFS["AgentFileSync · WorktreeCleaner<br/>DependencyBranchMerger · CommitManager"]
    end

    subgraph Support
        CE["CostEstimator"]
        LOG["Logger"]
        NM["NotificationManager"]
        RW["ReportWriter"]
        FPW["FleetProgressWriter"]
    end

    CLI --> CL
    CLI --> CR
    CR --> RC
    RC --> FO & WM & PP

    FO --> IO & RRO & FCM & FRec & MCR
    IO --> PM & CM & PRG
    PM --> APE & PPE & IPE & IVE & PCE

    APE & PPE & IPE & IVE & PCE --> AL & CTX & RP
    CTX --> REG
    REG --> SCH
    RP --> SCH
    AL --> AB & ISO
    AB --> CB & CPB & DSB
    IPE --> SQ

    PP --> GHP & ADOP
    WM --> AFS

    IO --> CE & LOG
    RC --> NM & RW & FPW
```

---

## 2. Per-Issue Pipeline Sequence

The standard pipeline runs all 5 phases sequentially. `--respond-to-reviews` re-runs phases 3–5 after resetting their checkpoint state.

```mermaid
sequenceDiagram
    participant U as User / CLI
    participant RT as CadreRuntime
    participant FO as FleetOrchestrator
    participant IO as IssueOrchestrator
    participant CM as CheckpointManager
    participant WM as WorktreeManager
    participant PG as PhaseGate
    participant EX as PhaseExecutor (1-5)
    participant AL as AgentLauncher
    participant PP as PlatformProvider

    U->>RT: cadre run --issue N
    RT->>PP: loadConfig + listIssues
    RT->>WM: createWorktree(issue)
    RT->>FO: run()
    FO->>IO: new IssueOrchestrator(issue)
    IO->>CM: load() / startPhase(1)

    loop Phase 1 – Analysis & Scouting
        IO->>EX: execute(PhaseContext)
        EX->>AL: launchAgent(issue-analyst)
        AL-->>EX: AgentResult
        EX->>AL: launchAgent(codebase-scout)
        AL-->>EX: AgentResult
        EX-->>IO: PhaseResult
        IO->>CM: completePhase(1, output)
    end

    IO->>PG: AnalysisToPlanningGate.validate()
    PG-->>IO: pass / warn / fail

    loop Phase 2 – Planning
        IO->>EX: execute(PhaseContext)
        EX->>AL: launchAgent(implementation-planner)
        AL-->>EX: AgentSession[] (cadre-json)
        EX-->>IO: PhaseResult
        IO->>CM: completePhase(2, output)
    end

    IO->>PG: PlanningToImplementationGate.validate()
    PG-->>IO: pass

    loop Phase 3 – Implementation (per session)
        IO->>EX: execute()
        EX->>AL: launchAgent(code-writer)
        AL-->>EX: result
        EX->>AL: launchAgent(test-writer)
        EX->>AL: launchAgent(code-reviewer)
        opt review issues found
            EX->>AL: launchAgent(fix-surgeon)
        end
        EX->>AL: launchAgent(whole-pr-reviewer)
        EX-->>IO: PhaseResult
        IO->>CM: completePhase(3, output)
    end

    IO->>PG: ImplementationToIntegrationGate.validate()

    loop Phase 4 – Integration Verification
        IO->>EX: execute()
        EX->>AL: launchAgent(integration-checker)
        EX-->>IO: PhaseResult
        IO->>CM: completePhase(4)
    end

    IO->>PG: IntegrationToPRGate.validate()

    loop Phase 5 – PR Composition
        IO->>EX: execute()
        EX->>AL: launchAgent(pr-composer)
        EX->>PP: createPullRequest()
        EX-->>IO: PhaseResult
        IO->>CM: completePhase(5)
    end

    IO-->>FO: IssueResult
    FO-->>RT: FleetResult
    RT->>U: Report + notifications
```

---

## 3. Agent Assignment by Phase

```mermaid
graph LR
    subgraph P1["Phase 1 · Analysis & Scouting"]
        A1["issue-analyst<br/><i>Requirements extraction,<br/>change classification,<br/>scope estimate</i>"]
        A2["codebase-scout<br/><i>File discovery,<br/>dependency mapping</i>"]
    end

    subgraph P2["Phase 2 · Planning"]
        A3["implementation-planner<br/><i>Emits AgentSession[] via<br/>cadre-json block</i>"]
        A3a["adjudicator<br/><i>(ambiguity resolution)</i>"]
    end

    subgraph P3["Phase 3 · Implementation (loops per session)"]
        A4["code-writer<br/><i>Write/edit source files</i>"]
        A5["test-writer<br/><i>Write/edit tests</i>"]
        A6["code-reviewer<br/><i>Review diff</i>"]
        A7["fix-surgeon<br/><i>Targeted fixes</i>"]
        A8["whole-pr-reviewer<br/><i>Full PR review<br/>(post-session)</i>"]
    end

    subgraph P4["Phase 4 · Integration Verification"]
        A9["integration-checker<br/><i>Build / test / lint</i>"]
        A10["fix-surgeon<br/><i>(remediation)</i>"]
    end

    subgraph P5["Phase 5 · PR Composition"]
        A11["pr-composer<br/><i>Title, body, labels</i>"]
    end

    A6 -- "issues found" --> A7
    A8 -- "issues found" --> A7
    A9 -- "failures found" --> A10

    style P1 fill:#e8f4e8,stroke:#4caf50
    style P2 fill:#e8f0fb,stroke:#5c85d6
    style P3 fill:#fff3e0,stroke:#ff9800
    style P4 fill:#fce4ec,stroke:#e91e63
    style P5 fill:#e0f7fa,stroke:#00bcd4
```

---

## 4. Core Class Relationships

```mermaid
classDiagram
    class CadreRuntime {
        -config RuntimeConfig
        +validate() boolean
        +run() FleetResult
        +status(issueNumber?) void
        +reset(issueNumber?, fromPhase?) void
        +report(options?) void
        +listWorktrees() void
        +pruneWorktrees() void
    }

    class RunCoordinator {
        -config RuntimeConfig
        -provider PlatformProvider
        -notifications NotificationManager
        +validate() boolean
        +run() FleetResult
    }

    class FleetOrchestrator {
        -issues IssueDetail[]
        -fleetCheckpoint FleetCheckpointManager
        -mergeConflictResolver MergeConflictResolver
        +run() FleetResult
        +runReviewResponse(issueNumbers?) FleetResult
        -processIssue(issue) IssueResult
    }

    class CheckpointReconciler {
        +reconcile() void
    }

    class MergeConflictResolver {
        +buildCompletionQueueConflictResolver() MergeConflictResolverFn
        +resolveDagDependencyMergeConflict(issue, ctx) boolean
    }

    class IssueOrchestrator {
        -issue IssueDetail
        -executors Map~number, PhaseExecutor~
        -checkpoint CheckpointManager
        +run() IssueResult
    }

    class ReviewResponseOrchestrator {
        +run(issueNumbers?) ReviewResponseResult
    }

    class CheckpointManager {
        -progressDir string
        +load(workItemId) CheckpointState
        +startPhase(id) void
        +completePhase(id, output) void
        +startSubTask / completeSubTask / failSubTask()
        +resetPhases(ids) void
        +recordTokenUsage()
        +recordGateResult()
    }

    class FleetCheckpointManager {
        +load() FleetCheckpointState
        +setWorkItemStatus(id, status) void
        +recordTokenUsage(id, tokens) void
    }

    class PhaseExecutor {
        <<interface>>
        +id number
        +name string
        +execute(ctx PhaseContext) string
    }

    class AgentLauncher {
        -inner FrameworkAgentLauncher
        +init() void
        +launchAgent(invocation, worktreePath) AgentResult
        +validateAgentFiles(dir) string[]
    }

    class AgentBackend {
        <<interface>>
        +invoke(invocation, worktreePath) AgentResult
    }

    class ClaudeBackend {
        +invoke(invocation, worktreePath) AgentResult
    }

    class CopilotBackend {
        +invoke(invocation, worktreePath) AgentResult
    }

    class DeepSeekHarnessBackend {
        +invoke(invocation, worktreePath) AgentResult
    }

    class PlatformProvider {
        <<interface>>
        +listIssues(params) IssueDetail[]
        +createPullRequest(params) PullRequestInfo
        +listPRReviews(number) PRReview[]
        +applyLabels(number, labels) void
    }

    class SessionQueue {
        -sessions AgentSession[]
        +getReady() AgentSession[]
        +complete(sessionId) void
        +fail(sessionId) void
        +isComplete() boolean
    }

    CadreRuntime --> RunCoordinator
    RunCoordinator --> FleetOrchestrator
    RunCoordinator --> PlatformProvider
    FleetOrchestrator --> IssueOrchestrator
    FleetOrchestrator --> ReviewResponseOrchestrator
    FleetOrchestrator --> FleetCheckpointManager
    FleetOrchestrator --> CheckpointReconciler
    FleetOrchestrator --> MergeConflictResolver
    IssueOrchestrator --> PhaseExecutor
    IssueOrchestrator --> CheckpointManager
    PhaseExecutor <|.. AnalysisPhaseExecutor
    PhaseExecutor <|.. PlanningPhaseExecutor
    PhaseExecutor <|.. ImplementationPhaseExecutor
    PhaseExecutor <|.. IntegrationPhaseExecutor
    PhaseExecutor <|.. PRCompositionPhaseExecutor
    ImplementationPhaseExecutor --> SessionQueue
    AgentLauncher --> AgentBackend
    AgentBackend <|.. ClaudeBackend
    AgentBackend <|.. CopilotBackend
    AgentBackend <|.. DeepSeekHarnessBackend
    PlatformProvider <|.. GitHubProvider
    PlatformProvider <|.. AzureDevOpsProvider
```

---

## 5. Artifact / Data Flow Through the Pipeline

Each phase produces structured Markdown artifacts (with embedded `cadre-json` blocks validated against `src/agents/schemas.ts`) consumed by the next gate and phase. The checkpoint tracks all of this durably under `<stateDir>/issues/<N>/`.

```mermaid
flowchart LR
    ISSUE[("GitHub / ADO\nIssue #N")]

    subgraph Phase1["Phase 1 · Analysis"]
        P1A["issue-analyst"]
        P1B["codebase-scout"]
        P1O[/"analysis.md\nscout-report.md"/]
    end

    subgraph G12["Gate 1→2\nAmbiguity check"]
        GR12{"pass?"}
    end

    subgraph Phase2["Phase 2 · Planning"]
        P2["implementation-planner"]
        P2O[/"implementation-plan.md\n(cadre-json sessions[])"/]
    end

    subgraph G23["Gate 2→3\nSession schema check"]
        GR23{"pass?"}
    end

    subgraph Phase3["Phase 3 · Implementation (×sessions)"]
        P3A["code-writer"]
        P3B["test-writer"]
        P3C["code-reviewer"]
        P3D["fix-surgeon"]
        P3E["whole-pr-reviewer"]
        P3O[/"diff-&lt;id&gt;.patch\nreview-&lt;id&gt;.md\nwhole-pr-review.md"/]
    end

    subgraph G34["Gate 3→4\nDiff present check"]
        GR34{"pass?"}
    end

    subgraph Phase4["Phase 4 · Integration"]
        P4["integration-checker"]
        P4O[/"integration-report.md"/]
    end

    subgraph G45["Gate 4→5\nIntegration clean"]
        GR45{"pass?"}
    end

    subgraph Phase5["Phase 5 · PR Composition"]
        P5["pr-composer"]
        P5O[/"pr-content.md\nPull Request (platform)"/]
    end

    subgraph CP["Checkpoint (per phase)"]
        CPS[("checkpoint.json\n- completedPhases\n- completedSubTasks\n- tokenUsage\n- gateResults")]
    end

    ISSUE --> P1A & P1B --> P1O
    P1O --> GR12
    GR12 -- pass --> P2 --> P2O
    GR12 -- "fail → ambiguity comment" --> ISSUE

    P2O --> GR23
    GR23 -- pass --> P3A --> P3B --> P3C
    P3C -- issues --> P3D
    P3D --> P3C
    P3C -- clean --> P3E
    P3E -- issues --> P3D
    P3E --> P3O

    P3O --> GR34
    GR34 -- pass --> P4 --> P4O

    P4O --> GR45
    GR45 -- pass --> P5 --> P5O

    P1O & P2O & P3O & P4O & P5O --> CPS
```

---

## 6. Checkpoint / Pipeline State Machine

`CheckpointManager` persists state to disk after every transition, enabling safe resume (`--resume`) and review-response rewind (`resetPhases([3,4,5])`).

```mermaid
stateDiagram-v2
    [*] --> idle : load checkpoint

    state "Phase N" as PhN {
        [*] --> phaseStarted : startPhase(N)

        state "Task Loop" as TL {
            [*] --> taskPending
            taskPending --> taskRunning   : startTask(id)
            taskRunning  --> taskComplete : completeTask(id)
            taskRunning  --> taskFailed   : failTask(id, err)
            taskFailed   --> taskRunning  : retry (attempts < max)
            taskFailed   --> taskBlocked  : attempts ≥ max → blockTask(id)
            taskComplete --> taskPending  : next task
            taskBlocked  --> [*]          : skip session
            taskComplete --> [*]          : all tasks done
        }

        phaseStarted --> TL
        TL --> gateValidation : PhaseResult emitted
        gateValidation --> phaseComplete : gate pass / warn
        gateValidation --> phaseFailed   : gate fail (critical)
        phaseComplete --> [*]
        phaseFailed   --> [*]
    }

    idle --> PhN         : phase not in completedPhases
    idle --> PhN_done    : phase in completedPhases (skip)
    PhN_done --> idle    : advance to next phase
    PhN --> idle         : advance

    state "Review-Response" as RR {
        [*] --> resetPhases : resetPhases([3,4,5])
        resetPhases --> PhN : re-run phases 3-5
    }

    idle --> RR          : --respond-to-reviews
```

---

## 7. Runtime Filesystem Layout

All per-issue artifacts, checkpoints, contexts, and agent invocation logs live under the unified `<stateDir>/issues/<N>/` directory (resolved via `issueStateDir()` in `src/config/loader.ts`).

```mermaid
graph TD
    ROOT["~/.cadre/&lt;projectName&gt;/"]

    ROOT --> WT["worktrees/"]
    ROOT --> ISS["issues/"]
    ROOT --> AG["agents/   (templates)"]
    ROOT --> AGC["agents-cache-&lt;backend&gt;/"]
    ROOT --> FLOG["logs/   (fleet logs)"]
    ROOT --> REPS["reports/\n  run-report-&lt;timestamp&gt;.json"]

    WT --> WTN["issue-&lt;N&gt;/   (git worktree)"]
    WTN --> GHA[".github/agents/\n*.agent.md (symlinks)"]

    ISS --> CADRE["&lt;N&gt;/"]

    CADRE --> CP["checkpoint.json\n  completedPhases[]\n  completedSubTasks[]\n  tokenUsage{}\n  gateResults{}"]
    CADRE --> AR["analysis.md"]
    CADRE --> SR["scout-report.md"]
    CADRE --> IP["implementation-plan.md"]
    CADRE --> IR["integration-report.md"]
    CADRE --> PRC["pr-content.md"]
    CADRE --> CTX["contexts/\n  &lt;agent&gt;-&lt;timestamp&gt;.json"]
    CADRE --> ILOG["logs/\n  &lt;agent&gt; invocation logs"]

    ROOT --> FCP["fleet-checkpoint.json\n  workItems{}\n  tokenUsage{}\n  startedAt / updatedAt"]
    ROOT --> FP["fleet-progress.json"]

    style ROOT fill:#f5f5f5,stroke:#888
    style WT fill:#e8f4e8,stroke:#4caf50
    style CADRE fill:#fff3e0,stroke:#ff9800
    style AG fill:#e8f0fb,stroke:#5c85d6
```

---

## 8. Manifest-Driven Flow-First Pipeline

`PHASE_MANIFEST` in `src/core/pipeline/phase-registry.ts` is the **single source of truth** for all pipeline phase metadata. Rather than scattering phase registrations, gate assignments, and review-response membership across multiple files, every piece of per-phase configuration lives in one typed array entry and is compiled into a `@cadre-dev/framework/flow` `FlowDefinition` by `buildIssueFlow()` in `src/core/pipeline/issue-flow.ts`.

### `PhaseManifestEntry` Fields

| Field | Type | Purpose |
|-------|------|---------|
| `id` | `number` | 1-based phase number (execution order) |
| `name` | `string` | Human-readable phase label |
| `executorFactory` | `() => PhaseExecutor` | Factory that instantiates the phase executor |
| `gate` | `PhaseGate \| null` | Post-phase gate for output validation; `null` for the final phase |
| `critical` | `boolean` | If `true`, a gate failure aborts the issue pipeline |
| `commitType` | `string?` | Conventional-commit type for the per-phase git commit |
| `commitMessage` | `string?` | Commit message template; `{issueNumber}` is interpolated |
| `includeInReviewResponse` | `boolean` | Whether this phase runs in the `--respond-to-reviews` pipeline |

### Derived Constructs

All downstream constructs are computed directly from `PHASE_MANIFEST`:

- **`IssueOrchestrator` executors** — maps `PHASE_MANIFEST` in order via each `executorFactory()` into an ID-keyed executor map.

- **`buildGateMap()`** — iterates `PHASE_MANIFEST` and collects entries where `gate !== null` into a `Record<number, PhaseGate>` keyed by `id`.

- **`buildIssueFlow()`** — builds the declarative `FlowDefinition` in `src/core/pipeline/issue-flow.ts` directly from `PHASE_MANIFEST`, wiring resume skip checks, gate validation & retries, phase-1 ambiguity checks, and per-phase commit/finalize steps for `FlowRunner`.

- **Review-response phases** — computed by filtering `PHASE_MANIFEST` on `includeInReviewResponse === true` and mapping to `id`.

```mermaid
flowchart TD
    M["PHASE_MANIFEST\n(PhaseManifestEntry[])"]

    M -->|"executorFactory()"| E["Map&lt;number, PhaseExecutor&gt;"]
    M -->|"buildIssueFlow()"| F["FlowDefinition\n(FlowRunner)"]
    M -->|"filter includeInReviewResponse"| RRP["Review-response phase IDs\n[3, 4, 5]"]

    E --> IO["IssueOrchestrator"]
    F --> IO
    RRP --> RRO["ReviewResponseOrchestrator"]
```

Adding a new phase requires only a single new object in `PHASE_MANIFEST`; all derived constructs update automatically.

---

## 9. Orchestrator Decomposition

### `IssueOrchestrator` (Flow-First Per-Issue Coordinator)

| Module | File | Responsibility |
|--------|------|---------------|
| `PHASE_MANIFEST` | `src/core/pipeline/phase-registry.ts` | Static phase metadata, executor factories, gates, commit templates, and lookup helpers |
| `buildIssueFlow()` | `src/core/pipeline/issue-flow.ts` | Declarative `@cadre-dev/framework/flow` definition wiring resume skip, gate validation & retry, ambiguity checks, and per-phase commit/finalize |
| `IssueBudgetGuard` | `src/core/issue/issue-budget-guard.ts` | Per-issue token recording, budget-exceeded detection, and one-shot budget-warning notification dispatch |

### `FleetOrchestrator` (Multi-Issue Fleet Coordinator)

| Module | File | Responsibility |
|--------|------|---------------|
| `FleetOrchestrator` | `src/core/fleet/fleet-orchestrator.ts` | Single-issue lifecycle, completion queue promotion, reporting, and fleet budget enforcement |
| `FleetScheduler` | `src/core/fleet/fleet-scheduler.ts` | Bounded-concurrency and DAG wave scheduling across issues |
| `CheckpointReconciler` | `src/core/fleet/checkpoint-reconciler.ts` | 4-phase resume reconciliation of stale checkpoint statuses against live PR state |
| `MergeConflictResolver` | `src/core/fleet/merge-conflict-resolver.ts` | PR completion-queue and DAG dependency merge conflict resolution |
| `FleetReporter` | `src/core/fleet/fleet-reporter.ts` | Result aggregation, run report persistence, and fleet progress updates |
| `FleetEventBus` | `src/core/fleet/fleet-event-bus.ts` | Fleet progress event appending and notification dispatching |
| `IssueNotifier` | `src/core/issue/issue-notifier.ts` | Issue-started, phase-completed, issue-failed, and issue-completed notification events |

---

## Key Design Principles

| Principle | Implementation |
|-----------|---------------|
| **Resumability** | `CheckpointManager` persists every phase/task transition to disk; reruns skip completed phases |
| **Pluggable backends** | `AgentBackend` interface — swap Claude ↔ Copilot ↔ DeepSeek Harness via config |
| **Pluggable platforms** | `PlatformProvider` interface — GitHub and Azure DevOps implementations |
| **Gate-driven quality** | Dedicated `PhaseGate` validates each phase's output before advancing |
| **Fleet parallelism** | `FleetOrchestrator` runs multiple issues concurrently up to `maxParallelIssues` |
| **Isolated worktrees** | Each issue gets its own `git worktree` — no cross-issue file conflicts |
| **Two-level planning** | Planner emits `AgentSession[]` (sessions → steps); `SessionQueue` drives phase 3 iteration |
| **Budget enforcement** | `CostEstimator` tracks token usage and raises `BudgetExceededError` when the configured limit is hit |
