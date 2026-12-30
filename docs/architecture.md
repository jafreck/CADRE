# CADRE Architecture & API Reference

CADRE separates execution safety, multi-runtime agent invocation, and graph scheduling into **3 orthogonal layers** inside `@cadre-dev/framework` (zero runtime dependencies), plus **2 optional companion packages** (`@cadre-dev/workspace` and `@cadre-dev/sandbox-docker`).

---

## Layer 1: `@cadre-dev/framework/sandbox`

Cross-platform OS confinement and subprocess lifecycle management across macOS, Linux, and Windows.

- **`Sandbox`**: validates `writableRoots` against `protectedRoots` (`deniedWriteRoots`, `readOnlyRoots`, `defaultDenyParentRoots`, `namedRoots`), creates per-invocation scratch `HOME`/`TMPDIR`/`XDG_*` directories (with optional `0o600` `scratchFiles`), protects worktree `.git` markers as read-only, exposes driver `capabilities` (`loopback`, `forwardHostPorts`, `loopbackListeners`) directly and via `verify()` / `checkHealth()`, and dispatches to a `SandboxDriver`.
- **Built-in drivers**:
  - `SeatbeltDriver` — macOS `/usr/bin/sandbox-exec`, deny-default SBPL, scoped `com.apple.sandbox.pty`, loopback listener FD handoff.
  - `BwrapDriver` — Linux `/usr/bin/bwrap`, unshared namespaces, nested read-only overlays, in-namespace loopback bootstrap.
  - `AppContainerDriver` — Windows prebuilt Rust `cadre-appcontainer.exe`, unique AppContainer SID, Job Object kill-on-close, mutex-serialized ACLs.
  - `DirectDriver` — `mode: 'disabled'`, explicit unconfined host execution sharing the same timeout and cancellation semantics.
- **`runProcess` & `ThreeAxisTimeoutController`**: unified subprocess spawner with detached process-group teardown (`SIGTERM` -> `SIGKILL` / `taskkill /T /F`), `AbortSignal` cancellation (preserving `cancelReason` on `SandboxExecResult`), mutually exclusive `timedOut` / `cancelled` flags, `SandboxOutputControls.noteProgress()`, and monotonic `inactivityMs`, `progressMs`, and `totalMs` timeout axes.
- **Orthogonal `NetworkPolicy`**: `{ mode: 'none', listeners? }`, `{ mode: 'loopback', forwardHostPorts? }`, or `{ mode: 'online', allowedLoopbackPorts?, allowLocalLoopback?, listeners? }`. The sandbox layer contains zero agent-vendor auth logic.

| Driver | `mode: 'none'` | `mode: 'loopback'` | `mode: 'online'` | Loopback listener handoff |
| --- | --- | --- | --- | --- |
| `SeatbeltDriver` (macOS) | No outbound network | All `localhost:*` bind/inbound/outbound allowed, external traffic denied (`forwardHostPorts` is not separately filtered) | Outbound TCP `443` + `allowedLoopbackPorts` (or all localhost TCP if `allowLocalLoopback`); `unixSocketDir` scopes `AF_UNIX` | Supported |
| `BwrapDriver` (Linux) | Unshared network namespace | Unshared network namespace (`lo` only); optional `forwardHostPorts` bridged over a read-only bind-mounted short Unix socket dir (unprivileged `127.0.0.1` ports) | `--share-net` (shares host network namespace; loopback ports not filtered per port) | Supported |
| `AppContainerDriver` (Windows) | No network capability | Unsupported (throws `SandboxUnavailableError`) | `INTERNET_CLIENT` capability (`allowedLoopbackPorts`, `allowLocalLoopback`, `unixSocketDir` not separately enforced) | Supported |
| `DockerSandboxDriver` | `--network none` | `--network none` (`forwardHostPorts` unsupported, throws `SandboxUnavailableError`) | `--network bridge` | Unsupported (throws `SandboxUnavailableError`) |

---

## Layer 2: `@cadre-dev/framework/agent`

Encapsulates headless agent CLI differences behind a clean, runtime-agnostic contract.

