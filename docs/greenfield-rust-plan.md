# Cadre: target architecture and implementation plan

Build one Rust workflow engine with Node.js and Python SDKs. This document specifies the intended behavior, implementation boundaries and acceptance gates, not a description of a particular checkout. Prove scheduling and recovery before adding agents, Git or platform-specific code.

**Stop for human review three times:** after both SDKs run the same workflow, after crash recovery works, and after the first end-to-end Factory workflow. [Section 8](#mandatory-design-reviews) defines the evidence, decisions, and conditions for stopping early.

## 1. Outcome and scope

Cadre lets an application run ordinary code, confined commands, and coding agents in the same bounded workflow. The application decides what work to do. Cadre decides when it can run, how to stop it, and which completed work can be reused after a crash.

Ship one Rust runtime executable per supported platform, usable from both Node.js and Python without a language-specific native extension. A workflow expressed in either SDK must have the same scheduling, recovery, cancellation and result-validation behavior. Rust callers must be able to drive the same core in process without a server.

**Workflow results are not logs.** A planner can return a validated work plan to a downstream task without recording a transcript. An editing agent can change a checkout and report only its execution outcome. Either call can independently request a complete private transcript. No workflow needs to subscribe to progress events or read logs to obtain its result.

### Starting branch

**For the initial bootstrap only, use a new branch from `main` with an empty implementation tree, not an orphan branch.** A shared Git ancestor keeps diffs, review, and eventual integration straightforward. Coupling comes from files and dependencies in the build, not from Git ancestry.

1. When implementation is authorized, create a dedicated branch in a separate clean worktree. Leave `main` and other worktrees untouched.
2. Make the first commit a standalone cleanup on that branch. Retain only the license, required governance and contributor instructions, and this plan. Start without application code, SDKs, tests, manifests, lockfiles, generated artifacts, build scripts, or product-specific CI and publishing workflows.
3. Review subsequent changes against that clean starting commit, so removal noise never obscures the design. Add one Cargo package and only the tooling needed for milestone 0. Introduce SDK projects and CI checks as their milestones require them.

Each milestone must build and run from a fresh checkout without sibling worktrees, local binaries, or unpublished packages. Define a behavior test before choosing an implementation. A focused component may be reused if it passes that test without compatibility shims or pulling in an unrelated subsystem. Otherwise implement the smaller solution or omit the feature.

### Proposed design and non-negotiable behavior

The requirements are observable: consistent scheduling across languages, bounded work and resource use, explicit confinement, recoverable progress, and accountable agent launches. The mechanisms below are proposed ways to achieve them. Names, package boundaries, examples, and wire shapes are not compatibility commitments. Prefer a simpler mechanism when it passes the same acceptance gates.

- One `cadre-runtime serve` subprocess per explicit client session. Multiple workflows can share a session and scheduler. No implicit process-wide singleton, daemon, N-API, PyO3, or auxiliary runtime executable.
- Rust owns graph semantics. Hosts own user functions, native objects, and persistence adapters. A binding must not parse execution paths to decide what a node means.
- One workflow state machine drives both execution modes. Durability adds portable values, commit barriers and recovery, not another implementation of workflow transitions.
- One scheduler per session owns graph grants and process admission. No shared mutable lane pool inside individual engines, wakeup callbacks across locks, or second scheduling implementation.
- Isolation defaults to a clean environment and no network. Applications authorize capabilities explicitly.
- Start with ACP (Agent Client Protocol). Rust consumes the live protocol. The SDK receives a reliable terminal outcome with the requested result and, separately, any transcript reference. Advertise only provider capabilities that have been demonstrated.
- Public APIs follow demonstrated use cases. Do not target a line count, RPC method count, or provider count.

## 2. Architecture and ownership

```text
Application (Node.js or Python): graph, callbacks, schemas, store, log directory
                    | requests, ordered actions, results
                    | framed NDJSON
             cadre-runtime serve
                    +-- scheduler -> workflow state per run -> checkpoint projection
                    +-- runtime -> timers, jobs, I/O, cancellation and teardown
                    +-- workspace -> exclusive Git checkout
                    +-- execution -> confined command or ACP agent
                                         +-- typed result and execution report -> caller
                                         +-- optional raw transcript -> private file
```

Each client session is independent. Sharing a binary artifact does not imply sharing capacity across processes. Factory, the reference issue-to-PR application, runs its competing jobs on one scheduler in one session. Cross-process admission control remains an application responsibility.

Start with **one Cargo package, a library target, and a thin binary**. The first slice needs only graph state, scheduling, and a transport loop. Add execution and workspace modules when a workflow uses them. The rows below are responsibilities, not mandatory crates, traits, services, or separate release units.

| Responsibility | Owns | Must not own |
| --- | --- | --- |
| Workflow state | Definition validation, readiness, bindings, outputs, convergence, repair history, replay and invalidation | Async I/O, clocks, processes, SQL, language callbacks |
| Scheduler | Ranking, graph grants, process capacity, cooldowns, deadlines and cancellation decisions | Host comparators, sleeping workers, process handles |
| Checkpoint projection | Portable snapshots, revisions, structural validation and restoration into workflow state | A second graph, callback selection, retry or convergence decisions |
| Runtime | Protocol, session resources, timers, jobs, asynchronous I/O and invocation settlement | A second admission queue or copy of workflow rules |
| Process execution | Effective policy, scratch, confinement, pipe draining, termination and reaping | Vendor authentication, application-specific environment lists |
| Workspace | Checkout integrity, exclusion, commit, release, pruning | Workflow progress, retry policy, publication |
| Agent invocation | ACP negotiation, permissions, result extraction and validation, optional transcript capture, usage and errors | Defining application schemas, log retention, pricing, budgets, hidden relaunches |
| Node and Python SDKs | Builders, callback registry, native value lookup, schema lowering, typed decoding, transport, persistence calls and local errors | Scheduling, child lifetime, retry timers, scope traversal, loop reconstruction, checkpoint synthesis or transcript parsing |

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

**Keep control decisions separate from task values.** Declare loops on the graph, not on the checkpoint store. For verification, Rust admits a bounded, nonempty group of read-only offline commands, runs them concurrently and joins all outcomes in definition order. Two commands are an example, not an API invariant. Bind the typed check report to its invocation. A verification body must produce that report; returning `{"failures":[]}` is not evidence that checks ran. The body can return an unrelated value such as the verified commit ID. Only a converged iteration exposes that value to dependents.

Rust selects the body or repair callback and supplies the iteration and aggregated failures in its read view. Carry both the logical node ID and the specific callback and iteration through a restart. A replay-safe check does not make its repair replay-safe. Repair success authorizes another check, not publication.

### 3.2 One scheduler, deterministic transitions

Use a single owner for each scheduler's lane capacities, ready queue, active grants, runs and pending deadlines. Per-run workflow state is authoritative. The runtime serializes inputs to the scheduler; it never waits for a host callback, storage write, or subprocess while processing a transition.

```text
input + explicit monotonic time -> Scheduler.advance -> ordered effects

inputs:   start, callback return/error, check outcome, time advanced, cancel,
          persistence result, acquisition/release, process settlement
effects:  invoke, cancel invocation, save checkpoint, grant slot,
          admit process, finish run, next deadline
```

The scheduler takes ready work from each run, allocates capacity and routes completions by invocation ID. Rust unit tests can replay the same inputs with a virtual clock and no sleeps.

- Named lanes have positive integer capacities. Leaf work requests one or more slots in one lane. Do not expose zero-slot work as a general escape hatch.
- A callback grant and a process permit are distinct. An active callback can await several commands. Direct calls and callback-scoped calls use the same process budget. Admit a parallel group as a unit or reject it before launch. Bound queued requests separately; a request waiting on a provider cooldown holds no process permit and must not starve an unrelated key.
- Supply time explicitly. Keep one cooldown deadline per quota key, extend it on later hints and recheck the latest deadline, cancellation, remaining time and capacity before dispatch. A wait does not restart the caller's timeout. The runtime arms timers and starts only admitted jobs.
- Rank eligible work by descending **run priority**, descending critical-path tail, descending node weight, then stable enqueue order. Use bounded nonnegative integer weights and checked accumulation. Recompute affected metrics after dynamic expansion. Do not call into a host comparator.
- Reserve capacity for the highest-ranked waiting multi-slot request instead of continually backfilling smaller requests ahead of it. Priority affects the next grant, not running tasks. Strict priority can delay background work; document this rather than promising fairness across priorities.
- Cancelled waiters cannot consume capacity. Release a grant exactly once. If standalone `acquire`/`release` or `runSlot` operations are exposed, use the same queue as graph tasks. Return an opaque grant ID, not an editable slot count.
- Distinguish logical attempts from transient infrastructure retries. Bound both. Release capacity during backoff; apply provider retry hints within configured limits. Use a new invocation ID for every attempt and ignore late completions for retired attempts.
- On timeout or cancellation, signal the active callback and its associated runtime requests. Do not reuse capacity for still-running work. Release after settlement or confirmed teardown. Host code is cooperative: arbitrary Python or JavaScript cannot be forcibly stopped by Rust. A non-cooperative callback keeps its grant until it settles or the session is torn down; do not overlap a replacement attempt.
- A callback return is not proof of settlement. Rust tracks all scoped commands, checks, agents and workspace operations by invocation. On an early return, stop accepting work for that invocation, cancel or safely finish its operations, drain and reap, then fail the owning task. Do not poison the session, dispatch a dependent or release the grant early. The SDK must not maintain a competing child registry.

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

A task can return a validated agent result directly or transform it into an application value. Consumers use the same typed task reference as for an ordinary callback. An agent's JSON cannot itself authorize a grant, select a repair, mark a check successful or bypass graph validation. For example, a validated work plan can supply an expansion manifest; Rust still validates the resulting graph before dispatch.

For dynamic children the host returns definitions and registers their callbacks. On resume, rebuild registrations from recorded decisions and manifests before dispatch. Validate the rebuilt structure. Never rerun an effectful discovery callback merely to recover a function reference.

**Boundary test:** given the same graph and callback results, Rust must determine the same actions using a test host that understands only function IDs, value references, and persistence requests. If the host needs to interpret `iter-2`, calculate a join, or infer whether another attempt is due, move that behavior into Rust.

## 4. Durability and recovery

### 4.1 Two modes

| | Ephemeral (default) | Durable |
| --- | --- | --- |
| Required inputs | Definition and host context | Definition, workflow ID, stable run key, workflow version, checkpoint store |
| Task outputs | Arbitrary native objects held by the host | Portable JSON or explicit durable artifact references |
| Recovery | None; session loss ends the run | Resume from the latest committed revision, even if the acknowledgement was lost |
| Invalid output | Native values allowed; control data still follows the wire schema | Fail the producing node before marking it complete or dispatching dependents |

Portable JSON means finite numbers, interoperable integer range, string keys, arrays, booleans, strings, and null. Reject lossy conversions, cycles and non-finite values before host serialization can erase them. Preserve binary64 precision across languages. A value accepted for persistence must still fit when enclosed in its snapshot and reload request, including nesting overhead. Use a string or an explicitly encoded artifact for larger integers or binary data. An artifact reference contains a stable locator and content identity; the application owns storage, lifetime, and retrieval. A session handle, native object ID, or ephemeral checkout path is not a durable artifact.

An application-requested [agent result schema](#structured-agent-results) applies in **both** modes. Ephemeral mode permits native task values; it does not permit silently accepting an invalid agent response.

### 4.2 Checkpoint contract

Rust projects a snapshot from the same workflow state used for ephemeral execution. The application chooses storage. Start with full snapshots and one outstanding save per run; add deltas only if measured costs justify them. On restore, validate before dispatch, rebuild ready work and assign fresh host references to portable outputs. Never run transitions on a second, independently advancing checkpoint graph.

Persist the checkpoint schema version, workflow ID and user-supplied version, structural fingerprint, run key, monotonically increasing revision, writer identity, statuses, durable outputs, metadata, decisions, expansion manifests, iteration boundaries, failed checks, spent repairs, retry counters and outstanding attempt identities. Do not persist closures, process handles, lane grants, monotonic clock readings, transcripts or host exception objects. Use serializable error summaries and explicit restart rules for pending delays.

The fingerprint covers stable definition structure, ordering, execution policies and declared result contracts. Comparing the bounded definition directly is sufficient. It cannot detect changes inside a closure, including a result schema chosen dynamically. The author must bump the workflow version when behavior, validation or output meaning changes. A committed result must be reusable without the agent process, original SDK session or transcript.

```text
store.load(runKey) -> snapshot | absent
store.save(runKey, expectedRevision, snapshot) -> committedRevision | conflict | error
```

1. Rust emits `saveCheckpoint(revision, expectedRevision, snapshot)` for a durable boundary. The SDK calls the store asynchronously.
2. The store atomically compares the previous revision and writes the new snapshot. Repeating the identical write at the current head is safe. A stale or competing write is a conflict. Give each start a distinct writer identity so two launches from the same revision cannot masquerade as one replay.
3. The SDK acknowledges success only after commit. Rust can then release dependent work waiting on that boundary. Independent running callbacks may finish while the save is pending.
4. `setMetadata` updates the caller's view and queues an ordered mutation. `await flushCheckpoint()` waits for a committed revision containing all preceding mutations by that caller, even inside an unfinished task. Never wait for that task to return before processing its flush.
5. A failed save rejects waiting flushes, stops new dispatch, drains or cancels active work, and surfaces a persistence error. Do not report successful completion until the terminal checkpoint is acknowledged.

Persist scheduling decisions before dependent side effects, completed results before their consumers run, and attempt identity before dispatching an effectful durable task. Coalesce compatible boundaries without skipping an explicit flush. Reload after a lost acknowledgement rather than assuming the write failed.

### 4.3 Restart, invalidation, and external effects

- Validate schema, workflow version, fingerprint, and dynamic structure before executing anything. Reject mismatches with actionable errors. Never silently start fresh.
- Restore committed results, metadata, decisions and retry budgets. Reconstruct readiness and grants rather than restoring running processes. Mark interrupted attempts as uncertain. Retry only when the interrupted callback was declared replay-safe or the application authorizes it. Otherwise surface the task, callback, iteration, operation key, attempt ID, revision and metadata. Bind any retry or reconciled completion to that exact attempt and revision. Reconciliation must satisfy the original result contract; it cannot fabricate a runtime check report.
- Give an effect a stable operation key across restarts and a distinct attempt ID per launch. External effects are **not exactly once**. Publishing a PR, committing changes, or charging a provider requires application-level reconciliation or idempotency.
- Expose Rust-owned validation and invalidation by exact execution identity or subtree. Remove affected descendants, dependent results and stale composite decisions; preserve unrelated completed work. Invalidating an interrupted replay-safe check must not restore spent repairs. Never use invalidation or reset to bypass an uncertain effect. Commit the invalidated snapshot as a new revision before resuming. Make full reset a separate explicit operation.
- A resumed branch checkout must still match the expected repository, branch, and recorded base. Factory reconciles the live head with its persisted last-good commit before resuming. A missing checkout is not permission to reuse its verification results.

## 5. Runtime protocol and lifecycle

### 5.1 Session and wire format

Use a versioned Cadre protocol over UTF-8 newline-delimited JSON on stdin/stdout. It is not the ACP connection. Reserve runtime stderr for bounded diagnostics. `cadre-runtime schema` describes the SDK wire protocol, **not** the application-defined schemas for agent results. `--version` reports the build. The first request is `runtime.hello`, negotiating protocol version, capabilities and limits. Reject incompatible versions before creating resources.

Example exchange after the handshake, one JSON object per line. The host stores the native output under `v1`; only its reference crosses the pipe.

```jsonl
{"kind":"request","id":"r1","method":"graph.start","params":{"tasks":[{"id":"build","dependencies":[]}]}}
{"kind":"ok","id":"r1","result":{"handleId":"g1"}}
{"kind":"event","handleId":"g1","seq":1,"event":{"type":"invoke","invocationId":"i1","callbackId":"build","bindings":{}}}
{"kind":"request","id":"r2","method":"graph.respond","params":{"handleId":"g1","invocationId":"i1","valueRef":"v1"}}
{"kind":"ok","id":"r2","result":{}}
{"kind":"event","handleId":"g1","seq":2,"event":{"type":"finish","outcome":{"status":"completed","outputs":{"build":{"valueRef":"v1"}}}}}
```

Request IDs are unique within a session. Each accepted request has one terminal response. A stream is scoped to either a request or a handle and has monotonically increasing sequence numbers. Errors have stable domain and code, a readable message, and optional structured details. SDKs preserve the original local exception as a cause where available.

Start with `hello`, `close`, `cancel`, `graph.start`, and `graph.respond` on one session-owned scheduler. Add operations from this candidate surface only as their consumers appear. A library function does not automatically need an RPC.

| Domain | Candidate operations |
| --- | --- |
| Runtime | `runtime.hello`, `runtime.cancel`, `runtime.dispose`, `runtime.close` |
| Sandbox | `sandbox.verify`, `sandbox.exec`, `sandbox.check`; add interactive child operations only for a demonstrated consumer |
| Workspace | `workspace.checkout`, `workspace.commit`, `workspace.release`, `workspace.prune` |
| Agent | `agent.run` takes an authorized launch, prompt, result contract and independent optional transcript request. Return one terminal outcome. |
| Scheduling | `scheduler.create`, `scheduler.acquire`, `scheduler.release`, `scheduler.stats` |
| Graph | `graph.start`, `graph.respond`, `graph.plan`, `graph.validateCheckpoint`, `graph.invalidateCheckpoint` |

Only children, workspace leases, schedulers, and graph runs need resource handles. Configuration is immutable data passed by value. Grant and invocation IDs are scoped to their owner.

`graph.start` returns the run handle before any event for it. **All** subsequent actions, including initial dispatch, timer wakeups, and cross-run grants, use one ordered event stream. The immediate reply to a callback response, flush request or persistence acknowledgement confirms acceptance, not settlement. It never returns a competing batch of graph actions. The run emits exactly one terminal event. This control stream is mandatory and independent of agent logging.

### 5.2 Ordering, pressure, and limits

- The writer preserves per-stream order. A creation response precedes handle events. The SDK installs routing while processing that response, before resolving user code. Terminal results cannot overtake preceding data, including child stdout/stderr EOF. Different streams may interleave.
- **Separate limits by purpose.** Start with a 64 KiB maximum encoded Cadre frame including the newline and 32 KiB raw binary chunks encoded as base64. These are transport choices, not result, transcript or lifetime limits. Negotiate frame, chunk, capture, logical payload and in-flight byte limits explicitly. Enforce encoded bytes, not character counts. Use identified, ordered chunks for larger permitted messages or a declared artifact contract. Reject oversize or incomplete values explicitly before unbounded allocation.
- **Drain continuously; deliver only what the caller needs.** Drain command stdout and stderr concurrently even after reaching their independent capture limits. Return bounded bytes and truncation flags. Splitting a result into frames does not require a public live stream. Agent results, checkpoint writes and control messages are never subject to preview truncation. Transcript bytes go directly to the authorized file, not through the SDK connection.
- **Apply pressure at admission.** Bound queues by bytes on both sides. Reserve room for control traffic and mandatory replies before accepting work. When capacity runs low, pause or reject new admissions explicitly, not already accepted terminal results. Schedule bulk transfers fairly using bounded per-stream credit; drain or cancel abandoned transfers. Do not add a general credit protocol just for logs. A slow reader must not stall the scheduler, cancellation or unrelated work.
- **Isolate stalls.** No priority scheme can bypass a write already blocked in an OS pipe. Keep input and teardown independent of output progress. Recover from temporary pressure without losing accepted messages. If the peer stops draining, enforce a bounded write-progress deadline, fail outstanding work explicitly and tear down the session. A full queue alone is not proof that the peer is dead. Bound and drain runtime diagnostics separately.
- Make cancellation idempotent. A cancel response acknowledges receipt; the target's terminal event confirms settlement. Completion and cancellation have a single winner. Reject stale responses, duplicate grants, and unknown handles without starting work.

### 5.3 Resource lifetime

Support `await using`/`close()` in Node and `async with`/`aclose()` in Python. Explicit close stops admission, cancels pending work, terminates and reaps children, releases grants and temporary leases, preserves resumable branches, and closes the transport. Finalizers may warn about leaks; correctness must not depend on them.

On stdin EOF perform the same bounded teardown without waiting for host acknowledgements. On unexpected runtime exit reject all pending operations, invalidate handles, and attach bounded diagnostics. Do not transparently restart or replay requests. Recovery starts in a new session from durable state. Test parent death separately from runtime death; use OS lifetime mechanisms where available and document any platform-specific cleanup limits.

## 6. Sandbox, workspace, and agents

### Sandbox

Start with one operation: run an authorized command in an isolated working directory, capture bounded output, and reap the process tree. Default to native confinement, a clean environment, and no network for in-process Rust calls and both SDKs. Missing required confinement is an error, never an implicit switch to disabled mode.

Prove Linux first with bubblewrap. Evaluate Seatbelt on macOS and AppContainer with Job Objects on Windows against the same confinement tests. No driver is accepted because it already exists. Provide private home and temporary directories, canonical path checks, protected write roots, a total deadline, bounded pipe draining and process-tree teardown. OS runtime paths belong in drivers; toolchains and provider credentials are explicit inputs. Keep credentials out of launcher arguments and diagnostics. Defer Docker, unconfined execution and separate inactivity or progress deadlines unless a supported use case requires them.

Acquire stable references to authorized paths and the process tree **before user code runs**. On Linux, bind pinned descriptors, protect Git metadata and hold execution behind a startup gate until Rust owns a pidfd for the namespace init. Killing an outer launcher alone can race startup and leave descendants holding pipes. Require equivalent lifetime guarantees on other platforms. Cancellation during setup, after launch and during output flooding must all terminate and reap the tree before reusing capacity.

Make the effective policy visible. Per-invocation overrides may narrow an application-authorized policy, not silently widen it. Workspace setup, agent execution and verification may need different grants. Verification is read-only and offline, even when the editing agent has wider grants. `verify()` probes actual enforcement and reports unavailable drivers, capabilities or probe tools.

Use one policy resolution path for commands and agents. Resolve omitted settings against the authorized policy before spawning. Reject out-of-policy roots and network requests. Test direct construction, deserialized requests, and any launch templates against the same restrictive policy. ACP permission decisions supplement OS confinement; they cannot replace it.

### Workspace

Start with a persistent branch checkout for resumable edits. Use Git's own operations for checkout and commit. Acquire a cross-process OS lease before mutation, keep it through settlement and release it on session loss. Repository-wide exclusion among cooperating runtimes is sufficient until a consumer needs more concurrency. An advisory lock does not exclude other Git users. Recheck repository identity, branch, base, ancestry, expected head and cleanliness where required before reuse, commit, publication or removal. Never silently recreate a missing resumed checkout.

Add private single-commit repositories when supporting isolated scans. Do not introduce a third checkout mode, a bespoke lock protocol, or a copy-on-write cache merely for feature parity.

Define release, cancellation, EOF, and pruning behavior for each supported mode. Explicit release reports cleanup errors. Preserve branch worktrees unless removal was requested. Validate Git metadata before commit or removal. Pruning must respect active leases across runtime processes. Test interrupted checkout and concurrent processes using the same repository. Consider caching only after measuring setup cost on representative runs.

### Agent integration: one authorized invocation

Accept an authorized launch, prompt, cancellation signal, result contract and optional transcript destination. Rust must continuously service ACP, including permission requests, usage notifications and cancellation, whether or not recording is enabled. Use an established ACP client if it supports bounded I/O, access to the original bytes and the lifecycle tests below. Otherwise implement only the required protocol subset in Rust.

Each call launches **at most one** agent process. Only the scheduler or direct caller can authorize another attempt. Correlate the graph attempt, request, result, transcript and terminal outcome with the invocation. Distinguish rejection before launch from a launched attempt and from an unknown outcome after transport loss. Track shared quota cooldowns outside the individual protocol exchange.

#### Three independent agent contracts

| Contract | Purpose | Delivery and failure behavior |
| --- | --- | --- |
| Execution report | Account for the invocation | Report launch state, stop reason, reported model, usage and cost where known, and structured errors. Preserve known facts even when validation, recording or cleanup fails. Transport loss must surface uncertainty, never invented success or zero usage. |
| Agent result | Supply data to the calling task | Request no value, complete text or a schema-validated value. Deliver the requested value reliably with the terminal outcome, or fail explicitly. Only the task's chosen output becomes a dependency binding. |
| Transcript | Inspect or archive the conversation | Optional private file containing the original traffic. Return its reference and completion status, never the transcript as the task result. Tailing the file is independent of execution. |

```text
agent <---- live ACP ----> Rust invocation
                             |-- protocol handling and accounting --> execution report
                             |-- designated response --> validate --> agent result
                             +-- raw ACP in/out and stderr ---------> optional private file
```

The arrows describe separate responsibilities on one invocation, not three launches or readers competing for a pipe. The terminal outcome is successful only after execution, required output validation, required transcript finalization and teardown have all succeeded. A successful stop reason alone proves none of the other conditions. Preserve separate error causes when more than one fails.

#### Structured agent results

1. **Declare the contract.** The application chooses a result mode, a logical size limit within the authorized budget and, for structured output, a portable JSON Schema. Use an established Rust validator and a documented common dialect. Reject invalid schemas, unsupported constraints, remote reference resolution and lossy conversions before launch. Check known provider limitations then; verify negotiated capabilities during ACP initialization before `session/new`. A prompt asking for JSON or a static type assertion is not validation.
2. **Identify one authoritative response.** Qualify a deterministic extraction rule for the chosen provider and mode. Prefer a provider-native structured result. Otherwise use an explicitly designated result artifact or a documented, unambiguous final-response convention. Implement only the mechanisms a qualified provider needs. If no safe rule exists, reject the requested mode; do not guess which message contains the answer.
3. **Extract during the exchange.** ACP can deliver assistant content as many updates and return only a stop reason at turn completion. Assemble the designated response across fragments before any display filtering. Exclude intermediate prose, tool traffic, diagnostics and unrelated turns. Never scrape a transcript, concatenate the whole conversation, search for the last JSON-looking substring or validate a truncated preview.
4. **Validate before delivery.** Require an acceptable terminal state and exactly one complete result when requested. A refusal, cancellation or token-limit stop cannot be rescued by a parseable fragment. For structured output, decode one portable JSON value and validate it in Rust without coercion, default insertion or dropping fields. Distinguish valid `null` from missing output. Missing, ambiguous, malformed, schema-invalid or oversized required results fail the producing task before dependents run. Report a stable error code and safe location, not the raw payload. Do not relaunch to repair formatting.
5. **Deliver without truncation.** A result can span many transport frames. Enforce its own byte and nesting bounds during extraction. For larger outputs use an explicitly declared durable artifact reference with stable identity and validated content, not an arbitrary agent-supplied path. The application must authorize the artifact location separately from the private transcript. Do not silently switch modes on overflow.

The SDK decodes the validated value into the requested host type. A callback may return it unchanged or map it to another task output. Rust applies the ordinary graph and durability rules to that output. A result-validation failure does not undo tool calls, commits or charges; preserve settlement evidence and require reconciliation for uncertain effects.

#### Complete agent transcripts

**Recording is off by default; when requested, completeness is required.** Use one private, application-owned file per invocation. Rust writes it; the application owns retention, access, archival and deletion. For live visibility, an authorized application can tail complete records from this file on the shared filesystem. No reader is required. A slow or disconnected reader can resume from its offset without delaying the agent. Do not add a parallel public agent-event stream to the initial SDKs.

- **Authorize before launch.** The application grants a dedicated directory outside the agent's accessible mounts and chooses a unique log ID, distinct for each attempt. Reject an unsupported request, an unsafe path, a collision or an open failure before launching. Create a new owner-only file without following links or overwriting an existing log. Never pass the file descriptor to the agent. The transcript can contain prompts, code and secrets. Keep raw traffic out of diagnostics, checkpoints and normal SDK replies; deliver the requested result independently.
- **Capture at the Rust process boundary.** Record every ACP message in both directions, from initialization through teardown, and every byte of agent stderr. Include tool calls, permission exchanges, unknown extensions, errors and cancellation. Capture incoming bytes before parsing, filtering or truncation and outgoing bytes as actually written, not merely queued. Preserve malformed or partial traffic and non-UTF-8 stderr. A simple format is append-only, versioned records with a sequence number, channel and bounded, binary-safe payload. Preserve exact byte order within each channel; cross-channel sequence reflects observation order, not a claim about when the agent wrote to separate pipes.
- **Bound memory, not transcript length.** Frame sizes, result limits and diagnostic tails do not cap the log. Use a byte-bounded writer independent of the scheduler and SDK reader. If storage cannot keep up within the buffer and stall deadline, or a quota or write fails, stop and reap the affected invocation, report a recording error and mark the log incomplete. Never silently truncate, block unrelated runs or retry the external effect.
- **Make completion unambiguous.** Keep the file visibly partial until the process tree has settled, both output pipes have drained and the log has been successfully flushed, synced and closed. Publish the complete file atomically without replacement. Return a reference and completion status alongside the actual launch state, stop reason, usage and errors. A cancelled or failed agent can have a complete log; an incomplete required log cannot yield successful execution. After runtime loss, inspect the artifact by its original ID. A partial file is not proof of completion, and a complete transcript is not proof that an external effect committed.

Use this same contract for direct and scheduled invocations in Rust, Node.js and Python. Do not build a log service, database adapter or lossless SDK event-stream protocol for this use case.

#### Acceptance cases for any implementation

| Behavior | Acceptance case |
| --- | --- |
| Capability negotiation | Check protocol and required capabilities before starting work. A peer with an incompatible version receives no `session/new`. A model hint is not confirmation of the model used. |
| Permissions | An explicit denial wins over a matching allow rule. Read-only work cannot authorize a mutating tool. An unsupported peer request receives a protocol error without interrupting the next valid exchange. |
| Cancellation | Run both a cooperative peer and a peer that ignores cancellation. Repeat during startup, with flooded pipes and with a stalled transcript writer. Enforce a grace period, verify child and descendant exit, then grant the slot to the next waiter. A timely error response alone does not prove cleanup. |
| Usage | Independent deltas of 100 and 50 input tokens yield 150. A streamed cumulative count of 100 followed by a final total of 150 also yields 150. A repeated final total changes nothing. Interpret the source's documented semantics, not the relative sizes of samples. Unknown usage is not zero. Pricing and estimates belong to Factory. |
| Settlement | Reserve before the call, release unlaunched reservations, and settle launched attempts once. Reconcile unknown outcomes after transport loss before retrying. |
| Structured result | Interleave tool calls and misleading JSON with a fragmented final result larger than one frame. With recording off and on, obtain the same validated value, usage and downstream behavior. Cover nullable, absent, duplicate, malformed, invalid, oversized and unsupported results. No invalid result reaches a consumer or triggers a hidden second launch. |
| Required transcript | Reconstruct both ACP directions and binary stderr byte-for-byte beyond preview and queue limits, with no reader and with a stalled reader. Exercise unsafe paths, disk exhaustion, cancellation, runtime death and failed finalization. Distinguish an incomplete recording from a failed agent. Never leak the transcript into diagnostics, report false success, lose known usage or relaunch. Unrelated runs must remain usable. |

Use **one test-only ACP peer** for the Rust library, runtime pipe tests, and both SDKs. Launch it as an ordinary executable and compare observable events, outcomes, and side effects, not Rust types or test-harness internals. Do not ship it in runtime packages.

Add malformed replies and rate limits with retry hints. Use a controlled clock for cooldown arithmetic and explicit readiness signals for process cancellation. Prove a cooldown delays the same key, not another key, and cancelling a waiting call starts no process. Keep a bounded wall-clock guard for a hung subprocess; do not rely on sleep durations to establish event order.

**Separate protocol coverage from actual confinement.** A protocol-only run may use a fixture transport. In the platform release job, require a real driver, verify an allowed write succeeds and a write to a readable but protected directory fails, and confirm network denial. Fail the job if confinement is unavailable. Never count a fallback to unrestricted execution as evidence of confinement.

### Provider qualification

Start with an explicit executable and arguments. Qualify one real provider end to end before promising support. A documented invocation is sufficient if it needs no special handling. Do not require a profile registry, manifest schema, or vendor package to launch a standard ACP peer.

For each provider record platform, executable/version, grants, authentication, model selection, permissions, response boundaries, supported result modes and limits, cancellation, usage and transcript fidelity. Distinguish a real executable using a controlled model endpoint from live inference and billing. Mark each capability supported, unsupported or unverified. Missing required capabilities must fail explicitly. Keep provider-specific adaptation outside the workflow core.

If multiple qualified integrations need the same configuration logic, define it once and compare resolved launches across languages. Templates describe requested capabilities; they cannot grant them.

## 7. SDKs, schemas, and distribution

Expose an explicit session, task definitions, typed references and run/cancel. Add checkpoint stores, command and agent invocation, and disposable workspace leases as the reference workflow requires them. Use promises and `AbortSignal` in Node; asyncio and native task cancellation in Python. Cancellation must propagate to Rust and drain settlement, not just abandon a pending promise or coroutine.

Use named operations such as `workspace.commit`, `Recovery.invalidate(task, revision)` and `Recovery.complete(uncertainAttempt, value)`. Accept task references for loop bodies, repairs, replay declarations and invalidation. Bind reconciliation to the supplied attempt and revision. Do not require application code to construct RPC envelopes, parse paths or match human-readable error messages.

### Typed result example

These examples illustrate the intended API, not a commitment to a specific schema library. `WorkPlan` describes the same portable schema and host type in each language. The application authorizes the planner and, independently, any transcript destination. Omitting the transcript option must not change result extraction or validation.

```typescript
const plan = task("plan", async ctx => {
  const result = await ctx.agent(planner, {
    prompt: "Return a work plan for the requested change",
    outputSchema: WorkPlan,
    transcript: logDestination,
  });
  return result.output;
});
const summarize = task("summarize", ctx => summarizePlan(ctx.output(plan)), [plan]);
```

```python
async def make_plan(ctx):
    result = await ctx.agent(
        planner, prompt="Return a work plan for the requested change",
        output_schema=WorkPlan, transcript=log_destination,
    )
    return result.output

plan = Task("plan", make_plan)

async def summarize_plan_task(ctx):
    return summarize_plan(ctx.output(plan))

summarize = Task("summarize", summarize_plan_task, dependencies=(plan,))
```

On failure, raise a typed error carrying the available execution report, transcript status and local cause. Never substitute a preview, empty object or unchecked cast for `result.output`. A structured agent result is optional; a task whose effect is a Git edit can instead return the commit ID after checking the report and committing.

### Schema and distribution boundaries

Generate **protocol** types from Rust `serde`/`schemars` definitions. Evaluate existing generators against tagged unions, nullable fields, optional fields, maps and integer bounds before writing custom code. Keep generated wire types internal to the SDKs. CI checks generated output and replays shared wire fixtures. These types describe Cadre requests and replies, not the application's `WorkPlan`. Lower supported application schemas to the same portable contract and exercise identical valid and invalid result fixtures in Rust and both SDKs.

Resolve the executable from an explicit development override or the matching bundled platform package. Make development build paths and `PATH` lookup opt-in. Always handshake. Build once per target and reuse the same executable for npm platform packages and platform-tagged Python wheels. Do not promise fully static linkage on platforms that require system libraries.

Initial target matrix: macOS arm64/x64, Linux arm64/x64, Windows x64. Specify supported Linux libc and minimum OS versions from actual build and clean-install results. Build Python wheels with a pure-Python frontend and a bundled executable, not a Python extension. Test executable permissions, platform tags, package resolution, and shutdown outside the checkout. Publish only targets that pass.

## 8. Implementation sequence and acceptance gates

Each milestone ends in a runnable demonstration. Do not start dependent work until the exit criteria pass. Fix local defects and rerun the demonstration without waiting for review. Only the three marked milestones require scheduled approval.

| Milestone | Work | Exit gate |
| --- | --- | --- |
| **0. Specify the smallest workflow** | Write one trace for two dependent tasks, a competing run, one slot and cancellation. Implement deterministic transitions over one Rust workflow state with no provider, driver or transport dependency. | A virtual-clock test proves input resolution, priority, stable ordering, cancellation and single release of each grant. |
| **1. Prove both SDKs** | Add bounded framing, handshake, shutdown, typed task references and callback dispatch. Run the trace through one binary from Node and Python. | Both SDKs produce the same results and ordering without interpreting paths or scheduling tasks. A cancelled waiter consumes no slot. **Stop for review A.** |
| **2. Prove durability** | Project workflow state into revisioned snapshots. Add a transactional test store, flush, restart, invalidation and version rejection. Use a fake external effect. | Interrupt inside a callback after a committed flush. Resume from the other SDK, reconcile uncertain work and inject failed writes and lost acknowledgements. No duplicate effect or false success. **Stop for review B.** |
| **3. Prove confined execution and agent contracts** | Implement one process backend. Drive one test-only ACP peer directly and in a scheduled task. Prove [structured results](#structured-agent-results), accounting and [private transcripts](#complete-agent-transcripts) independently. Qualify a real provider separately. | Both SDKs agree on validation, cancellation, usage and transcript contents. A separate mandatory native-driver job proves allowed and denied writes, offline execution and descendant cleanup during startup and under stalled output. |
| **4. Prove the Factory workflow** | Add leased branch checkout and commit, bounded recovery, aggregated verification errors and an application-owned test budget ledger. | Complete the reference workflow in both SDKs across two interruptions. No SDK-specific scheduler, transcript parser, path parser or checkpoint builder is needed. **Stop for review C.** |
| **4.5. Simplify ownership** | Review the [ownership and pressure invariants](#post-review-c-simplification) before expanding scope. | Rerun Reviews A, B and C from a clean checkout, including the isolation and pressure cases below. Do not start milestone 5 without an approved consumer scenario. |
| **5. Expand from concrete scenarios** | Exercise dynamic fan-out and private checkouts in an isolated scan. Add branch selection, retry/backoff, multi-slot grants, direct scheduling or public streaming handles only against approved use cases. A need for logs alone does not justify a streaming API. | Each exposed feature has an independent consumer scenario and cross-language acceptance case. Omit unused surface. |
| **6. Release** | Document the supported subset, finalize the schema and packaging, and exercise candidate artifacts in clean environments. | Every advertised platform passes confinement, packaging, and lifecycle gates. Both installed SDKs run the quickstart and at least one documented agent integration is qualified. |

### Post-Review C simplification

The boundaries above apply from the first milestone that uses them. At this gate, remove duplicate decisions rather than adding wrappers around them. Compare simpler mechanisms against observable behavior, not line counts or an existing implementation.

- Return from a callback with an unfinished check. Confirm Rust drains it, fails only the owning run and admits another workflow in the same session.
- Queue at least four calls cooling down on one key. Admit a different key immediately and cancel the waiters with zero launches.
- Exercise single-command and larger verification groups in both modes. Preserve failure order and spent repairs across restart. Show that ordinary output cannot impersonate convergence.
- Stall a transcript reader, then the storage writer, then the SDK connection independently. Prove different outcomes: no effect on execution, a recording failure confined to one invocation, and bounded session teardown for a permanently unread connection. Verify temporary pressure recovers without losing accepted results.
- Compare result-only and recorded calls. The validated result, usage and workflow decisions must agree when both succeed. No application code should need a transcript parser to drive the graph.

### Mandatory design reviews

At each stop, present a runnable example, the evidence below, and the smallest unresolved design tradeoff. **Wait for explicit approval from the project owner before starting the next milestone.** Passing tests alone is not approval. The owner can approve, narrow scope, require a redesign, or stop the work. If the design changes, repeat the affected demonstration before proceeding.

| Stop | Evidence to present | Decision before continuing |
| --- | --- | --- |
| **A. SDK boundary** after 1, before persistence | Show both user programs and their normalized event traces for two dependent callbacks, competing runs, and cancellation on one slot. Identify where every scheduling decision is made. | Can both SDKs stay thin with this protocol? If either reconstructs graph state, interprets paths, or makes scheduling decisions, change the boundary before persisting it. |
| **B. Recovery** after 2, before real processes or Git | Show stored revisions and an effect ledger for crashes before commit, after commit but before acknowledgement, and after an effect but before its result was saved. Demonstrate how an uncertain attempt is surfaced. | Is it unambiguous what can replay and what needs reconciliation? Reject silent data loss, automatic replay of uncertain effects, or a flush that succeeds before commit. |
| **C. End-to-end viability** after 4, before expanding scope | Show the Factory example in both SDKs, native confinement and cancelled-tree evidence, the commit, invocation and publication records across restart, and a dependent task consuming a validated agent result with recording off and on. List the capabilities actually used. | Can the public API drive both workflows without private hooks, duplicate orchestration or log parsing? Approve a specific release scope, cut unnecessary features, or revise the design before adding platforms and providers. |

**Stop early if a design assumption fails.** Do not wait for a scheduled review if the only apparent solution changes an approved boundary, weakens isolation or durability, requires unbounded buffering, or creates a second source of truth. Pause dependent work, show the smallest reproducer and the violated guarantee, and propose the simplest alternative. Resume only after the owner decides. An ordinary bug with a local fix is not a design escalation.

### Reference workflow: implement, verify, repair, publish

Use a temporary Git repository, a deterministic fake agent, and a transactional test store. Do not require live provider credentials or a real publication target.

1. Acquire a persistent branch lease. Start a low-priority scan and a high-priority fix on the same scheduler. Verify that priority affects the next free agent slot, not work already running.
2. Reserve budget, launch the implementation agent once, settle the attempt, commit the edit and flush `lastGoodCommitSha`. An edit is an external effect; do not infer its success from agent prose.
3. Interrupt inside a replay-safe verification callback after a committed flush. Reopen the branch at the expected head, reconcile it with the checkpoint and invalidate incomplete verification without repeating the implementation.
4. Run two offline verification commands in parallel. Prove overlap and aggregate both failures. Schedule exactly one repair only if verification can run again. Commit, flush and recheck. Return the verified commit ID as the task output, separate from the check report.
5. Confirm a clean checkout, unchanged base and live head equal to the verified task output. Publish through an idempotent fake sink. Interrupt after the effect but before acknowledging it. Reconcile the receipt by operation key and finish without republishing.
6. Confirm one publication, no leaked reservations or slots and the expected launches. Repeat with no remaining iteration, an unsuccessful repair, exhausted application budget and a denied launch. None may publish.

Factory owns its queue, tracker logic, pricing policy, and storage schema. Cadre must support this scenario without embedding those application decisions.

## 9. Verification and release criteria

| Layer | Required evidence |
| --- | --- |
| Graph core | Virtual-time replay for priorities, multi-slot reservation, backoff, timeout, cancellation, nested recovery, and invalidation. Assert lane usage never exceeds capacity, grants settle once, and terminal runs emit no further work. |
| Persistence | Crash before save, after commit but before acknowledgement, during an effect, and after terminal save. Exercise conflicts, malformed snapshots, incompatible versions, native values in durable mode, and stale descendants. |
| Transport | Split and coalesced frames, negotiated limits, invalid envelopes, encoded size boundaries, escaped text, dual-stream output, slow and abandoned consumers, temporary saturation versus permanent stalls, terminal ordering, simultaneous cancel/complete, EOF and unexpected runtime exit. |
| Cross-language | Compare normalized actions, results, errors and snapshots. Resume a portable fixture from the other SDK, including a validated plan whose original agent and transcript are unavailable. Reject schema or workflow drift before reuse. |
| OS and workspace | Actual confinement on every supported OS, offline verification, isolated environment, descendant termination, branch preservation, Git integrity, and concurrent checkout attempts. |
| Agent | Run the same fake ACP scenarios in Rust and both installed SDKs. Compare validated outputs, execution reports, launch counts and transcript bytes. Verify recording failures preserve usage and never authorize replay. Record capabilities from opt-in live qualification separately. |
| Distribution | Rust formatting, clippy and workspace tests; generated schema drift check; Node build/typecheck/tests; Python tests; clean npm and wheel installs against matching binaries. Verify a mismatched binary fails at handshake. |

Measure cold startup, callback round trips, peak buffering under a slow consumer or storage writer, cancellation latency, checkpoint size and recording overhead on representative workflows. Record the baseline and investigate regressions. Do not substitute line counts for these measurements.

**Release rule:** ship only when a fresh consumer can install either SDK, consume a validated agent result independently of logging, run the reference workflow, interrupt it and recover without knowing the wire format or reimplementing graph semantics.
