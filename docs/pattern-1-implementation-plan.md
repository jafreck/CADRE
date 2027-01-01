# CADRE Greenfield Architecture & Implementation Plan (Pattern 1)

## 1. Goal & Target Architecture

Build CADRE **from scratch** as **4 lean, self-contained Rust library crates** (`cadre-sandbox`, `cadre-workspace`, `cadre-agent`, `cadre-graph`), exposed to Node.js, Python, and any future 3rd+ language through **one static binary (`cadre-runtime`)** speaking newline-delimited JSON-RPC over `stdin`/`stdout`, with concrete vendor agent profiles defined once in a shared data manifest and exposed via a **separate package/submodule**.

### Locked Greenfield Decisions
- **Complete greenfield API:** No backwards compatibility with legacy N-API/PyO3 contracts or `public-api-contract.test.ts`. Async-first where I/O happens; pure value objects for immutable configs.
- **Single static binary (Pattern 1):** Zero N-API, zero PyO3, zero `cadre-helper`. Build **1 static binary** (`cadre-runtime`) per OS/arch reused by npm (`@cadre-dev/native-<triple>`), PyPI (`py3-none-<platform>` via `hatchling` + wheel tag), and any future language (Go, Ruby, CLI).
- **Coarse-grained RPC (21 methods, 4 live handle types):** Immutable configs (`SandboxConfig`, `FsPolicy`, `EnvPolicy`, `AgentProfile`) are pure value objects passed by value (zero server handles, zero lazy-constructor bugs). Only live OS/stateful resources get handle IDs (`child`, `workspaceLease`, `lanePool`, `graphRun`). Bulk cancellation uses native host `AbortController` / `asyncio.TaskGroup` -> `runtime.cancel` rather than a separate RPC `ProcessGroup` handle.
- **Lean, zero-hardcoding `cadre-sandbox`:** 4 drivers (`bwrap`, `seatbelt`, in-process Windows `appcontainer` + Job Object, `docker`), `NetworkMode::{Online, None}` (default `Online`), `EnvPolicy::{Inherit { remove, set }, Clean { pass_through, set }}` (default `Inherit`), generic scratch dir (`HOME`/`TMPDIR`/`XDG_*`). OS runtime library/device paths are read-only driver internals; user toolchains, home dirs, and env vars are never hardcoded. No `cadre-helper`, no `presets.rs`, no `strip_vscode_env`, no `loopback`/`relay`/`CAC1`.
- **Full `cadre-workspace` with internal CoW:** Isolated `git worktree` checkouts, cross-process `AsyncFileLock`, and built-in Copy-on-Write `SeedCache` (APFS `clonefile` / Linux `reflink` / Windows copy fallback + sanitization) encapsulated behind 4 coarse workspace RPC methods.
- **Generic ACP only in core `cadre-agent` + data-driven profiles:** Core Rust engine speaks **generic ACP only** (no `claude.rs` `stream-json` fallback, no hardcoded vendor profiles in core). Concrete agent profiles (Claude via its ACP package, Copilot, DeepSeek, Antigravity) are defined once in a shared declarative manifest (`profiles/agents.json`) and packaged in a **separate package/submodule** (`@cadre-dev/agents` / `cadre.agents` / `cadre-agent-profiles`).
- **Fused `cadre-graph` inside `cadre-runtime`:** Full 4-primitive workflow engine (`task`, `branch`, `loop`, `expand` + checkpoints + weighted lane scheduling) stays in Rust (`cadre-graph`), with `LanePool` bound directly inside `RunEngine` (zero host-side slot ping-pong). `cadre-runtime` pushes handle-scoped wakeup events when a shared `LanePool` slot or backoff timer unblocks a run, emits composite completion metadata (`selectedCase`, `childPaths`, `iterations`, `terminatedBy`), and returns initial statuses on checkpoint resume so host `ctx.output()`, `ctx.status()`, `ctx.error()`, and `ctx.getMetadata()` stay **100% synchronous** even for non-JSON host objects.