- **`AgentRequest` / `AgentResponse`**: expresses intent (`adapter`, `invocationId`, `prompt`, `systemPrompt`, `cwd`, `model`, `effort`, semantic `ToolPolicy`, normalized `McpServerSpec`, `filesystem` with OS-level `writableRoots` / `readableRoots` and agent-exposed `addDirs`, `timeout`, `env`, `onEvent`, `signal`, `tags`, `providerOptions`). `AgentResponse.model` is populated strictly when reported by the backend (`undefined` if unreported).
- **Semantic `ToolPolicy`**: `{ shell?, write?, delegate?, allow?, deny? }` translated natively by each adapter.
- **Normalized `McpServerSpec`**: `{ transport: 'stdio', command, args?, env?, cwd? }` or `{ transport: 'http', url, headers? }`. Local HTTP MCP URLs (`127.0.0.1`, `localhost`, `[::1]`) automatically have their ports added to `network.allowedLoopbackPorts` by `AgentRunner`.
- **Unified `AgentEvent` stream**: every adapter streams normalized events (`text`, `thinking`, `tool_start`, `tool_end`, `usage`, `error`, `raw`). Progress timeout resets (`isProgressAgentEvent`), `FileAgentLogSink`, and `toolCalls` summaries all operate generically over `AgentEvent`.
- **`AgentRunner`**: hosts multiple named adapters simultaneously with per-adapter `RateLimitGate` isolation by default (`'per-adapter'`, shared `RateLimitGate`, explicit map, or `'none'`), optional `invocationDelayMs` pacing, around-middleware (`wrapExec`) over every physical subprocess launch, `FileAgentLogSink`, and `CostEstimator` fallback when an adapter omits provider cost.

| Adapter | Factory | Default CLI | Auth & `ToolPolicy` enforcement |
| --- | --- | --- | --- |
| `ClaudeAdapter` | `claude(opts?)` | `claude` (`--output-format stream-json --verbose`) | `ANTHROPIC_API_KEY` / `CLAUDE_CODE_OAUTH_TOKEN`; `--disallowedTools`; `--tools` via `builtInTools` / `providerOptions.builtInTools`; automatic `stdin` transport for long prompts |
| `CopilotAdapter` | `copilot(opts?)` | `copilot` (`--output-format json`) | `COPILOT_GITHUB_TOKEN` or cached `gh auth token` (invalidated on auth error); `--deny-tool` / `--excluded-tools`; per-request `--context` via `providerOptions.contextTier` |
| `DeepSeekAdapter` | `deepseek(opts?)` | `dsh` (`--profile headless --json -`) | `DEEPSEEK_API_KEY`; ephemeral read-only `--patch` for `ToolPolicy`, MCP servers, and model overrides |
| `AntigravityAdapter` | `antigravity(opts?)` | `agy` (`--output-format stream-json`) | `GEMINI_API_KEY` or host OAuth / Keychain seeded into scratch `HOME` (invalidated on auth error); `PreToolUse` deny hooks in scratch `hooks.json` and `mcp_config.json` (uses an ephemeral isolated `HOME` when `Sandbox` confinement is disabled) |

### Adapter Authentication, Confined `HOME` Isolation & CI

Because confined `Sandbox` invocations strip unrelated host environment variables and assign a fresh per-invocation scratch `HOME` / `XDG_*` directory (`buildConfinedEnv`), interactive CLI logins stored in host home directories (such as `~/.claude` or `~/.dsh`) are **not** implicitly visible to confined agents. Each adapter explicitly forwards only its own credentials:

| Adapter | API Key / Token Env Vars | Subscription / OAuth Fallback | Headless CI Recommendation |
| --- | --- | --- | --- |
| `ClaudeAdapter` | `ANTHROPIC_API_KEY` | `CLAUDE_CODE_OAUTH_TOKEN` (confined & unconfined); host `~/.claude` only when `Sandbox` `mode: 'disabled'` | Export `ANTHROPIC_API_KEY` or `CLAUDE_CODE_OAUTH_TOKEN` (pass custom provider vars such as Bedrock/Vertex via `request.env`) |
| `CopilotAdapter` | `COPILOT_GITHUB_TOKEN` | Cached `gh auth token` when `COPILOT_GITHUB_TOKEN` is unset (overridable via `resolveAuthToken`) | Export `COPILOT_GITHUB_TOKEN` so `gh` CLI login is unnecessary |
| `DeepSeekAdapter` | `DEEPSEEK_API_KEY` | Host `~/.dsh` config only when `Sandbox` `mode: 'disabled'` | Export `DEEPSEEK_API_KEY` (or custom provider credentials via `request.env`) |
| `AntigravityAdapter` | `GEMINI_API_KEY` | Host `~/.gemini/antigravity-cli/*` or macOS Keychain seeded into mode-`0o600` scratch `HOME` when `GEMINI_API_KEY` is unset (overridable via `resolveAuth`) | Export `GEMINI_API_KEY` |

