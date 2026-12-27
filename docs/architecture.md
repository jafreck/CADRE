# CADRE Architecture Reference

CADRE separates execution safety, multi-runtime agent invocation, and graph scheduling into **3 orthogonal layers** inside `@cadre-dev/framework` (zero runtime dependencies), plus 2 optional companion packages (`@cadre-dev/workspace` and `@cadre-dev/sandbox-docker`).

---

## Layer 1: `@cadre-dev/framework/sandbox`

Provides OS-level confinement and subprocess lifecycle management across macOS, Linux, and Windows:

- **`Sandbox`**: validates `writableRoots` against `protectedRoots` (`deniedWriteRoots`, `readOnlyRoots`, `defaultDenyParentRoots`, `namedRoots`), isolates per-invocation scratch `HOME`/`TMPDIR`/`XDG_*`, protects worktree `.git` markers as read-only, and dispatches to a `SandboxDriver`.
- **Built-in drivers**:
  - `SeatbeltDriver` (macOS `/usr/bin/sandbox-exec`, SBPL deny-default, scoped `com.apple.sandbox.pty`, loopback listener FD handoff)
  - `BwrapDriver` (Linux `/usr/bin/bwrap`, unshared namespaces, nested read-only overlays, in-namespace loopback bootstrap)
  - `AppContainerDriver` (Windows prebuilt Rust `cadre-appcontainer.exe`, unique AppContainer SID, Job Object kill-on-close, mutex-serialized ACLs)
  - `DirectDriver` (`mode: 'disabled'`, explicit unconfined host execution sharing the same timeout and cancellation semantics)
- **`runProcess` & `ThreeAxisTimeoutController`**: unified subprocess runner with detached process-group teardown (`SIGTERM` → `SIGKILL` / `taskkill /T /F`), `AbortSignal`, and monotonic `inactivityMs`, `progressMs`, and `totalMs` timeout axes.
- **Orthogonal `NetworkPolicy`**: `{ mode: 'none', listeners? }` vs `{ mode: 'online', allowedLoopbackPorts?, allowLocalLoopback?, listeners? }`. The sandbox layer contains zero agent-vendor auth logic.
  - *Platform differences under `mode: 'online'`*:
    - **macOS (`SeatbeltDriver`)**: outbound TCP restricted to port `443` plus explicit `allowedLoopbackPorts` (or all localhost TCP when `allowLocalLoopback: true`); `unixSocketDir` scopes `AF_UNIX` bind/connect.
    - **Linux (`BwrapDriver`)**: uses `--share-net` (shares the host network namespace; `allowedLoopbackPorts` and `allowLocalLoopback` are not port-filtered).
    - **Windows (`AppContainerDriver`)**: grants `INTERNET_CLIENT` capability (`allowedLoopbackPorts`, `allowLocalLoopback`, and `unixSocketDir` are not enforced separately; offline loopback handoff uses `listeners`).
    - **Docker (`DockerSandboxDriver`)**: maps `'none'` → `--network none` and `'online'` → `--network bridge` (loopback listener FD handoff is unsupported).

---

## Layer 2: `@cadre-dev/framework/agent`

Encapsulates headless agent CLI differences behind a clean, runtime-agnostic contract:

- **`AgentRequest` / `AgentResponse`**:
  - Expresses *intent* (`prompt`, `systemPrompt`, `cwd`, `model`, `effort`, semantic `ToolPolicy`, normalized `McpServerSpec`, `filesystem`, `timeout`, `signal`, `onEvent`).
  - `ToolPolicy` (`{ shell?, write?, delegate?, allow?, deny? }`) is translated natively by each adapter (Claude `--disallowedTools`, Copilot `--deny-tool`/`--excluded-tools`, DeepSeek ephemeral `--patch`, Antigravity scratch-HOME `hooks.json` — fails closed in unconfined mode).
  - Local HTTP `mcpServers` URLs (`127.0.0.1` / `localhost` / `[::1]`) automatically have their ports added to `network.allowedLoopbackPorts` by `AgentRunner`.
  - Each adapter owns its own auth preparation (`COPILOT_GITHUB_TOKEN` / `gh auth token`, Antigravity OAuth/Keychain into `scratchFiles`, `ANTHROPIC_API_KEY`, `DEEPSEEK_API_KEY`).
