# Cadre: one Rust workflow runtime for Node.js and Python

Rust schedules work, validates agent responses and decides what can resume.
Applications supply callbacks, storage and policy. This branch builds **0.1.0
release candidates**, not a registry publication. See the
[implementation plan](docs/greenfield-rust-plan.md).

## Install the candidates

The qualified target is **Ubuntu 24.04, Linux x86-64, glibc 2.39**, with
`libgcc_s.so.1`, Node.js 26 or Python 3.12. Git workspaces need Git; commands
and agents need the [Linux confinement prerequisites](#linux-native-execution).
Other Linux distributions, musl, arm64, macOS and Windows are not qualified.

Download `cadre-linux-x64-gnu` from a passing Cadre Actions run, or build
with stable Rust, Node.js 26, Python 3.12, binutils and uv:

```sh
npm ci --prefix node --ignore-scripts
make release-check
```

Set `DIST` to the absolute path of the unpacked artifact or `target/packages`.
In a new application directory, install either SDK:

```sh
# Node: install the SDK and its exact-version platform dependency together.
npm install --offline --ignore-scripts "$DIST"/cadre-dev-*.tgz
node --input-type=module <<'JS'
import { Session } from "@cadre-dev/sdk";
await using session = await Session.open();
console.log(await session.runSlot(() => 42));
JS

# Python: the wheel already includes the same executable.
uv venv --python 3.12
uv pip install --offline "$DIST"/cadre_dev-*.whl
.venv/bin/python <<'PY'
import asyncio
from cadre import Session

async def answer(ctx):
    return 42

async def main():
    async with Session() as session:
        print(await session.run_slot(answer))

asyncio.run(main())
PY
```

`@cadre-dev/sdk` is ESM with TypeScript declarations. `cadre-dev` provides
the typed `cadre` package, not a native extension. Neither SDK downloads a
binary at startup or searches `PATH` or a build directory. Pass an absolute
path as the first argument for a development override. The examples use
`CADRE_RUNTIME` when set by Make; the SDKs themselves do not consult it.
Every session checks protocol compatibility before admitting work.

[Packaging](tools/package.py) builds one executable for both artifacts.
`protocol.json` is the matching generated wire schema, not an application
result schema. [Clean installation](tests/distribution.py) compares the
installed binaries byte for byte, checks the schema and executable modes,
rejects an incompatible peer, type-checks the applications and runs them
outside the checkout without SDK sources. No test peer or provider ships
in the packages.

## Review D: two consumers, one runtime

From a clean Linux checkout with the [native prerequisites](#linux-native-execution),
stable Rust, Node.js 26 and Python 3.12:

```sh
npm ci --prefix node --ignore-scripts
make review-d
```

This repeats Reviews A, B and C, compares [Node](node/review-d.ts) and
[Python](python/review_d.py) grant and join traces, and exercises two ways
of recovering work. [Factory](tests/factory.py) uses Cadre checkpoints.
The [migration example](tests/migration.py) uses an application ledger and
Git revisions to construct fresh ephemeral graphs. Both use the public SDKs;
neither needs a private repository, live model or publication target.

The [Node migration](node/migration.ts) and [Python migration](python/migration.py)
alternate hosts after a replan and again for selective undo. A retained header
and tokenizer survive replacing the word counter. `target/migration.json`
contains the normalized grants and receipts; `target/scheduling-*.trace`
records the width, weighted tails and joins. The harness compares both
directions before writing the normalized record.

**Breaking changes:** use the matching runtime and SDKs (Cadre protocol 2,
checkpoint schema 3). Earlier snapshots are not migrated. Resolve any
outstanding effects against the old ledger before starting a new execution.

These examples demonstrate consumer contracts, not ports of the applications.
Factory still owns budgets, tracker rules and publication. RewriteAlmostAnything
still owns indexing, file ownership, semantic validation, merge order and
selective undo. The examples do not migrate either application's existing state.

## Review C: plan, implement, verify, repair, publish

From the checkout root on Linux with stable Rust, Git, Node.js 26, Python 3.12
and the native prerequisites below:

```sh
make review-c
```

The [harness](tests/factory.py) runs [Node](node/factory.ts) and
[Python](python/factory.py) against disposable repositories and a SQLite
ledger. No real model, account, network connection or publication target
is needed. The agents are deterministic; the checkouts, commits, offline
commands, process deaths and restarts are real.

1. A scan holds the first slot. The higher-priority planner wins the next
   grant. Rust validates one fragmented [WorkPlan](tests/work-plan.json)
   with a 100,000-byte details field. Implementation reads the typed plan
   through `ctx.output`, edits the checkout and flushes `lastGoodCommitSha`
   after committing. Factory reserves and settles each launch.
2. The host exits inside verification after a committed flush. A new session
   reopens the branch at that exact head and invalidates the interrupted,
   replay-safe check, retaining the implementation.
3. An application diff guard and two offline commands check the candidate.
   The commands rendezvous using file locks, so sequential execution
   cannot pass. Both failures and their complete logs reach one repair callback. Rust runs the pair
   again after the repair commit and admits publication only after convergence.
4. The application checks the live base and head, then exits after inserting
   the fake publication but before acknowledging it. On restart, it reconciles
   the operation key against the sink instead of publishing again.

The `success` case runs in one language without recording. In `recorded`
the harness deletes the planner's private transcript after the first crash
and switches SDKs. The planner is unavailable on restart. Both directions
must restore the full plan and reach the same outcome: five settled calls,
two candidate commits and one publication. In `recorded` the local sink
also squashes the change and checks the published Git tree against the
verified revision after recovery. No credentials or actual PR are involved.

Inspect `target/factory-node.json` and `target/factory-python.json` for
revisions, confinement proofs, branch heads, invocation charges, both check
results and publication receipts. Each run also covers no remaining iteration,
failed repair, exhausted application budget and rejected launch. None may
publish. `target/process-tree.json` records the detached descendant lock
checks on explicit cancellation, stdin EOF and forced runtime exit. Child PIDs
are relative to the private PID namespace. The temporary Git repositories are
removed after validation; their commit IDs in these reports are not Cadre commits.

### Scope and ownership

Pass an optional third `repository` argument to the SDK session alongside a
writable policy with a dedicated, separate checkout parent. Use trusted local
Git repositories, not arbitrary uploaded Git metadata or configuration.
Use `session.workspace.checkout` for a persistent branch, including a name
such as `cadre/issue-42`. Resume with the expected head. For an isolated
copy of an authorized commit, use `session.workspace.privateCheckout`
in Node or `session.workspace.private_checkout` in Python. These copies
are read-only unless explicitly granted writes.

Use `session.use(lease)` for direct calls or `ctx.use(lease)` inside a
callback. The latter binds commands, agents, checks and Git operations to
the invocation. There is no implicit current checkout. Distinct checkouts
can run concurrently on one scheduler. A mutation waits for users of its
lease, not for unrelated commands. Advisory exclusion is for cooperating
sessions; it does not stop other Git users.

`diff()` lists paths changed between the lease's base and committed head;
the application decides whether those changes are allowed. `commit` checks
the expected head. Private commits remain at `refs/cadre/candidates/<sha>`
after release. `publish` updates a local, unchecked-out
branch only if its expected head still matches. It does not push. Release
or graceful shutdown removes private worktrees and preserves persistent
branches. `workspace.prune` requires a matching inactive checkout.
After abrupt loss, reconcile the actual checkout before resuming.

Pass `loops` to `session.start` independently of durability. A verification
body calls `await ctx.check(commands)` once per iteration, or uses
`ctx.use(lease).check` to bind the report to a clean Git revision. Rust
creates a private read-only checkout of that commit for the group. Ignored
files and concurrent edits to the original checkout cannot change the
inputs, even for scratch builds. This costs one extra checkout per group.
An unleased `ctx.check` has no Git revision guarantee. Supply
up to four parallel offline commands and optional application policy checks
(`policies`, each with `name` and an optional failure string). A group has
one to sixteen checks in all; policies alone are valid. `advisory` lists
zero-based indices (commands first, then policies) whose failures do not
block convergence. Pass these options in a second argument in Node and
as keywords in Python. Rust joins results in definition order and returns
`failures` separately from `advisories`. `commands` retains each status,
known exit code, service error and log reference in declaration order.
`VerificationError.verification` exposes the report on recording failure;
catching the exception cannot make that invocation succeed.
This typed result determines convergence,
not the body's return value. Factory returns the verified Git head and reads
it via `ctx.output(verify)`; an ordinary value like `{"failures":[]}` cannot
stand in for execution. A missing check fails the body.

Rust selects the next callback and exposes `ctx.iteration` and `ctx.failures`
in both modes. A loop has one repair callback and 1 to 8 iterations. Pass
`{ body: verify, repair: { id: "repair", run: fix }, maxIterations: 2 }` in Node
or `VerificationLoop(verify, "repair", fix, 2)` in Python. A repair is not a
task. It can flush metadata, but its return value is ignored and it does
not inherit replay safety from the check. Factory owns budget policy and the
idempotent sink. Unconfirmed transport outcomes must be reconciled, not
refunded or retried automatically.

## Linux native execution

`make native-check` requires Linux with user, mount, PID and network namespaces,
`openat2`, pidfds, `/usr/bin/bwrap` (tested with 0.9.0), `/usr/bin/python3` and a
merged `/usr`. This gate fails if confinement is unavailable. It exercises
[one test peer](tests/acp_peer.py) through the Rust library, raw pipe,
[Node](node/native.ts) and [Python](python/native.py).

On Ubuntu 24.04 with restricted unprivileged user namespaces, CI loads
`/usr/share/apparmor/extra-profiles/bwrap-userns-restrict` from
`apparmor-profiles` with `sudo apparmor_parser -r`. This allows bubblewrap
to set up the private loopback interface without disabling the host restriction
or granting capabilities to the sandboxed program.

Pass a `policy` to `Session.open(binary, policy)` or `Session(binary, policy)`.
`root` must be a dedicated canonical directory. No policy means no execution.
The defaults are read-only and offline. Relative `directory` selects a
subdirectory; the child sees only that directory at `/work`, OS runtime mounts,
private `/home` and `/tmp`, and optionally one application-supplied executable
at `/tool`. The driver pins mounts by descriptor, rejects symlinks and protects
the checkout's `.git` metadata. Use a clean workspace, not a directory containing
secrets, host sockets, nested mounts or untrusted hard links. The policy is not a
CPU or memory quota. Use `scratch: true` for a writable offline copy at
`/work` with the candidate mounted read-only at `/candidate`. Run a build
and its dependent test in the same invocation to share artifacts. Scratch
mounts are capped at 64 MiB each for ordinary OS commands and 512 MiB each
for scratch builds and self-extracting tools.

Grant named `inputs` and `toolchains` as maps of names to canonical paths
in the session policy. Each launch selects names explicitly using lists
with those same keys. Inputs appear under `/inputs/<name>` and toolchain
directories under `/tools/<name>` with their `bin` directories on `PATH`.
Both are read-only. Do not grant entire home directories or state trees.

Per-call `writable` and `network` may narrow the session grant. Network access
shares the host network, not an endpoint allowlist. Explicit `environment`
entries apply only to `/tool`; do not put secrets in arguments. `verify()` runs
an offline write, protected-path and route probe. Use `session.exec` or
`session.agent` directly, or `ctx.exec` and `ctx.agent` for invocation-scoped
cancellation. Await every scoped call. If a callback returns early, Rust
cancels and drains outstanding work before releasing the slot. That run fails;
the session remains usable. The Linux driver pins the namespace init before
exec so cancellation during startup does not orphan a process holding a pipe.

Each command drains both pipes, retaining the first 64 KiB of each as a
diagnostic preview with explicit truncation flags. For full binary output
grant a separate owner-only `commandDirectory` and set `log` to a fresh ID
on the launch. Only `<id>.command/{stdout,stderr}` is complete, never
`<id>.partial`. A required recording failure fails the operation even
for advisory checks. Grant a repair read-only access with `evidence: [id]`;
it sees `/evidence/<id>/{stdout,stderr}`, not the parent or agent transcripts.
The deadline defaults to 30 seconds (maximum one hour), followed by at
most 250 ms of ACP cancellation grace and bounded teardown.

The Rust ACP v1 subset supports text prompts, capability checks and one-shot
permission decisions (deny by default, denial overrides allowance). The
[upstream transport](https://github.com/agentclientprotocol/rust-sdk/blob/main/src/agent-client-protocol/src/jsonrpc/transport_actor.rs)
uses an unbounded incoming channel. This driver instead bounds each frame
and keeps the original bytes available to the recorder. `token_usage` adds deltas; `usage_update.cumulativeUsage`
and final `usage` report totals, not additional consumption. Unknown counts
remain null. A 429 `retryAfterMs` cools the session's explicit `quotaKey` for
up to 60 seconds; nothing implicitly retries. Direct and scheduled jobs use
the same Rust admission policy. Up to 16 cooldown waiters retain their original
deadlines but hold no process slots. A running process retains its slot through
teardown. A check group must fit as a whole. This is separate from the
graph callback lanes.

### Local verification services

Declare a service by name under `policy.services` with its `program` and
`args`. Select it on an offline command with `services: ["oracle"]`. Each
service must listen on `/services/<name>/socket` and write `READY` followed
by a newline to stdout. See [the example oracle](tests/oracle.py). The
command and selected services consume process capacity together, including
startup and teardown. A missing readiness signal, service exit or cancellation
must not be mistaken for a successful comparison.

This Linux integration uses private filesystem Unix sockets. It does not
expose arbitrary host ports or implement a host TCP forwarding service.
Use `scratch: true` to test build products without editing the candidate.
The native examples recover the final marker from a failed comparison after
70,000 bytes and exercise a service that exits during a check.

### Agent results and recording

Omit `output` for edit-only calls. Request complete text with
`{mode: "text", maxBytes: n}` or JSON with `{mode: "json", maxBytes: n, schema}`.
These options go alongside `prompt` in the second argument of `session.agent`
or `ctx.agent`. `maxBytes` is the application's UTF-8 budget for the full
final response. The session policy `maxResultBytes` defaults to 8 MiB;
raise it explicitly for larger workloads. The native examples verify
8 MiB plus one byte, including the final sentinel, across 257 frames.
No preview, prefix or best-effort substitute is accepted. Overflow,
ambiguous or malformed output, a refusal and token exhaustion fail the call.
`AgentError.execution` carries the available report, including usage,
recording status and the launch decision. Transport loss means the outcome
may be unknown. Never infer a refund or a retry from missing output.

`result.output` is the validated portable value. `result.decode(fn)` maps it
to a typed host value. Declare the **task's** output schema separately
(`task(id, fn, deps, { outputSchema: schema })` or `Task(id, fn, output_schema=schema)`) if
the contract should be checked on return, reconciliation and restore. It
may differ from the agent's schema when a callback transforms the result.
Without `$schema` Rust uses a reference-free JSON Schema Draft 7 subset: `type` (including
nullable unions), `const`, `enum`, `properties`, `required`, boolean
`additionalProperties`, one `items` schema, `minimum`, `maximum`,
`minLength`, `maxLength`, `minItems`, `maxItems`. Set `$schema` to
`https://json-schema.org/draft/2020-12/schema` for `oneOf`, `anyOf`,
local references to `$defs`, linear-time patterns, exclusive bounds and
annotations including `default`. Remote references, cycles and unsupported
constraints fail before launch. Rust does not coerce values or supply
defaults. The [role cases](tests/role-schemas.json) exercise eight
representative migration jobs in both SDKs.

An agent call never retries itself. For a callback that performs one
retry-safe agent call, opt in on the **task** with `retry` set to e.g.
`{ "infrastructure": 1, "corrections": 1, "delayMs": 100 }`. Let the
settled `AgentError` propagate after recording usage. Rust releases
the grant during backoff and supplies `ctx.retry` with the previous
code and separate counters on the next attempt. Each counter is limited
to eight retries. A rate limit consumes infrastructure budget; missing,
malformed or schema-invalid results consume correction budget. On restart
an unfinished retry waits the full recorded delay again (up to 60 seconds).
Choose a new prompt if needed and a fresh transcript ID per attempt. Do not opt in for a callback
that cannot be rerun safely. Transport loss with unknown effects, failed
recording and application exceptions do not authorize a retry.

Recording is independent. Grant a dedicated, owner-only `transcriptDirectory`
outside the workspace and runtime mounts in the session policy, then supply
`transcript: "unique_attempt_id"` per invocation (1-128 ASCII letters,
digits, `_` or `-`). Keep this directory private and on a local filesystem.
Each new mode-0600 file starts as `<id>.partial`. Only after teardown,
drain, sync and close does Rust publish `<id>.transcript` without replacement.
The application controls access, retention and deletion. These files may
contain credentials and private application data. They are not checkpoints.

Tail complete records at an offset or read the file later. The header is
`CADRE` followed by byte `0x01`. Each record contains a big-endian u64
sequence starting at zero, u8 channel (1 to agent, 2 from agent, 3 agent
stderr), big-endian u16 byte count, then the original bytes. Reassemble
each channel in order, including malformed frames and binary data.
There is no cumulative log cap or SDK progress subscription. The writer
queues up to 32 records of 8 KiB each. Storage failure or a two-second
writer stall fails that invocation, never silently drops records or retries.
A cancelled agent can still produce a complete log.

### Provider qualification

```sh
make packages
python3 tests/distribution.py --copilot /absolute/path/to/copilot --agy /absolute/path/to/antigravity
```

Use the actual executables, not installers or shell wrappers. The
[Linux job](.github/workflows/cadre.yml) checks the archive hashes before
running both. [Qualification](tests/qualify.py) uses real ACP clients and
controlled loopback model responses with no account credentials. The
network grant shares the host network, not a loopback-only allowlist.

| Linux x86-64 client | Qualified invocation and grants |
| --- | --- |
| GitHub Copilot CLI 1.0.129 | `/tool --acp` in a read-only workspace. `COPILOT_OFFLINE=true`, `COPILOT_MODEL=cadre-local`, `COPILOT_PROVIDER_BASE_URL` pointing to the local OpenAI-compatible endpoint. |
| Google Antigravity CLI (`agy`) 1.6.7 | `/tool acp --stdio --disable-telemetry --gemini-dir /work --app-data-dir agy` with a disposable writable profile at `/work/agy/settings.json` containing `{"modelProvider":"gemini"}`. Auto-update disabled, synthetic `GEMINI_API_KEY`, local `GOOGLE_GEMINI_BASE_URL`. The primary requests selected `gemini-4-neon`; title generation is separate. Never put this profile in a deliverable checkout. |

Both installed SDKs validate the same fragmented JSON answer with a 70,000-byte
field after misleading assistant JSON and a real file read. Recording off and
on produces the same result and reported turn usage (20 input, 4 output).
Cancellation between calls sends `session/cancel` and reaps the process.
Antigravity's cumulative `turnUsage` preserves the first 12 tokens; Copilot
did not report partial usage in that case, so it stays unknown, not zero.

For these exact versions or peers advertising `cadreFinalMessage`, Rust
requires a single identified assistant text message after the last tool
activity and `end_turn`. The same boundary supplies complete text or JSON
for validation, subject to the declared logical byte budget. Unqualified
versions cannot request this result convention. Provider login, live
inference, interactive approvals, billing and vendor-side model identity
are unverified. The shared test peer separately proves permission denials,
launch counts and byte-for-byte transcript fidelity including binary stderr.

## Review A: run the same workflow twice

From the checkout root on Linux with stable Rust, Node.js 26 and Python 3.12:

```sh
cargo build --locked
node node/review-a.ts "$PWD/target/debug/cadre-runtime"
python3 python/review_a.py "$PWD/target/debug/cadre-runtime"
```

No third-party SDK runtime dependencies. `make review-a` builds once, runs
[Node](node/review-a.ts) and [Python](python/review_a.py), and compares
`target/node.trace` and `target/python.trace` with the same
[expected trace](tests/review-a.txt) as the Rust virtual-clock test.

`build` holds the slot behind an explicit barrier. A background run (-1),
an urgent run (+1) and a waiter (+2) enter that same session. The waiter is
cancelled before the barrier opens. Neither preemption nor a sleep is needed:
urgent wins the next grant, `verify` (0) reads `build`'s 21 and returns 42,
then background runs. The trace logs actual callback entry and terminal results,
not submission order or a sorted event list.

### Shared scheduling

Sessions start with one `default` callback slot. Set `lanes` in the fourth
argument of `Session.open` in Node or as a keyword on `Session` in Python,
for example `{ "default": 1, "work": 4, "git": 1 }`. Select a lane and
weight in the fourth argument of `task` or with `Task` keyword arguments.
Weights estimate remaining work, not the number of slots a callback needs.
`await session.plan(tasks)` returns a topological `order` and critical-path
`tails` without invoking callbacks. `session.runSlot` / `session.run_slot`
runs an individual callback on that same scheduler, not a separate pool.

`expand(id, source, build)` returns a task whose value is a map keyed by
child ID. `source` is a scheduled manifest task. Its synchronous, pure
builder returns a list of tasks with unique IDs across the run and
dependencies on the source or one another. Nest expansions up to 16 levels.
Rust validates the whole graph before granting any child. On restart it
checks the rebuilt definitions against the checkpoint without rerunning
committed discovery. `run.pause()` stops new grants without cancelling
active work. `run.resume()` resumes scheduling within the same session.
`make scheduling` runs the [Node](node/review-d.ts) and
[Python](python/review_d.py) examples and compares their normalized traces.

## Review B: interrupt and recover across languages

```sh
make review-b
```

The [crash harness](tests/crash_matrix.py) starts the [Node](node/review-b.ts)
and [Python](python/review_b.py) examples as separate processes. Each opens a
fresh runtime. The only shared state is a temporary [SQLite database](tests/store.sql).
The host exits abruptly before a transaction commits, after each commit but
before acknowledgement, inside an unfinished callback after `flush()`, or
after the external effect but before returning its result. Three further cases
roll back writes and require the first run to fail. Each case runs in both
directions.

The harness checks [expected revisions](tests/review-b.txt) and writes
`target/node-to-python.json` and `target/python-to-node.json`. Each single-task case has
`beforeRestart` (the number of committed revisions), full `saves`, `launches`,
`effects`, `recovery` and `errors`. The ledger intentionally permits duplicates.
For `after-effect`, revision 1 records the launch, 2 adds `head=abc` while the
callback is running, and 3 commits the receipt `42` from reconciliation. There
is one launch and one effect. For `after-flush` the ledger is empty at restart:
the application authorizes a second launch with a new attempt ID.

`four-crash` starts four independent callbacks in one durable graph. All
four flush distinct metadata; two write receipts and the host exits before
any callback returns. The other SDK reconciles each outstanding attempt
against its exact revision. It completes the two receipted operations and
explicitly retries the other two. The final ledger must have four distinct
effects, not six, in either language direction.

### Durable contract

Pass `durable` to `session.start` with workflow ID, user version, stable run
key and an async store. Omit it for ephemeral native values. The store loads
the latest snapshot (absent only for a new key) and atomically saves against
an expected revision. Return the committed revision **after** commit or throw.
An identical replay at the head may return that revision; stale or competing
writes must fail. Each start supplies a unique writer ID so competing launches
cannot look like identical saves. SQLite and the fake ledger are test-only.

[Rust](src/checkpoint.rs) compares the full ordered definition and policies
instead of hashing them. Bump the version for changes inside callbacks. It
commits intent before invocation, and outputs before reuse or success. The
slot is reserved while launch intent commits; result saves release the slot
for other runs. A callback's `ctx.checkpoint` provides the attempt, metadata
and `flush()`. Metadata changes are visible locally at once and sent together
at flush or successful return. Await one flush at a time inside each callback.
Concurrent callbacks may have outstanding flushes, but only one save per
run can be in flight. Snapshots store leaf outputs once. Rust rebuilds
keyed joins from references on restore, without replaying completed work.
`attempts` and `failure` are independent. While draining after failure
or cancellation, Rust keeps valid sibling receipts and removes unlaunched
reservations. An unconfirmed effect remains uncertain even on a failed run.
Reconcile it first; the original failure still requires a separate decision.
Storage failure stops dispatch; reopen against the store rather than retrying
from memory.

An interrupted attempt surfaces as `UncertainAttempt` with the task, stable
operation key, attempt ID, revision and metadata. Rust will not replay it unless
the original definition marked it replay-safe or the application explicitly
supplies `Recovery.retry(error)`. `Recovery.complete(error, value)` supplies a
reconciled value without invoking the callback. The SDK copies the exact
attempt and revision from the error. **Effects are not exactly once.**
The demo can infer absence from its
ledger because the previous host is dead and the effect is the ledger insert.
Real applications must exclude live writers and reconcile with an authoritative
system or use idempotency keys.

`Recovery.invalidate(task, revision)` takes a task reference. Rust clears that result and
its transitive consumers, retaining unrelated outputs and run-level metadata.
The change commits before dispatch. An uncertain effect blocks invalidation.
An interrupted replay-safe check can be invalidated without refunding spent
repairs. Use a **new run key** for a new execution, not a reset of an existing
run: this creates new operation keys and does not reconcile old effects.
IDs containing `/` are opaque.

## Boundary

- [Workflow state](src/workflow.rs) owns tasks, outputs, convergence, failures
  and repair history. Ephemeral and durable runs use the same transitions.
  The journal projects portable state at commit barriers; it never schedules.
- [`Scheduler::advance`](src/lib.rs) takes an input and monotonic time. Rust
  validates the graph and ranks eligible work by run priority, weighted
  critical-path tail, node weight and stable enqueue order. It owns all grants.
  Strict priority can delay lower-priority work indefinitely. Cancellation removes
  waiters; running callbacks keep the grant until they settle or the session ends.
  [Process admission](src/admission.rs) owns capacity, cooldowns and deadlines;
  [runtime jobs](src/jobs.rs) own the I/O, not a second capacity counter.
- [`cadre-runtime serve`](src/main.rs) owns one scheduler and sequences its
  effects. A successful start yields a handle before any events. A response
  acknowledges an invocation; only the event stream dispatches or finishes work.
- [Node](node/src/cadre.ts) and [asyncio](python/cadre/__init__.py) launch one
  binary per session, register callbacks by task ID and keep native values by
  invocation ID. `ctx.output(task)` only reads bindings supplied by Rust.
  IDs are opaque, not paths. Use the original typed task reference. Callback
  errors retain their local cause. AbortSignal and asyncio cancellation are
  cooperative; don't block the host event loop. Closing retires the session,
  not arbitrary user code. Runtime loss fails outstanding work without replay
  in that session.

The `tasks` and `checkpoints` capabilities cover fail-fast task graphs
and bounded verification recovery.
There are at most 64 concurrent runs, 1 to 1024 tasks per expanded graph and 1 to 64 UTF-8 bytes
per task ID. The 64 KiB limit applies to **individual encoded frames**
including the newline. Larger logical messages use identified 32 KiB
chunks in both directions. Both SDKs wait for pipe capacity, reserve space
for replies and control requests, and reject new admissions under pressure.
A writer stalled for five seconds fails the session. A run's terminal event
cannot overtake a scoped bulk reply. Ordinary native outputs stay in the host;
explicitly schema-constrained values also cross the pipe for validation.
Durable values are plain JSON, up to 48 nested containers, with finite numbers,
safe integers, no negative zero, and no lossy conversions. Budget for
the full snapshot including the definition and all retained values.
The default is 8 MiB, adjustable via `snapshotBytes` in the fourth `Session.open` argument
in Node or `snapshot_bytes` in Python. Exceeding the budget fails the
save before dispatch. Restart with the same or larger budget. For data
not suited to in-memory JSON, persist it in application storage and return
a stable, content-identified reference, not a transcript path.
The generators preserve tagged unions and maps but not integer ranges; Rust
enforces the wire bounds. `cadre-runtime schema` prints the source schema.

## Development checks

```sh
npm ci --prefix node --ignore-scripts
make check
make review-c  # separate mandatory Linux gate; includes make native-check
make review-d  # all of the above plus application-led migration recovery
make wire  # also requires uv; regenerates both checked-in wire modules
git diff --exit-code -- node/src/wire.ts python/cadre/wire.py
make release-check  # pack and exercise both offline installations
```

`make check` includes Reviews A and B, Rust formatting, Clippy, Rust and
pipe tests, TypeScript compilation, Pyright, and both SDK suites. The SDK tests
also use a [deliberately broken peer](tests/peer.py) for lifecycle faults.
The native gate also replays early callback return, a competing quota key
while four agents wait, and non-pair check groups in both SDKs. The dedicated
stdin reader stays independent of nonblocking output. The writer rotates
bulk transfers one frame at a time. Under pressure new admissions can
receive `BUSY`; accepted results are not dropped. Five seconds without
write progress triggers session teardown, not a transparent restart.
Review all changes relative to the clean starting commit `38769d0`, or
milestone 5 relative to its design baseline `42d5c58`.

### Release baseline

One local Ubuntu 24.04 x86-64 run of [the installed Python SDK](tests/baseline.py)
measured 1.55 ms median process start through handshake (10 fresh sessions),
183 microseconds per one-task run (100 runs) and 253 ms from cancellation to
settlement of an uncooperative agent (3 runs, including 250 ms grace).
Factory's final compact checkpoint was 101,345 bytes. Five alternating trials
per mode on the audit peer took 26.7 ms without recording and 32.5 ms with a
631,980-byte transcript. A deliberately blocked storage worker filled its
queue at 262,144 payload bytes, not a limit on total log length. This measures
queued data, not process RSS. Repeat with `make release-check` and
`cargo test --lib stalled_writer_fails -- --nocapture`; timings are descriptive,
not portable pass thresholds.