- **Explicit overrides & unsetting**: `request.env` merges over each adapter's auto-forwarded env vars; setting a key to `undefined` explicitly unsets an inherited variable in both confined mode and `DirectDriver`.
- **Confined CI runners**: Call `await sandbox.verify()` at startup to fail fast if OS confinement is unavailable. Inside Linux CI containers that block unprivileged user namespaces required by `bwrap`, either run `DockerSandboxDriver` from a host runner with Docker access or use `Sandbox({ mode: 'disabled' })` inside an already-isolated ephemeral CI job container.
- **Custom adapters**: Any custom `AgentAdapter` participates in the exact same contract by returning its required `env` and/or mode-`0o600` `scratchFiles` from `PreparedCliInvocation` — no changes to `Sandbox` are needed.

---

## Layer 3: `@cadre-dev/framework/graph`

CADRE owns scheduling; users own what is scheduled and how it fits in the graph.

### 4 Composable Primitives & 3 Pure Combinators

1. **`task`**: leaf work unit (agent invocation or deterministic code). Acquires `slots` (default `1`; `0` for instant in-process glue) from a named `lane` (default `'default'`). Supports `retry`, `timeoutMs`, inline `onError`, owner-side `catch`, and read-only fan-in `runWhen`.
2. **`branch`**: evaluates `select(ctx)` (zero slots) returning a case key, boolean (`true` -> `'then'`, `false` -> `'else'`), or `undefined` to skip, and splices the selected `GraphNode[]` into the live DAG with a join barrier. Unknown string keys throw `GraphError`.
3. **`loop`**: bounded iterative subgraph (`while`, `until`, `maxIterations`, `requireConvergence`, scoped `onFailure`, `catch`, and `recover`). Each iteration splices `body(iteration, ctx)` under `.../iter-k/...` without holding slots between iterations.
4. **`expand`**: dynamic subgraph expansion spliced into the live DAG with a join barrier. Supports pure `plan(ctx)` and checkpointed `discover(ctx)` + `build(manifest, ctx)`, plus scoped `onFailure` and `catch`.

Pure combinators compile directly to the 4 primitives with zero extra AST kinds:
- **`chain(nodes)`** — wires `dependsOn` sequentially across an array of nodes.
- **`forEach({ id, items, build, ... })`** — builds an `expand` node mapping a collection into child nodes.
- **`agentTask({ id, runner, request, mapResult?, throwOnFailure?, ... })`** — builds a `task` backed by `AgentRunner.run()`, forwarding `ctx.signal`, throwing `AgentTaskError` on `!response.ok` by default, and wiring transient error classification (`rate-limit` / `transport` + `retryAfterMs`) into `retry`.

### Failure & Recovery Semantics

| Mechanism | Scope | Behavior |
| --- | --- | --- |
| `retry` (`maxAttempts`, `maxInfraRetries`) | Single `task` | Independent logical and transient/infra retry budgets with fixed/linear/exponential backoff and `retryAfterMs` support |
| `onError` | Single `task` | Inline value fallback after retries exhaust (does not re-acquire slots) |
| `catch` | Any node (`task`, `branch`, `loop`, `expand`) | Owner-side scheduled recovery subgraph spliced under `<path>/catch/...` (releases task slot first); recovers node with catch outputs on success |
| `loop.recover` | `loop` iteration | Splices recovery subgraph under `.../iter-k/recover/...` on body failure, isolated from siblings; auto-converges once `body` passes cleanly when `until` is omitted; skipped on final exhausted iteration |
| `onFailure: 'continue'` | Graph run or composite (`branch`, `loop`, `expand`) | Lets sibling nodes finish and aggregates all child failures into `GraphError.causes` for `catch` or `loop.recover` |
| `runWhen: 'any-failed' \| 'always'` | Any node | Read-only fan-in observation or cleanup; executes under both `'fail-fast'` and `'continue'` without swallowing upstream errors |

### Weighted Ready-DAG Scheduling

Every node has a finite non-negative `weight` (default `1`). Whenever a graph initializes or splices children via `branch`, `loop`, or `expand`, `Scheduler` recomputes exact-decimal critical-path metrics (`planDag`) across active nodes and ranks ready tasks in each lane by:

1. Highest `criticalPathTail`
2. Highest `remainingSerialSteps`
3. Highest `downstreamCount`
4. Highest `weight`
5. Declaration order

Multi-slot tasks (`slots > 1`) use head-of-line reservation to prevent starvation by lower-priority 1-slot tasks. Multiple graphs and direct `scheduler.runSlot()` / `scheduler.acquireSlot()` callers can share one `Scheduler` instance (`{ concurrency: N }`, `{ lanes: { agent: 4, verify: 2 } }`, and optional custom `compareReady`).

