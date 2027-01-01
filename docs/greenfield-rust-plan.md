# Cadre: greenfield Rust runtime and SDK implementation plan

**Status:** Design proposal for review. Implementation is paused.  
**Replaces if adopted:** [Pattern 1 implementation plan](./pattern-1-implementation-plan.md)  
**Optional reference, not a baseline:** [paused prototype at c5829a8098](https://github.com/jafreck/CADRE/tree/c5829a8098f2afd6d481f934a97573f10d8ad587)  
**First integration consumer:** `jafreck/cadre-factory` at [6dc39c0](https://github.com/jafreck/cadre-factory/tree/6dc39c0)

### Review summary

The first decision is whether Rust can own scheduling and recovery without turning the Python and Node bindings into two more workflow engines. Prove that with two callbacks and one shared slot. Defer the provider catalog, crate split, and platform expansion until that experiment succeeds.

| Decision | Recommendation | What would change it |
| --- | --- | --- |
| Where should workflow behavior live? | One deterministic Rust core. SDKs execute closures and persist snapshots. | If either SDK has to interpret a loop, retry, or checkpoint, revise the callback contract before adding features. |
| What can survive a restart? | Portable values and explicit artifact references. Native objects are session-local. | Add another encoding only for a demonstrated durable use case with cross-language fixtures. |
| What should survive the prototype? | Behaviors, not APIs. Extract useful test scenarios or small components only when simpler than replacement. | Require independent evidence of correctness and lower maintenance cost before retaining a subsystem. |

The [implementation sequence](#8-implementation-sequence-and-acceptance-gates) defines when to proceed. The [prototype appendix](#appendix-optional-evidence-from-the-prototype) is optional. The last two commits add test evidence and lockfile metadata, not new production behavior.

## 1. Outcome and scope

Cadre lets an application run ordinary code, confined commands, and coding agents in the same bounded workflow. The application decides what work to do. Cadre decides when it can run, how to stop it, and which completed work can be reused after a crash.

**Start from an empty design. The entire paused rewrite is disposable.** No crate, dependency, wire format, SDK, test, or build pipeline on the branch is a prerequisite. The plan must work if none of that code is imported. A clean implementation is preferable to a compatibility layer, but rewriting a small, correct component just to make it new is not a goal.

Ship one Rust runtime executable per supported platform, usable from both Node.js and Python without a language-specific native extension. A workflow expressed in either SDK must have the same scheduling, recovery, and cancellation behavior. Rust callers should be able to drive the same core in process without a server.

**First demonstration:** a host callback produces a value, a dependent callback consumes it, and two competing runs share a single slot. Run this through the same Rust executable from Node and Python, then interrupt and resume it. This proves the hardest boundary without requiring an agent, Git, confinement drivers, or a provider account.

### How to decide what survives

Define the smallest interface and a failing behavior test for the next milestone **before** evaluating prototype code. Compare reuse, extraction, a standard library or established dependency, and a fresh implementation against that same test. Count the dependencies, special cases, duplicated state, ongoing maintenance, and platform verification each option requires, not the lines already written.

| Choice | When to use it | Example |
| --- | --- | --- |
| Reuse unchanged | It fits the new contract directly and passes the independent behavior tests. | An OS-specific child-reaping routine that already provides the required lifetime guarantee. |
| Extract | A small part is useful without bringing its surrounding architecture. | Git integrity checks without a cache subsystem, or ACP message decoding without the runner. |
| Replace | Keeping it would require adapters, parallel models, weaker guarantees, or more moving parts than starting fresh. | A new invocation loop rather than wrapping a runner that cannot cancel while its event queue is full. |
| Omit | No release scenario requires it. | A standalone profile package, copy-on-write caching, or built-in log storage without a demonstrated need. |

Do not maintain old and new paths side by side for parity. Preserve useful failure cases as black-box tests, not assertions about old internals. Make this choice locally as each capability is built; a porting inventory or a second full prototype is not a milestone.

### Proposed design and non-negotiable behavior

The requirements are observable: consistent scheduling across languages, bounded work and resource use, explicit confinement, recoverable progress, and accountable agent launches. The mechanisms below are proposed ways to achieve them. Names, package boundaries, examples, and wire shapes are not compatibility commitments. Prefer a simpler mechanism when it passes the same acceptance gates.

- One `cadre-runtime serve` subprocess per explicit client session. Multiple workflows can share a session and scheduler. No implicit process-wide singleton, daemon, N-API, PyO3, or auxiliary runtime executable.
- Rust owns graph semantics. Hosts own user functions, native objects, and persistence adapters. A binding must not parse execution paths to decide what a node means.
- Ephemeral and durable execution are different contracts. Durability is opt-in, explicit, and enforced.
- A scheduler owns its runs and lanes. No shared mutable lane pool inside individual engines, wakeup callbacks across locks, or second scheduling implementation.
- Isolation defaults to a clean environment and no network. Applications authorize capabilities explicitly.
- Start with ACP (Agent Client Protocol) for the first agent integration. Advertise only providers whose required behavior has been demonstrated.
- No legacy API compatibility promise, line-count target, fixed RPC method count, or requirement to ship all providers at once.

## 2. Architecture and ownership

```text
Node.js session                       Python session
  DSL, closures, stores, observers      DSL, closures, stores, observers
             |                                      |
       framed NDJSON                          framed NDJSON
             |                                      |
     cadre-runtime process                  cadre-runtime process
             |
             +-- transport, session resources, clocks, I/O, teardown
             +-- scheduler -> state per run
             +-- execution -> confined child -> optional ACP session
             +-- workspace -> Git checkout and lifetime
```

Each column is independent. Sharing a binary artifact does not imply sharing capacity across processes. Factory runs its competing jobs on one scheduler in one session. Cross-process admission control remains an application responsibility.

Start with **one Cargo package, a library target, and a thin binary**. The first slice needs only graph state, scheduling, and a transport loop. Add execution and workspace modules when a workflow uses them. The rows below are responsibilities, not mandatory crates, traits, services, or separate release units.

| Responsibility | Owns | Must not own |
| --- | --- | --- |
| Workflow core | Definition validation, transitions, scope, scheduling, retries, checkpoint validation and invalidation | Async I/O, wall-clock reads, processes, SQL, language callbacks |
| Runtime | Protocol, session resources, event loop, timers, asynchronous I/O | A second copy of scheduling or checkpoint rules |
| Process execution | Effective policy, scratch, confinement, streaming, termination and reaping | Vendor authentication, application-specific environment lists |
| Workspace | Checkout integrity, exclusion, commit, release, pruning | Workflow progress, retry policy, publication |
| Agent invocation | Protocol negotiation, permission responses, events, cancellation, usage and errors | Pricing tables, budgets, hidden relaunches |
| Node and Python SDKs | Builders, callback registry, value lookup, transport, persistence calls, exception conversion | Scheduling, retry timers, scope traversal, loop reconstruction, checkpoint synthesis |

Split a crate only when a concrete consumer needs independent use, a platform dependency needs isolation, or the split enforces a boundary that modules cannot. Keep session handles, request IDs, and framing out of the workflow core. Do not duplicate domain types just for serialization, or make every internal Rust type a public wire contract.

## 3. Graph execution

### 3.1 Definition and primitives

The SDK lowers a typed definition to a serializable graph plus a local callback registry. Callback IDs identify functions within that definition, not addresses or serialized closures. Stable node IDs identify work; display names are not identity. Reject duplicate siblings, invalid references, cycles, impossible slot requests, invalid weights, and unbounded loops before dispatching affected work. Apply the same checks to dynamically inserted subgraphs.

| Primitive | Contract |
| --- | --- |
| `task` | Invoke a host callback under a lane grant. A command or agent task is a normal task with an SDK helper. |
| `branch` | Evaluate one selector, record its chosen case or explicit skip, execute only that case, then join. An unknown case is an error. |
| `expand` | Discover a manifest once, build children with stable keys, and join them. Durable runs persist the manifest before starting children. Rebuilding from it must be deterministic. |
| `loop` | Execute a bounded body, evaluate convergence, and optionally run a recovery subgraph after a failed iteration. Never schedule a repair if no verification attempt remains. |

`chain`, `forEach`/`for_each`, and `agentTask`/`agent_task` lower to these primitives. Composite nodes never hold a lane while waiting for children. Selectors and builders are control functions, not a way to run unbounded work outside lane accounting. Put expensive or effectful discovery in a scheduled task.

Support fail-fast and continue-and-aggregate scopes. A failed dependency skips ordinary downstream work. Explicit all-settled and any-failed observers can inspect results without clearing failures. A successful `catch` can recover its owner; a failed recovery retains both original and recovery causes. External cancellation stops new normal and recovery work. SDK resource cleanup must not depend on a graph cleanup node being scheduled.

### 3.2 One scheduler, deterministic transitions

Use a single owner for each scheduler's lane capacities, ready queue, active grants, runs, and pending deadlines. Per-run state describes one graph. The runtime serializes inputs to the scheduler; it never waits for a host callback, storage write, or subprocess while processing a transition.

```text
input + explicit monotonic time -> Scheduler.advance -> ordered effects

inputs:   start, callback result/error, time advanced, cancel,
          persistence result, standalone acquisition/release
effects:  invoke, cancel invocation, save checkpoint, grant slot,
          notify observer, finish run, next deadline
```

The scheduler takes ready work from each run, allocates capacity, and routes completions by invocation ID. The runtime arms the next timer and feeds elapsed time back as input. Rust unit tests can replay the same inputs with a virtual clock and no sleeps.

- Named lanes have positive integer capacities. Leaf work requests one or more slots in one lane. Do not expose zero-slot work as a general escape hatch.
- Rank eligible work by descending **run priority**, descending critical-path tail, descending node weight, then stable enqueue order. Use bounded nonnegative integer weights and checked accumulation. Recompute affected metrics after dynamic expansion. Do not call into a host comparator.
- Reserve capacity for the highest-ranked waiting multi-slot request instead of continually backfilling smaller requests ahead of it. Priority affects the next grant, not running tasks. Strict priority can delay background work; document this rather than promising fairness across priorities.
- Standalone `acquire`/`release` and `runSlot` operations use the same queue as graph tasks. Return an opaque grant ID, not an editable slot count. Cancelled waiters cannot consume capacity. Release a grant exactly once.
- Distinguish logical attempts from transient infrastructure retries. Bound both. Release capacity during backoff; apply provider retry hints within configured limits. Use a new invocation ID for every attempt and ignore late completions for retired attempts.
- On timeout or cancellation, signal the active callback and its associated runtime requests. Do not reuse capacity for still-running work. Release after settlement or confirmed teardown. Host code is cooperative: arbitrary Python or JavaScript cannot be forcibly stopped by Rust. A non-cooperative callback keeps its grant until it settles or the session is torn down; do not overlap a replacement attempt.

### 3.3 Callback contract

Rust resolves references against the current scope, including prior loop iterations, and produces a task-local read view. A host invocation contains the callback ID, invocation ID, execution identity, attempt, resolved bindings, statuses, error summaries, and metadata revision. For example, omitting unrelated fields:

```json
{
  "type": "invoke",
  "invocationId": "i17",
  "callbackId": "repair",
  "executionPath": "fix/check/iter-2/repair",
  "attempt": 1,
  "bindings": {
    "verify": {"status": "failed", "error": {"code": "CHECK_FAILED"}},
    "implement": {"status": "completed", "valueRef": "v4"}
  }
}
```

`ctx.output`, `ctx.status`, `ctx.error`, and metadata reads are synchronous lookups against that view. It is a snapshot at dispatch, not a live view of racing siblings. Distinguish absent output from a completed JSON `null`. The host stores values by reference ID. Rust supplies any composite structure as ordinary maps/lists of value references; the SDK resolves it generically, without knowing whether it came from a loop, branch, or expansion.

For dynamic children the host returns definitions and registers their callbacks. On resume, rebuild registrations from recorded decisions and manifests before dispatch. Validate the rebuilt structure. Never rerun an effectful discovery callback merely to recover a function reference.

**Boundary test:** given the same graph and callback results, Rust must determine the same actions using a test host that understands only function IDs, value references, and persistence requests. If the host needs to interpret `iter-2`, calculate a join, or infer whether another attempt is due, move that behavior into Rust.

## 4. Durability and recovery

### 4.1 Two modes

| | Ephemeral (default) | Durable |
| --- | --- | --- |
| Required inputs | Definition and host context | Definition, stable run key, workflow version, checkpoint store |
| Task outputs | Arbitrary native objects held by the host | Portable JSON or explicit durable artifact references |
| Recovery | None; session loss ends the run | Resume from the latest committed revision, even if the acknowledgement was lost |
| Invalid output | Native values allowed; control data still follows the wire schema | Fail the producing node before marking it complete or dispatching dependents |

Portable JSON means finite numbers, interoperable integer range, string keys, arrays, booleans, strings, and null. Reject lossy conversions, cycles, and non-finite values. Use a string or an explicitly encoded artifact for larger integers or binary data. An artifact reference contains a stable locator and content identity; the application owns storage, lifetime, and retrieval. A session handle, native object ID, or ephemeral checkout path is not a durable artifact.

### 4.2 Checkpoint contract

Rust constructs the snapshot. The application chooses storage. Start with full snapshots and one outstanding save per run; add deltas only if measured costs justify them.

Persist the schema version, workflow ID and user-supplied version, structural fingerprint, run key, monotonically increasing revision, statuses, durable outputs, metadata, decisions, expansion manifests, iteration boundaries, retry counters, and outstanding attempt identities. Do not persist closures, process handles, lane grants, monotonic clock readings, or host exception objects. Use serializable error summaries and explicit restart rules for pending delays.

The fingerprint covers stable definition structure and execution policies. It cannot detect changes inside a closure; the workflow author must bump the workflow version when behavior or output meaning changes.

```text
store.load(runKey) -> snapshot | absent
store.save(runKey, expectedRevision, snapshot) -> committedRevision | conflict | error
```

1. Rust emits `saveCheckpoint(revision, expectedRevision, snapshot)` for a durable boundary. The SDK calls the store asynchronously.
2. The store atomically compares the previous revision and writes the new snapshot. A replay of an identical already-committed revision is safe; a competing write is a conflict.
3. The SDK acknowledges success only after commit. Rust can then release dependent work waiting on that boundary. Independent running callbacks may finish while the save is pending.
4. `setMetadata` updates the caller's view and queues an ordered mutation. `await flushCheckpoint()` waits for a committed revision containing all preceding mutations by that caller, even inside an unfinished task. Never wait for that task to return before processing its flush.
5. A failed save rejects waiting flushes, stops new dispatch, drains or cancels active work, and surfaces a persistence error. Do not report successful completion until the terminal checkpoint is acknowledged.

Persist scheduling decisions before dependent side effects, completed results before their consumers run, and attempt identity before dispatching an effectful durable task. Coalesce compatible boundaries without skipping an explicit flush. Reload after a lost acknowledgement rather than assuming the write failed.

### 4.3 Restart, invalidation, and external effects

- Validate schema, workflow version, fingerprint, and dynamic structure before executing anything. Reject mismatches with actionable errors. Never silently start fresh.
- Restore committed results, metadata, decisions, and retry budgets. Reconstruct readiness and grants rather than restoring running processes. Mark interrupted attempts as uncertain. Retry only when declared replay-safe or after an application reconciliation decision; otherwise stop with the affected execution identity.
- Give an effect a stable operation key across restarts and a distinct attempt ID per launch. External effects are **not exactly once**. Publishing a PR, committing changes, or charging a provider requires application-level reconciliation or idempotency.
- Expose Rust-owned validation and invalidation by exact execution path or subtree. Remove affected descendants, dependent results, and stale composite decisions; preserve unrelated completed work. Commit the invalidated snapshot as a new revision before resuming. Make full reset a separate explicit operation.
- A resumed branch checkout must still match the expected repository, branch, and recorded base. Factory reconciles the live head with its persisted last-good commit before resuming. A missing checkout is not permission to reuse its verification results.

## 5. Runtime protocol and lifecycle

### 5.1 Session and wire format

Use a versioned Cadre protocol over UTF-8 newline-delimited JSON on stdin/stdout. It is not JSON-RPC 2.0. Reserve stderr for diagnostics. `cadre-runtime schema` emits the protocol schema; `--version` reports the build. The first request is `runtime.hello`, negotiating protocol version, capabilities, and limits. Reject incompatible versions before creating resources.

```json
{"kind":"request","id":"r1","method":"runtime.hello","params":{"protocolVersion":1}}
{"kind":"ok","id":"r1","result":{"protocolVersion":1,"capabilities":[]}}
{"kind":"event","handleId":"g1","seq":1,"event":{"type":"invoke","invocationId":"i1","callbackId":"build"}}
{"kind":"err","id":"r2","error":{"domain":"graph","code":"VERSION_MISMATCH","message":"Workflow version changed"}}
```

Request IDs are unique within a session. Each accepted request has one terminal response. A stream is scoped to either a request or a handle and has monotonically increasing sequence numbers. Errors have stable domain and code, a readable message, and optional structured details. SDKs preserve the original local exception as a cause where available.

Start with `hello`, `close`, `cancel`, `graph.start`, and `graph.respond` on one session-owned scheduler. Add operations from this candidate surface only as their consumers appear. A library function does not automatically need an RPC.

| Domain | Candidate operations |
| --- | --- |
| Runtime | `runtime.hello`, `runtime.cancel`, `runtime.dispose`, `runtime.close` |
| Sandbox | `sandbox.verify`, `sandbox.exec`, `sandbox.spawn`, `child.stdin`, `child.wait` |
| Workspace | `workspace.checkout`, `workspace.commit`, `workspace.release`, `workspace.prune` |
| Agent | `agent.run` takes an authorized launch, prompt, and stream preference. Deliver ordered events followed by one terminal outcome. |
| Scheduling | `scheduler.create`, `scheduler.acquire`, `scheduler.release`, `scheduler.stats` |
| Graph | `graph.start`, `graph.respond`, `graph.plan`, `graph.validateCheckpoint`, `graph.invalidateCheckpoint` |

Only children, workspace leases, schedulers, and graph runs need resource handles. Configuration is immutable data passed by value. Grant and invocation IDs are scoped to their owner.

`graph.start` returns the run handle before any event for it. **All** subsequent actions, including initial dispatch, timer wakeups, and cross-run grants, use one ordered event stream. `graph.respond` supplies results, errors, metadata mutations, flushes, or persistence acknowledgements; its response confirms acceptance, not a second batch of graph actions. The run emits exactly one terminal event. This avoids merging pushed actions with competing `step` return values.

### 5.2 Ordering, pressure, and limits

- The writer preserves per-stream order. A creation response precedes handle events. The SDK installs routing while processing that response, before resolving user code. Terminal results cannot overtake preceding data, including child stdout/stderr EOF. Different streams may interleave.
- Start with a **64 KiB maximum encoded frame**, including the newline, and **32 KiB raw binary chunks** encoded as base64. Enforce actual serialized length, not character count. Use bounded, identified chunks for larger logical values, including definitions, events, and checkpoints. Negotiate a separate maximum reassembled payload and total in-flight byte budget; reject oversized values explicitly before unbounded allocation.
- Stream `exec` output using the same machinery as `spawn`; assemble bounded stdout and stderr in the SDK and return truncation flags. Preserve independent per-stream capture limits. Do not put two 8 MiB outputs into one JSON line.
- Bound both runtime and SDK queues by bytes, not just item count. Use per-stream credit for bulk data and fair writing across streams. A slow consumer must not block the SDK reader, unrelated streams, or incoming cancellation. An abandoned stream must be explicitly drained or cancelled. Allow result-only agent calls without an event subscriber.
- Reserve capacity for control traffic. Priority cannot bypass an already blocked OS pipe. Keep input processing and teardown independent of stdout progress. If the peer stops reading completely, enforce a bounded stall timeout and close the session rather than promising delivery. Drain stderr continuously into a bounded diagnostic tail.
- Make cancellation idempotent. A cancel response acknowledges receipt; the target's terminal event confirms settlement. Completion and cancellation have a single winner. Reject stale responses, duplicate grants, and unknown handles without starting work.

### 5.3 Resource lifetime

Support `await using`/`close()` in Node and `async with`/`aclose()` in Python. Explicit close stops admission, cancels pending work, terminates and reaps children, releases grants and temporary leases, preserves resumable branches, and closes the transport. Finalizers may warn about leaks; correctness must not depend on them.

On stdin EOF perform the same bounded teardown without waiting for host acknowledgements. On unexpected runtime exit reject all pending operations, invalidate handles, and attach bounded diagnostics. Do not transparently restart or replay requests. Recovery starts in a new session from durable state. Test parent death separately from runtime death; use OS lifetime mechanisms where available and document any platform-specific cleanup limits.

## 6. Sandbox, workspace, and agents

### Sandbox

Start with one operation: run an authorized command in an isolated working directory, capture bounded output, and reap the process tree. Default to native confinement, a clean environment, and no network for in-process Rust calls and both SDKs. Missing required confinement is an error, never an implicit switch to disabled mode.

Prove one platform first. Evaluate bubblewrap on Linux, Seatbelt on macOS, and AppContainer with Job Objects on Windows against the same confinement tests. No driver is accepted because it already exists. Provide private home and temporary directories, canonical path checks, protected write roots, a total deadline, bounded pipe draining, and process-tree teardown. OS runtime paths belong in drivers; toolchains and provider credentials are explicit inputs. Defer Docker, unconfined execution, and separate inactivity or progress deadlines unless a supported use case requires them.

Make the effective policy visible. Per-invocation overrides may narrow an application-authorized policy, not silently widen it. Workspace setup, agent execution, and verification may need different grants. Verification runs offline. `verify()` reports actual enforcement and missing capabilities, including missing container probe tools.

Use one policy resolution path for commands and agents. Resolve omitted settings against the authorized policy before spawning. Reject out-of-policy roots and network requests. Test direct construction, deserialized requests, and any launch templates against the same restrictive policy. ACP permission decisions supplement OS confinement; they cannot replace it.

### Workspace

Start with a persistent branch checkout for resumable edits. Use Git's own operations for checkout and commit, with exclusive ownership while a session is active. Add private single-commit repositories when supporting isolated scans. Do not introduce a third checkout mode, a bespoke lock protocol, or a copy-on-write cache merely for feature parity.

Define release, cancellation, EOF, and pruning behavior for each supported mode. Explicit release reports cleanup errors. Preserve branch worktrees unless removal was requested. Validate Git metadata before commit or removal. Pruning must respect active leases across runtime processes. Test interrupted checkout and concurrent processes using the same repository. Consider caching only after measuring setup cost on representative runs.

### Agent integration: one authorized invocation

Start with a function that takes a confined process, a prompt, a cancellation signal, and an optional event consumer. Return one outcome with launch state, stop reason, reported usage and cost when available, and structured errors. Use an established ACP client if it can operate on the confined streams and satisfy the tests below. Otherwise implement just the required protocol subset in Rust. There is no requirement for an `AgentRunner` object, a `cadre-agent` crate, or its current dependency graph.

Each call launches **at most one** agent process. Only the scheduler or direct caller can authorize another attempt. Correlate the graph attempt, request, events, and terminal outcome with the invocation ID. If direct calls and graph tasks share a provider quota, track cooldown deadlines once per session and key, outside the individual protocol exchange. Use the same invocation path with or without an event subscriber. Leave log storage to the application unless a concrete requirement justifies a built-in sink.

#### Acceptance cases for any implementation

| Behavior | Acceptance case |
| --- | --- |
| Capability negotiation | Check protocol and required capabilities before starting work. A peer with an incompatible version receives no `session/new`. A model hint is not confirmation of the model used. |
| Permissions | An explicit denial wins over a matching allow rule. Read-only work cannot authorize a mutating tool. An unsupported peer request receives a protocol error without interrupting the next valid exchange. |
| Cancellation | Run both a cooperative peer and a peer that ignores cancellation. Repeat with a full event queue. Enforce a grace period, verify child and descendant exit, then grant the slot to the next waiter. A timely error response alone does not prove cleanup. |
| Usage | Independent deltas of 100 and 50 input tokens yield 150. A streamed cumulative count of 100 followed by a final total of 150 also yields 150. A repeated final total changes nothing. Interpret the source's documented semantics, not the relative sizes of samples. Unknown usage is not zero. Pricing and estimates belong to Factory. |
| Settlement | Reserve before the call, release unlaunched reservations, and settle launched attempts once. Reconcile unknown outcomes after transport loss before retrying. |
| Observability | Omit sensitive payloads from diagnostics by default. A failed observer must not erase usage or relaunch an agent. |

Use **one test-only ACP peer** for the Rust library, runtime pipe tests, and both SDKs. Either extract the prototype's worker independently of its runner or write a smaller peer from the scenarios above. Launch it as an ordinary executable and compare observable events, outcomes, and side effects, not Rust types or test-harness internals. Do not ship it in runtime packages.

Add malformed replies and rate limits with retry hints. Use a controlled clock for cooldown arithmetic and explicit readiness signals for process cancellation. Prove a cooldown delays the same key, not another key, and cancelling a waiting call starts no process. Keep a bounded wall-clock guard for a hung subprocess; do not rely on sleep durations to establish event order.

**Separate protocol coverage from actual confinement.** A protocol-only run may use a fixture transport. In the platform release job, require a real driver, verify an allowed write succeeds and a write to a readable but protected directory fails, and confirm network denial. Fail the job if confinement is unavailable. Never count a fallback to unrestricted execution as evidence of confinement.

### Provider qualification

Start with an explicit executable and arguments. Qualify one real provider end to end before promising support. A documented invocation is sufficient if it needs no special handling. Do not require a profile registry, manifest schema, or vendor package to launch a standard ACP peer.

For each provider record platform, installed executable/version, required grants, noninteractive authentication, model selection, permission enforcement, streaming, cancellation, and usage reporting. Separate installation from invocation. Mark capabilities supported, unsupported, or unverified. Missing required capabilities must fail explicitly. Keep provider-specific executable adaptation outside the generic core.

If multiple qualified integrations need the same configuration logic, define it once and compare resolved launches across languages. Templates describe requested capabilities; they cannot grant them.

## 7. SDKs, schemas, and distribution

Start with an explicit session, task definitions, typed references, and run/cancel. Add checkpoint stores, command and agent invocation, and disposable workspace leases as the reference workflow requires them. Use promises, async iteration, and `AbortSignal` in Node; asyncio, async iteration, and native task cancellation in Python. Cancellation must propagate to the runtime and drain settlement, not just abandon a pending promise or coroutine.

Generate protocol types from Rust `serde`/`schemars` definitions. Evaluate existing generators against tagged unions, nullable fields, optional fields, maps, and integer bounds before writing custom code. Keep generated wire types separate from public ergonomic APIs. CI checks generated output and replays shared wire fixtures in both languages. Type generation alone does not validate runtime behavior.

Resolve the executable from an explicit development override or the matching bundled platform package. Make development build paths and `PATH` lookup opt-in. Always handshake. Build once per target and reuse the same executable for npm platform packages and platform-tagged Python wheels. Do not promise fully static linkage on platforms that require system libraries.

Initial target matrix: macOS arm64/x64, Linux arm64/x64, Windows x64. Specify supported Linux libc and minimum OS versions from actual build and clean-install results. Build Python wheels with a pure-Python frontend and a bundled executable, not a Python extension. Test executable permissions, platform tags, package resolution, and shutdown outside the checkout. Publish only targets that pass.

## 8. Implementation sequence and acceptance gates

Each milestone ends in a runnable demonstration. A failing gate changes the design before the next layer expands it.

| Milestone | Work | Exit gate |
| --- | --- | --- |
| **0. Specify the smallest workflow** | Write one trace for two dependent tasks, a competing run, one slot, and cancellation. Implement deterministic Rust transitions with no provider, OS driver, or transport dependency. | A virtual-clock test proves input resolution, priority, cancellation, and single release of each grant. |
| **1. Prove both SDKs** | Add minimal framing, handshake, shutdown, and callback dispatch. Run the trace through one binary from Node and Python. | Both SDKs produce the same results and ordering without interpreting paths or scheduling tasks. A cancelled waiter consumes no slot. |
| **2. Prove durability** | Add a transactional test store, revisioned saves, flush, restart, invalidation, and version rejection. Use a fake external effect. | Interrupt inside a callback after a committed flush. Resume in a fresh session, reconcile uncertain work, and inject failed writes and lost acknowledgements. No duplicate effect or false success. |
| **3. Prove confined execution** | Implement one process backend, then drive one test-only ACP peer directly and inside a scheduled task. Qualify a real provider separately. | Both SDKs agree on event order, cancellation, and usage for deltas and totals. A separate mandatory native-driver job proves allowed and denied writes, offline execution, and descendant cleanup under stalled output. |
| **4. Prove Factory's hardest workflow** | Add branch checkout and commit, bounded loop recovery, aggregate verification errors, and a test budget ledger. | Complete the reference workflow below in both SDKs, including restart after a real Git commit. No SDK-specific scheduler, path parser, or checkpoint builder is needed. |
| **5. Expand from concrete scenarios** | Exercise dynamic fan-out and private checkouts in an isolated scan. Add branch selection, retry/backoff, multi-slot grants, direct scheduling, or public streaming handles only against named use cases. | Each exposed feature has an independent consumer scenario and cross-language acceptance case. Defer any unused surface rather than porting it. |
| **6. Release** | Document the supported subset, finalize the schema and packaging, and exercise candidate artifacts in clean environments. | Every advertised platform passes confinement, packaging, and lifecycle gates. Both installed SDKs run the quickstart and at least one documented agent integration is qualified. |

### Reference workflow: implement, verify, repair, publish

Use a temporary Git repository, a deterministic fake agent, and a transactional test store. Do not require live provider credentials or a real publication target.

1. Start a low-priority scan and a high-priority fix on the same scheduler. Verify that priority affects the next free agent slot, not work already running.
2. Acquire a persistent branch lease. Reserve budget, launch the implementation agent once, settle the attempt, commit the result, and flush `lastGoodCommitSha`.
3. Run two offline verification commands in parallel. Aggregate failures. Schedule exactly one repair for a failed iteration when another verification is allowed. Commit and flush again.
4. Interrupt once after a committed checkpoint and once after an external effect but before its acknowledgement. Reopen the branch, reconcile the effect, invalidate incomplete verification, and resume without repeating acknowledged work.
5. Publish through an idempotent fake sink only after successful verification and a base-revision check. Confirm one publication, no leaked reservations or slots, and the expected number of launches. Repeat with exhausted repair budget and verify no publication.

This scenario defines the outcome, not a compatibility target for Factory's current API. Its queue, tracker logic, pricing policy, and SQLite schema stay outside Cadre.

## 9. Verification and release criteria

| Layer | Required evidence |
| --- | --- |
| Graph core | Virtual-time replay for priorities, multi-slot reservation, backoff, timeout, cancellation, nested recovery, and invalidation. Assert lane usage never exceeds capacity, grants settle once, and terminal runs emit no further work. |
| Persistence | Crash before save, after commit but before acknowledgement, during an effect, and after terminal save. Exercise conflicts, malformed snapshots, incompatible versions, native values in durable mode, and stale descendants. |
| Transport | Split and coalesced frames, invalid envelopes, encoded size boundaries, escaped text, dual-stream output, slow and abandoned consumers, terminal ordering, simultaneous cancel/complete, EOF, and unexpected runtime exit. |
| Cross-language | Run identical definitions and scripted callback outcomes through both SDKs. Compare normalized actions, results, errors, and snapshots. Resume a portable fixture produced by the other SDK. |
| OS and workspace | Actual confinement on every supported OS, offline verification, isolated environment, descendant termination, branch preservation, Git integrity, and concurrent checkout attempts. |
| Agent | Run the same fake ACP scenarios in Rust and through both installed SDKs. Compare event order, usage, terminal status, and launch counts. Record capabilities from opt-in live qualification. |
| Distribution | Rust formatting, clippy and workspace tests; generated schema drift check; Node build/typecheck/tests; Python tests; clean npm and wheel installs against matching binaries. Verify a mismatched binary fails at handshake. |

Measure cold startup, callback round trips, peak buffering under a slow consumer, cancellation latency, and checkpoint size on representative workflows. Record the baseline and investigate regressions. Do not substitute line counts for these measurements.

**Release rule:** ship only when a fresh consumer can install either SDK, run the reference workflow, interrupt it, and recover without knowing the wire format or reimplementing graph semantics.

## Appendix: optional evidence from the prototype

These are leads for extracting tests or code, not a backlog. Skipping this appendix must not block any milestone.

### What changed in the final two commits

[7d6edd8f](https://github.com/jafreck/CADRE/commit/7d6edd8f1637f40630cf12010b900d977c68522d) adds eight Rust integration scenarios. The [test executable doubles as its own ACP worker](https://github.com/jafreck/CADRE/blob/c5829a8098f2afd6d481f934a97573f10d8ad587/crates/cadre-agent/tests/acp_integration.rs#L28-L66). The useful part is the peer's observable behavior; neither the custom test harness nor the current Rust runner is required.

| Prototype scenario | Use in the new plan | Evidence still needed |
| --- | --- | --- |
| Streaming and token accounting | Exercise text, tools, usage, and a terminal response. | Cross-language ordering, cumulative totals, repeated final usage, and missing usage. |
| Permissions and unsupported RPC | Preserve denial precedence and clean rejection of unsupported requests. | Verify OS enforcement independently of agent cooperation. |
| Cooperative and forced cancellation | Exercise both peers through the same public API. | Cancel while delivery is blocked and observe actual descendant exit before reusing capacity. |
| Shared cooldown and retry hints | Check that two calls sharing a quota wait. | Verify unrelated keys continue and cancelled waiters never launch. |
| Three timeout axes and direct JSONL logs | Use silent, noisy, and slow consumers as failure cases. | Require a total deadline and bounded observation, not three public timeout settings or a built-in log sink. |
| Confinement probe | Pair a successful permitted write with a denied write. | The [prototype can fall back to disabled confinement](https://github.com/jafreck/CADRE/blob/c5829a8098f2afd6d481f934a97573f10d8ad587/crates/cadre-agent/tests/acp_integration.rs#L134-L167). If running that suite for evidence, set `CADRE_REQUIRE_CONFINEMENT=1`. |

[c5829a80](https://github.com/jafreck/CADRE/commit/c5829a8098f2afd6d481f934a97573f10d8ad587) records dependencies for the two prototype agent crates in `Cargo.lock`. It does not change the product contract. Resolve the greenfield dependency graph from the chosen implementation; do not copy the prototype graph as a requirement.

### Other optional references

| Reference at `c5829a8098` | Useful evidence | Do not inherit by default |
| --- | --- | --- |
| [Sandbox](https://github.com/jafreck/CADRE/tree/c5829a8098/crates/cadre-sandbox) | Platform probes, process-tree cleanup, scratch and filesystem cases | Environment inheritance, online defaults, all drivers and configuration knobs |
| [Workspace](https://github.com/jafreck/CADRE/tree/c5829a8098/crates/cadre-workspace) | Interrupted checkout, Git metadata checks, active lease and pruning cases | Lease types, cache design, custom locking implementation |
| [Agent](https://github.com/jafreck/CADRE/tree/c5829a8098/crates/cadre-agent) | ACP messages and error classification | Runner lifecycle, dependency list, log sink, additive usage merging, wire structs |
| [Launch templates](https://github.com/jafreck/CADRE/blob/c5829a8098/profiles/agents.json) | Candidate commands for Claude, Copilot, DeepSeek, and Antigravity | A provider support promise, runtime installation, manifest format, profile crate |
| [Python graph scenarios](https://github.com/jafreck/CADRE/blob/c5829a8098/bindings/python/tests/test_graph.py) | Examples of dynamic expansion, cancellation, retry, and recovery | Native extension, host-side orchestration, old API or checkpoint compatibility |