```mermaid
flowchart LR
    subgraph Core["4 Lean Rust Library Crates (Zero External Helper)"]
        SB["cadre-sandbox (bwrap / seatbelt / in-process AppContainer / docker)"]
        WS["cadre-workspace (git worktree + locks + CoW SeedCache)"]
        AG["cadre-agent (Generic ACP Client + Runner + RateLimit + FileLog)"]
        GR["cadre-graph (RunEngine with fused LanePool + DAG + Checkpoints)"]
        SB --- Schema["Flat Wire Schema (serde + JsonSchema)"]
        WS --- Schema
        AG --- Schema
        GR --- Schema
    end

    Profiles["Shared Manifest: profiles/agents.json (Claude ACP, Copilot, etc.)"]

    subgraph Bin["Single Static Binary: cadre-runtime"]
        RPC["Stdio NDJSON-RPC + Priority Channels + 4 Handle Types + EOF Teardown"]
        RPC --> SB
        RPC --> WS
        RPC --> AG
        RPC --> GR
    end

    subgraph Node["Node.js"]
        TSClient["~200 LOC Stdio Client + Generated protocol.ts"]
        TSGraph["~250 LOC Async Graph Closure Driver"]
        TSAgents["Separate Package/Submodule: agents"]
        TSGraph --> TSClient
        TSAgents --> TSClient
    end

    subgraph Py["Python (Pure py3-none Wheel)"]
        PyClient["~200 LOC asyncio Client + Generated _protocol.py"]
        PyGraph["~250 LOC Async Graph Closure Driver"]
        PyAgents["Separate Submodule: cadre.agents"]
        PyGraph --> PyClient
        PyAgents --> PyClient
    end

    subgraph LangN["Future Language #3+ (Go / Ruby / CLI)"]
        NClient["~200 LOC Stdio Client + Generated Types"]
    end

    TSClient <-->|"stdin/stdout NDJSON"| RPC
    PyClient <-->|"stdin/stdout NDJSON"| RPC
    NClient <-->|"stdin/stdout NDJSON"| RPC
    Schema -. "codegen" .-> TSClient
    Schema -. "codegen" .-> PyClient
    Profiles -. "embedded" .-> TSAgents
    Profiles -. "embedded" .-> PyAgents
```

### Target Footprint (Greenfield vs. Old Rewrite)

| Area | Old Rewrite (`ad0587d`) | Greenfield Target | Why So Much Smaller |
| --- | ---: | ---: | --- |
| `crates/cadre-helper` | 3,312 | **0** | Deleted; AppContainer is in-process, loopback relay removed |
| `crates/cadre-node` + `crates/cadre-python` | 9,106 | **0** | Deleted; replaced by 1 stdio binary |
| `crates/cadre-runtime` | 0 | ~850 | Coarse 21-method dispatcher + priority writer + 4 handle types |
| `crates/cadre-sandbox` | 10,079 | ~3,400 | 4 lean drivers, 2 net modes, 2 env policies, no presets/loopback/CAC1 |
| `crates/cadre-workspace` | 8,289 | ~2,500 | Clean git worktree + locks + CoW `SeedCache` (no 7-method CoW RPC) |
| `crates/cadre-agent` | 9,515 | ~2,200 | Generic ACP only (drops `claude.rs` + hardcoded vendor profiles) |
| `crates/cadre-graph` | 11,647 | ~3,500 | Fused `LanePool` + `RunEngine`, no `BigInt`/`ExactDecimalWire`, tiny Rust runner |
| `profiles/agents.json` + thin SDK loaders | (mixed in core) | ~400 | Single shared data manifest + tiny wrappers in Rust / TS / Python |
| `bindings/node` (prod + tests) | 10,586 | ~2,700 | ~200 LOC client, generated types, ~250 LOC graph driver, value-object configs |
| `bindings/python` (prod + tests) | 7,141 | ~2,300 | ~200 LOC asyncio client, generated types, ~250 LOC graph driver, hatchling wheel |
| **Total (prod + tests)** | **75,577** | **~17,850** | **~4.2x smaller, 1 binary, zero FFI/ABI pipelines** |

---