#### Nested `Scheduler.run()` Graphs: Named Lanes vs `slots: 0`

Whenever possible, compose nested subgraphs with `expand`, `loop`, and `branch` inside a **single** graph so every leaf competes in one global critical-path priority queue. If you invoke nested `scheduler.run()` calls from inside `task` nodes on a shared `Scheduler` (for example, `stages -> units -> tasks -> work`):

- **Avoid `slots: 0` on parent tasks**: while `slots: 0` prevents deadlocking a shared lane at `concurrency: 1`, zero-slot tasks bypass lane capacity and critical-path `weight` ranking — all ready `slots: 0` siblings launch concurrently even at `concurrency: 1`.
- **Use dedicated named lanes per hierarchy level**: configure `new Scheduler({ lanes: { unit: c, task: c, work: c } })` and assign each level's tasks to its corresponding lane. Because parent and child tasks draw from distinct lanes, deadlock is impossible while critical-path `weight` ordering and concurrency bounds are strictly preserved at every level.

### Typed `NodeRef`, Lexical Scoping & Prefix-Tree Checkpointing

- **Typed `NodeRef`**: every builder (`task`, `agentTask`, `branch`, `loop`, `expand`, `forEach`) returns a `NodeRef<TOutput>` accepted by `dependsOn`, `ctx.output()`, `ctx.status()`, and `ctx.error()`. `ctx.output(ref)` preserves `TOutput | undefined` without manual casts.
- **Lexical scoping**: `ctx.output(refOrId)` resolves in the current scope upward (including prior completed iterations of an enclosing `loop`). Use `ctx.outputAt(executionPath)` and `ctx.statusAt(executionPath)` for exact paths.
- **Prefix-tree checkpointing**: `GraphCheckpoint` persists flat `outputs`, control `decisions` (including `expand.discover` manifests, branch picks, and loop iteration boundaries), and consumer `metadata` (`ctx.getMetadata` / `ctx.setMetadata` / `ctx.flushCheckpoint()`). `invalidateCheckpoint(snapshot, predicate)` prunes matching path segments and their descendants cleanly.

---

## Companion Packages

### `@cadre-dev/workspace`

Zero-runtime-dependency Git worktree management and Copy-on-Write (CoW) seed caching:

- **`WorktreeManager`** (implements `AsyncDisposable`):
  - `acquireDetached(baseCommit, options?)` — disposable detached worktree lease (`WorktreeLease` with `release()`), optionally hydrated with a CoW build cache (`WorkspaceCacheSeedSpec`).
  - `prepareBranch({ branchName, baseRef?, worktreePath?, resume? })` — persistent branch-backed worktree session.
  - `withPrivate(commitRef, fn)` — isolated single-commit private Git repository with no refs, alternates, or shared common gitdir, plus automatic `.git` pointer tamper validation before teardown.
  - `pruneOrphans(options?)` — crash-recovery cleanup pruning leftover `private-*` and interrupted lease directories under `runWorktreesDir` (preserving active leases, active private checkouts, and resumable `branch-*` sessions by default) and running `git worktree prune`.
  - `commitChanges(worktreePath, message, excludePaths?)`, `remove(worktreePath)`, `dispose({ removeSeeds? })`.
- **`CowSeedCache`** & helpers (`cloneDirCow`, `hashLockfiles`, `computeCacheSeedKey`, `sanitizeClonedSeedTree`): lockfile-keyed CoW seed promotion and cloning with automatic fallback when the filesystem does not support reflinks.

### `@cadre-dev/sandbox-docker`

Docker container driver plugging directly into `@cadre-dev/framework/sandbox`:

- **`DockerSandboxDriver`** (`SandboxDriver` with `mechanism: 'docker'` and `peerDependencies` on `@cadre-dev/framework@^0.25.0`):
  - Maps `network.mode` to `--network none` or `--network bridge`, configures container resource limits (`cpuShares`, `memoryMb`, `pidsLimit`, `ulimits`), and binds `writableRoots` (`:rw`), `scratchDir` (`:rw`), `explicitReadRoots` (`:ro`), and nested read-only overlays (`:ro`).
  - Forwards environment variables via `-e KEY` inherited from the `docker` CLI process environment (preventing secret leakage in host argv / `ps`).
  - Uses unique `--name` labels and runs `docker rm -f` on timeout or cancellation; sets `nodeExecutable` so `Sandbox.verify()` probes execute inside the container image.