- **Unified `AgentEvent` stream**: every adapter (including Claude `--output-format stream-json --verbose`) streams normalized events (`text`, `thinking`, `tool_start`, `tool_end`, `usage`, `error`, `raw`). Progress timeout resets, `FileAgentLogSink`, and tool-call summaries all operate generically over `AgentEvent`.
- **`AgentRunner`**: hosts multiple named adapters simultaneously (e.g. `claude`, `copilot`, `deepseek`, `antigravity`), with per-adapter `RateLimitGate` by default so a rate limit on one provider does not stall workers on another, plus optional `CostEstimator` fallback when an adapter omits provider cost.

---

## Layer 3: `@cadre-dev/framework/graph`

CADRE owns scheduling; users own what is scheduled and how it fits in the graph.

### 4 Composable Primitives

1. **`task`**: leaf work unit (agent invocation or deterministic code). Acquires `slots` (default `1`; `0` for instant in-process glue) from a named `lane` (default `'default'`). Supports unified `retry` (independent `maxAttempts` + `maxInfraRetries`), `timeoutMs`, inline `onError` value fallback, owner-side `catch` scheduled recovery subgraph, and read-only fan-in `runWhen` (`'all-succeeded' | 'any-failed' | 'always'`; `'any-failed'` and `'always'` run for observation/cleanup under both `'continue'` and `'fail-fast'` without swallowing errors).
2. **`branch`**: evaluates `select(ctx)` (zero slots) and splices the chosen case's `GraphNode[]` directly into the global live DAG with a join barrier (supports scoped `onFailure` and owner-side `catch`). Returning `undefined` skips the branch; returning an unknown string key throws a `GraphError`.
3. **`loop`**: bounded iterative subgraph (`while` / `until`, `maxIterations`, `requireConvergence`, scoped `onFailure`, owner-side `catch`, and `recover`). Each iteration splices `body(iteration, ctx)` into the global live DAG under `.../iter-k/...` without holding slots between iterations. When `recover(ctx, err, iteration)` is provided, a failed iteration splices the recovery subgraph under `.../iter-k/recover/...` and advances to the next iteration on success, auto-converging once `body` succeeds cleanly (when `until` is omitted).
4. **`expand`**: dynamic subgraph expansion returning arbitrary `GraphNode[]` (including nested `loop`s, `branch`es, and weighted sub-DAGs) spliced into the global live DAG. Supports both pure `plan(ctx)` and checkpointed `discover(ctx)` + `build(manifest, ctx)`, plus scoped `onFailure: 'continue'` for fan-in error aggregation (`GraphError.causes`) into `catch` or an enclosing `loop.recover`.

**Pure combinators** (compile down to the 4 primitives with zero extra AST kinds):
- `chain(nodes)` — sequentially wires `dependsOn`
- `forEach({ id, items, build })` — builds an `expand` node over a collection
- `agentTask({ id, runner, request, ... })` — builds a `task` backed by `AgentRunner.run()` with automatic `AbortSignal` forwarding and transient retry classification

### Weighted Ready-DAG Scheduling

Every node has `weight` (default `1`). Whenever the graph initializes or splices new children via `branch`, `loop`, or `expand`, `Scheduler` recomputes exact-decimal critical-path metrics (`planDag`) across remaining active nodes and ranks ready work in each lane by:

1. Highest `criticalPathTail`
2. Highest `remainingSerialSteps`
3. Highest `downstreamCount`
4. Highest `weight`
5. Declaration order

Multiple graphs and direct `scheduler.runSlot()` callers can share one `Scheduler` instance (`{ concurrency: N }` or `{ lanes: { agent: 4, verify: 2 } }`).

### Lexical Scoping & Prefix-Tree Checkpointing

- `ctx.output(nodeOrId)` resolves a typed `NodeRef` (such as a `task`, `branch`, `loop`, or `expand` node returned by the DSL builders, preserving `TOutput` without manual casts) or a string `id` lexically from current scope upward (including prior completed iterations of an enclosing `loop`). `dependsOn`, `ctx.status()`, and `ctx.error()` also accept either string IDs or `NodeRef`s.
- `ctx.outputAt(executionPath)` resolves any exact path.
- `GraphCheckpoint` stores flat `outputs` and control `decisions` keyed by execution path; `invalidateCheckpoint(snapshot, predicate)` prunes matching subtrees cleanly.