## 2. Protocol Specification (`cadre-runtime serve`)

### Transport, Flow Control & Lifecycle
- **Handshake:** First message on connect is `runtime.hello` returning `{ protocolVersion, binaryVersion, platform, arch, capabilities }`. Clients fail fast if `protocolVersion` mismatches.
- **Binary discovery order:** `CADRE_RUNTIME_PATH` env var -> bundled package binary (`@cadre-dev/native-<triple>` / `cadre/_bin/cadre-runtime`) -> dev workspace `target/{debug,release}/cadre-runtime(.exe)` -> `PATH`.
- **Process sharing & clean exit:** One shared `CadreClient` instance per client session (or lazy process-wide singleton shared by `Sandbox`, `Workspace`, `Agent`, `Graph`). Node calls `child.unref()` when idle (ref'd while requests/handles are active) and registers shutdown cleanup so short CLI scripts exit without hanging.
- **Active `stderr` draining (no pipe deadlock):** `stderr` is reserved for tracing/diagnostics (default `RUST_LOG=warn`). Clients actively drain `stderr` into a bounded 32 KiB ring buffer (never leaving an unread pipe) and attach the trailing diagnostics to the error if `cadre-runtime` exits unexpectedly.
- **Priority-separated channels (deadlock-free):** `cadre-runtime` uses two outbound queues feeding the single stdout writer task:
  1. **High-priority control queue** (`ok`, `err`, handle-scoped `graph` wakeup actions): never blocked by noisy child processes.
  2. **Bounded per-stream data queues** (`child` stdout/stderr chunks, `agent` events): each stream has its own bounded buffer (32 chunks) with explicit per-chunk cap (`<= 32 KiB` raw / `<= 44 KiB` base64), keeping every streaming JSON line safely below 64 KiB and preventing head-of-line deadlocks.
- **Large payload safety:** Python `asyncio.create_subprocess_exec` configures `limit = 16 * 1024 * 1024` (16 MiB) for large `sandbox.exec` outputs or checkpoint payloads, while `sandbox.exec` enforces a configurable `maxOutputBytes` cap (default 8 MiB).
- **Parent-death teardown:** On `stdin` EOF (normal close or host crash), `cadre-runtime` cancels all in-flight tokens, terminates every active `ConfinedChild` (killing its OS process group / Job Object tree), cleans up scratch dirs and Windows AppContainer profiles, and exits.
- **Handle cleanup:** Terminal handles (`graphRun` on `done: true`, `child` after `child.wait` resolves) auto-evict on the server. Long-lived handles (`workspaceLease`, `lanePool`) expose `await dispose()` (`Symbol.asyncDispose` / `async with`) backed by a `FinalizationRegistry` / `weakref.finalize` safety net.

### Wire Envelopes (Request-Scoped vs. Handle-Scoped Events)

Client -> Server:
```json
{"id": 1, "method": "runtime.hello", "params": {"clientVersion": "0.1.0"}}
{"id": 2, "method": "sandbox.exec", "params": {"sandbox": {"mode": "auto", "scratchBaseDir": "/tmp/cadre", "fsPolicy": {...}, "env": {"mode": "inherit", "remove": [], "set": {}}}, "command": "git", "args": ["status"], "cwd": "/repo", "network": "none"}}
{"id": 3, "method": "runtime.cancel", "params": {"targetId": 2, "reason": "aborted"}}
{"id": 4, "method": "runtime.dispose", "params": {"handleId": "ls_1"}}
```

Server -> Client:
```json
{"kind": "ok", "id": 1, "result": {"protocolVersion": 1, "binaryVersion": "0.1.0", "platform": "macos", "arch": "aarch64", "capabilities": {...}}}
{"kind": "err", "id": 2, "error": {"domain": "sandbox", "code": "TIMEOUT", "message": "...", "details": {}}}
{"kind": "event", "id": 7, "event": {"type": "assistantText", "text": "..."}}
{"kind": "event", "handleId": "ch_1", "event": {"type": "stdout", "encoding": "base64", "data": "aGVsbG8K"}}
{"kind": "event", "handleId": "gr_2", "event": {"type": "actions", "actions": [{"type": "runTask", "executionPath": "g/step"}]}}
```

- **Request-scoped events (`"id"`):** Used only by single-call streams (`agent.run`) strictly *before* the terminal `"ok"`/`"err"` for that `id`.
- **Handle-scoped events (`"handleId"`):** Used by multi-call live handles (`ch_*` stdout/stderr chunks + EOF, `gr_*` pushed wakeup actions from shared `LanePool` handoffs or Rust retry-backoff timers), dispatched to the registered handle listener until the handle closes or evicts.

### Complete Coarse Handle & Method Surface (4 Handles, 21 Methods)

| Domain | Live Handles | Methods | Notes |
| --- | --- | --- | --- |
| **Runtime** | (none) | `runtime.hello`, `runtime.cancel`, `runtime.dispose` | `runtime.cancel` cancels any in-flight request `id` (`sandbox.exec`, `agent.run`, `workspace.checkout`, `lanePool.acquire`) or live `childId` / `graphRunId` |
| **Sandbox** | `ch_*` (`ConfinedChild`) | `sandbox.verify`, `sandbox.exec`, `sandbox.spawn`, `child.stdin`, `child.wait` | `SandboxConfig` passed by value (no `sb_*` handle). Each `ConfinedChild` owns its OS process group / Job Object. `sandbox.spawn` returns `{ childId }` and streams `stdout`/`stderr` via handle-scoped events on `childId`; `child.stdin` supports `{ data?, eof?: true }`. |
| **Workspace** | `ls_*` (`WorkspaceLease`) | `workspace.checkout`, `workspace.commit`, `workspace.release`, `workspace.prune` | `WorkspaceConfig` passed by value. CoW `SeedCache` (APFS/reflink/copy), lockfile hashing, sanitization, and cross-process file locks are internal to `cadre-workspace`. |
| **Agent** | (none; scoped to request `id`) | `agent.run` | Generic ACP only. Takes `sandbox` config + `acpLaunch` (`command`, `args`, `env`, `toolPolicy`, `mcpServers`, `logFile?`, `rateLimitKey?`) + `prompt`. Streams normalized `AgentEvent` notifications on request `id`, returns final `AgentResponse`. |
| **Graph** | `lp_*` (`LanePool`), `gr_*` (`RunEngine`) | `lanePool.create`, `lanePool.acquire`, `lanePool.release`, `lanePool.stats`, `graph.start`, `graph.step`, `graph.plan`, `graph.validateCheckpoint` | `graph.start` accepts `definition`, optional `checkpoint`, and optional `lanePoolId` (fusing `LanePool` inside `RunEngine`). Returns `{ handleId, initialStatuses, actions, done }`. Cross-run `LanePool` slot handoffs and retry-backoff timers push handle-scoped `actions` events on `handleId` (preventing cross-run deadlocks). `graph.step` returns `{ actions, done, finalCheckpoint? }`; `RunEngine` emits composite completion metadata (`selectedCase`, `childPaths`, `iterations`, `terminatedBy`) so hosts assemble non-JSON composite outputs locally without `snapshot()`, and auto-evicts when `done: true`. |

---

## 3. Core Crate Designs (From Scratch)

### Crate 1: `crates/cadre-sandbox` (~3,400 LOC)
- **Public types (flat, serde + `JsonSchema`):**
  - `SandboxConfig`: `mode: Auto | Disabled | Docker(DockerConfig)`, `fs_policy: FsPolicy`, `env: EnvPolicy`, `scratch_base_dir: PathBuf`, `extra_read_roots: Vec<PathBuf>`, `extra_path: Vec<PathBuf>`.
  - `FsPolicy`: `read_roots`, `write_roots`, `deny_write_roots` (canonicalized, symlink-escape checked, shared path helpers exported for `cadre-workspace`).
  - **OS runtime roots vs. zero hardcoding:** OS system library/device roots required to start any executable (`/usr`, `/lib`, `/System/Library`, `/dev/null`, `C:\Windows\System32`) are read-only driver internals. User toolchains, home directories, and environment variable allowlists/denylists are never hardcoded.
  - `NetworkMode`: `Online` (default) | `None`. (Domain-allowlisted HTTP CONNECT proxy deferred to a future add-on.)
  - `EnvPolicy`:
    - `Inherit { remove: Vec<String>, set: BTreeMap<String, String> }` (default; zero hardcoded stripping, no `strip_vscode_env`)
    - `Clean { pass_through: Vec<String>, set: BTreeMap<String, String> }` (opt-in strict mode; zero hardcoded allowlist)
  - `InvocationScratch`: generic `home`, `tmp`, `cache`, `config`, `data` only (`HOME`, `TMPDIR`, `XDG_*`), `0o700` dirs, `0o600` seeded `scratch_files`, RAII cleanup with permission restoration.
- **4 lean drivers (all in-process, zero `cadre-helper`):**
  1. **Linux (`bwrap`):** `--unshare-pid --unshare-ipc --unshare-uts --unshare-cgroup --die-with-parent` + `--unshare-net` only when `NetworkMode::None`. Read-only OS/system binds, read-write `write_roots` + scratch, tmpfs overlays on `deny_write_roots`.
  2. **macOS (`seatbelt`):** `sandbox-exec` with deny-default FS profile, explicit read/write rules + OS runtime reads, `(allow network*)` or `(deny network*)`.
  3. **Windows (`appcontainer`):** Direct Win32 `CreateAppContainerProfile` (deterministic prefix `cadre-ac-<pid>-<uuid>`), NTFS ACE scoping on `write_roots`/scratch, `CreateProcessW` with `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`, and `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Includes startup/prune sweep for orphaned `cadre-ac-*` profiles from hard crashes.
  4. **Docker (`docker`):** `--network bridge` (`Online`) / `--network none` (`None`), bind mounts for `fs_policy`, scratch volume.
- **Process management:** `ConfinedChild` owns the OS child, process group / Job Object (guaranteeing descendant-tree termination on cancel/drop), scratch guard, and bounded post-exit pipe drain. `Sandbox::verify()` runs write-allowed (scratch) and write-denied (outside writable roots) probes via `/bin/sh` (Unix) / `cmd.exe` (Windows), reporting cleanly if a minimal container lacks a shell.

### Crate 2: `crates/cadre-workspace` (~2,500 LOC)
- Clean `GitWorkspace` managing isolated checkouts (`git worktree` + built-in CoW `SeedCache` configured via `WorkspaceConfig::seed`).
- CoW engine supporting APFS `clonefile` (macOS), `FICLONE`/reflink (Linux), and safe copy fallback (Windows), with lockfile hashing, symlink/setuid sanitization, and permission restoration (`make_tree_removable`) kept internal to `cadre-workspace`.
- Cross-process `AsyncFileLock` protecting shared repo operations and seed promotion.
- Simple lifecycle: `checkout(config, req) -> WorkspaceLease`, `lease.commit(opts)`, `lease.release()`, `prune(config, opts)`.
- Reuses `cadre-sandbox`'s canonical/lexical path utilities (zero duplication).

### Crate 3: `crates/cadre-agent` (~2,200 LOC)
- **Generic ACP only:** Implements the Agent Client Protocol over JSON-RPC stdio inside a `cadre-sandbox` confined child (`Sandbox::spawn`).
  - Session lifecycle: `initialize`, `session/new`, `session/prompt`, streaming updates -> normalized `AgentEvent`, cooperative `session/cancel` -> grace period -> process kill.
  - Declarative `ToolPolicy` evaluation in Rust (allow/deny/read-only rules for ACP permission requests) with zero host callbacks required.
  - Built-in optional per-key `RateLimitGate`, optional JSONL `log_file` writer (streams directly in Rust without bouncing events through the host), token usage aggregation, and transient error classification (`ErrorKind` + `retry_after_ms` returned directly on `AgentResponse` / `AgentError`).
- **Zero vendor hardcoding in core:** No `claude.rs`, no `antigravity`, no `copilot`, no `deepseek`, no Go keyring decoding, no stale hardcoded pricing tables in core `cadre-agent`.

### Crate 4: `crates/cadre-graph` (~3,500 LOC)
- **Sans-I/O `RunEngine` with fused `LanePool`:**
  - 4 primitives: `task`, `branch`, `loop`, `expand`, plus `runWhen`, `catch`, retries with backoff, timeouts, and JSON-serializable checkpoints (`GraphCheckpoint`).
  - `LanePool` uses simple `f64` (or `u64` scaled weight) critical-path priority + deterministic declaration-order tie-breaking (drops `num_bigint::BigInt` and `ExactDecimalWire`).
  - `RunEngine` shares an `Arc<Mutex<LanePool>>` directly across concurrent runs when a `lanePoolId` is passed, registering a wakeup callback so slot handoffs from another run (or standalone `lanePool.release`) immediately emit actions on the waiting run's handle.
  - Emits composite completion metadata (`selectedCase`, `childPaths`, `iterations`, `terminatedBy`) in `GraphEvent` actions so hosts assemble composite outputs from their local native `outputs` maps (preserving non-JSON host objects with zero mid-run `snapshot()` calls), and returns `finalCheckpoint` on completion.
  - `RunEngine::from_checkpoint` returns initial `node_statuses` so host mirrors are accurate on resume.
  - Includes a small optional `tokio` runner (~250 LOC) for direct Rust consumers (replaces the old 2,498-line `tokio_driver.rs`).

### Shared Data-Driven Agent Profiles (`profiles/agents.json` + Thin SDK Submodules, ~400 LOC)
- **Single source of truth:** Static ACP profile definitions (`claude_acp`, `copilot_acp`, `deepseek_acp`, `antigravity_acp`) live once in `profiles/agents.json` (command, args, default env/read-root templates, e.g., Claude via its ACP adapter package).
- **Thin language entrypoints:**
  - Rust: `crates/cadre-agent-profiles` (embeds `profiles/agents.json` via `include_str!`).
  - Node: `@cadre-dev/agents` (or `@cadre-dev/cadre/agents` subpath) importing the same JSON manifest.
  - Python: `cadre.agents` submodule importing the packaged JSON manifest.
- Adding or updating an agent profile requires editing one JSON file with zero `cadre-runtime` changes.

---

## 4. Phased Implementation Plan

### Phase 1: Workspace Scaffold & Core `cadre-sandbox`
1. Initialize a clean Cargo workspace (`crates/cadre-sandbox`, `crates/cadre-workspace`, `crates/cadre-agent`, `crates/cadre-graph`, `crates/cadre-agent-profiles`, `crates/cadre-runtime`) with shared workspace deps and strict clippy lints.
2. Implement `cadre-sandbox`:
   - `FsPolicy` (with driver-internal OS runtime read roots), `NetworkMode::{Online, None}`, `EnvPolicy::{Inherit, Clean}`, `InvocationScratch` (generic `HOME`/`TMPDIR`/`XDG_*`).
   - `ConfinedChild` with OS process-group / Job Object tree termination and bounded post-exit pipe drain.
   - 4 drivers: `bwrap` (Linux), `seatbelt` (macOS), in-process `appcontainer` + Job Object + orphan profile sweep (Windows), `docker` (cross-platform).
   - `Sandbox::verify()` using native shell probes.
   - Unit + real OS confinement test suite (`CADRE_REQUIRE_CONFINEMENT=1`).

### Phase 2: `cadre-workspace` (with CoW), Generic ACP `cadre-agent`, and Fused `cadre-graph`
1. **Implement `cadre-workspace`:** `GitWorkspace`, `WorkspaceLease`, `AsyncFileLock`, `git worktree` checkout/commit/release/prune, and full CoW `SeedCache` (APFS `clonefile` / Linux `reflink` / Windows fallback, lockfile hashing, sanitization) reusing `cadre-sandbox` path utils.
2. **Implement `cadre-agent`:** Generic ACP stdio protocol client over `Sandbox::spawn`, `AgentRunner`, declarative `ToolPolicy`, `RateLimitGate`, optional direct-to-disk JSONL log sink, token usage + transient error classification. Test with a deterministic fake ACP agent binary.
3. **Implement `cadre-graph`:** Sans-I/O `RunEngine` with fused `LanePool` + cross-run slot wakeup callbacks, `dag::plan_dag`, `checkpoint` validation/invalidation, composite completion metadata emission, initial resume status map, and a lean Rust `tokio` driver helper.
4. **Add `profiles/agents.json` + `crates/cadre-agent-profiles`:** Shared declarative ACP profile manifest (Claude ACP package, Copilot, DeepSeek, Antigravity).

### Phase 3: `cadre-runtime` Binary & Schema Codegen
1. **Build `crates/cadre-runtime`:**
   - CLI: `cadre-runtime serve` (default), `cadre-runtime schema`, `cadre-runtime --version`.
   - `runtime.hello` version handshake + protocol version constant.
   - Priority-separated writer task (control channel vs bounded per-stream data channels, `<= 32 KiB` chunk framing), emitting both request-scoped (`id`) and handle-scoped (`handleId`) events.
   - Handle table for the 4 live handle types (`child`, `workspaceLease`, `lanePool`, `graphRun`), Rust-managed backoff timers + cross-run `LanePool` wakeup dispatchers, terminal auto-eviction, and `stdin` EOF orphan teardown.
   - Thin domain dispatchers directly deserializing flat core Rust structs (zero shadow DTOs).
2. **Add `scripts/gen-protocol-types.mjs`:**
   - Consumes `cadre-runtime schema` (flat wire schema subset: structs, string enums, tagged unions, primitives, maps, arrays) and emits `bindings/node/src/generated/protocol.ts` and `bindings/python/src/cadre/_protocol.py`, with `--check` enforced in CI.
3. **Add `crates/cadre-runtime/tests/rpc_e2e.rs`:**
   - End-to-end stdio pipe tests covering handshake, confined `exec`/`spawn` (`handleId` streaming), backpressure (`runtime.cancel` completes promptly while a child floods stdout), parent-EOF orphan cleanup, workspace checkout/CoW seed/commit/release, fake-ACP agent streaming, and **two concurrent `RunEngine` runs sharing one `LanePool`** (verifying cross-run slot wakeup without deadlock) + checkpoint resume.

### Phase 4: Thin Node.js SDK (`bindings/node/`)
1. **Core transport (`@cadre-dev/cadre`):**
   - `resolveRuntimeBinary()` (`CADRE_RUNTIME_PATH` -> `@cadre-dev/native-<os>-<arch>` -> dev `target/` -> `PATH`).
   - ~200-line `CadreClient` (request + handle-scoped NDJSON multiplexer, `runtime.hello`, active 32 KiB `stderr` ring buffer, `AbortSignal` -> `runtime.cancel`, `unref()` when idle, `Symbol.asyncDispose`, `FinalizationRegistry` leak guard).
2. **Thin domain wrappers:**
   - Value-object `Sandbox` (with immutable `.derive()` returning a new config object, zero RPC), `Workspace`, `AgentRunner` (streaming `AsyncIterable<AgentEvent>` + `.result`), `LanePool`.
   - ~250-line `Scheduler` driving `graph.start` / `graph.step` via a serialized async queue + handle-scoped wakeup listener, mirroring `statuses` locally (seeded from `initialStatuses` + updated from `GraphEvent`s), assembling non-JSON composite outputs locally, and draining queued `setMetadata` steps inside `flushCheckpoint()`.
3. **Separate agent profiles (`@cadre-dev/agents` or `@cadre-dev/cadre/agents`):**
   - Thin loader over `profiles/agents.json` (`claudeAcp`, `copilotAcp`, `deepseekAcp`, `antigravityAcp`).
4. **Tests:** Unit + integration tests across sandbox, workspace (including CoW seeding), fake-ACP agent, shared-`LanePool` concurrent graphs, checkpoints, and cancellation.

### Phase 5: Thin Python SDK (`bindings/python/`)
1. **Core transport (`cadre._client`):**
   - `resolve_runtime_binary()` (`CADRE_RUNTIME_PATH` -> `cadre/_bin/cadre-runtime(.exe)` -> dev `target/` -> `PATH`).
   - ~200-line `AsyncCadreClient` (`asyncio.create_subprocess_exec` with `limit=16*1024*1024`, active 32 KiB `stderr` drain task, request + handle-scoped multiplexer, `runtime.hello`, `asyncio.CancelledError` -> `runtime.cancel`, `async with` / `aclose()`, `weakref.finalize` guard).
2. **Thin domain wrappers (`cadre.sandbox`, `cadre.workspace`, `cadre.agent`, `cadre.graph`):**
   - Value-object `Sandbox` (with `.derive()`), `Workspace`, `AgentRunner` (`async for event in ...`), `LanePool`.
   - ~250-line `Scheduler` driving `graph.start` / `graph.step` via an async queue + handle-scoped wakeup listener, with local `statuses` mirror seeded from `initial_statuses` and synchronous `ctx.output()` / `ctx.status()` / `ctx.error()` / `ctx.get_metadata()`.
3. **Separate agent profiles (`cadre.agents`):**
   - Thin loader over packaged `profiles/agents.json` (`claude_acp`, `copilot_acp`, `deepseek_acp`, `antigravity_acp`).
4. **Pure-Python binary wheel packaging:**
   - `pyproject.toml` using `hatchling` + a small `scripts/build-wheel.py` script that stages `cadre-runtime(.exe)` into `src/cadre/_bin/` and tags the wheel `py3-none-<platform>` (zero PyO3, zero `maturin`).

### Phase 6: Unified CI, Release Pipeline & Verification
1. **Single-binary CI & publish workflows:**
   - 1 `build-runtime` matrix builds `cadre-runtime(.exe)` for all target triples (`darwin-arm64`, `darwin-x64`, `linux-x64`, `linux-arm64`, `win32-x64`).
   - CI runs `gen-protocol-types.mjs --check`, Rust tests, Node tests, and Python `pytest` against that single binary.
   - Publish packages the exact same binary artifacts into `@cadre-dev/native-<triple>` (npm), `py3-none-<platform>` wheels (PyPI), and crates.io (`cadre-sandbox`, `cadre-workspace`, `cadre-agent`, `cadre-graph`, `cadre-agent-profiles`, `cadre-runtime`).
2. **Verification Matrix:**

| Check | Command | Pass Criteria |
| --- | --- | --- |
| Rust fmt, clippy & tests | `cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && CADRE_REQUIRE_CONFINEMENT=1 cargo test --workspace` | Zero warnings; all OS confinement, workspace + CoW, fake-ACP agent, fused graph, and `cadre-runtime` E2E tests pass |
| Protocol edge cases | `cargo test -p cadre-runtime --test rpc_e2e` | `runtime.cancel` completes promptly under stdout flood; two concurrent runs sharing one `LanePool` wake cleanly; stdin EOF kills all confined descendants |
| Schema parity check | `node scripts/gen-protocol-types.mjs --check` | Generated TS and Python protocol types match `cadre-runtime schema` |
| Node build, typecheck & tests | `npm run build && npm run typecheck && CADRE_REQUIRE_CONFINEMENT=1 npm test` | Sandbox, workspace + CoW, ACP agent, agents profiles, and graph suites pass |
| Python tests | `CADRE_REQUIRE_CONFINEMENT=1 pytest bindings/python/tests -v` | Full parity across sandbox, workspace + CoW, ACP agent, `cadre.agents`, and graph suites |
| Linux Docker E2E | `CADRE_E2E_DOCKER=1 cargo test -p cadre-sandbox --test docker_e2e` | Docker `verify()` and `exec()` pass for `Online` and `None` |
| Out-of-tree packaging check | Stage `@cadre-dev/native-<triple>` + build `py3-none-*` wheel; run confined `exec` + graph run from a clean temp dir | Single binary resolves cleanly outside the repo tree and CLI exits without hanging |
