# Cadre: simplified workflow runtime

One in-memory Rust scheduler, one slot per session, two host SDKs. This is the
post-Review C slice of the [implementation plan](docs/greenfield-rust-plan.md),
not a published package.

## Review C: implement, verify, repair, publish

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

1. A scan holds the first slot. Once it settles, the higher-priority
   implementation wins over the queued second scan. Factory reserves and
   settles each launch and flushes `lastGoodCommitSha` after committing.
2. The host exits inside verification after a committed flush. A new session
   reopens the branch at that exact head and invalidates the interrupted,
   replay-safe check, retaining the implementation.
3. Two read-only commands rendezvous using file locks, so sequential execution
   cannot pass. Both failures reach one repair callback. Rust runs the pair
   again after the repair commit and admits publication only after convergence.
4. The application checks the live base and head, then exits after inserting
   the fake publication but before acknowledging it. On restart, it reconciles
   the operation key against the sink instead of publishing again.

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
Use `session.workspace.checkout`, `inspect`, `commit`, `release` and `prune`.
Inside a callback, use `ctx.workspace` to bind operations to that invocation:
`await ctx.workspace.commit(message, head)` in Node and
`await ctx.workspace.commit(message, expected_head=head)` in Python.
One session owns one persistent linked checkout. The Linux
advisory lock covers the entire common Git directory, not just one branch;
other Git users are not forced to honor it. Short branch names use ASCII
letters, digits, hyphens and underscores. Resume requires the expected head.
Checkout validates the repository, branch, original base and ancestry.
Inspect again before publication. Git operations are exclusive and finish
before graceful teardown; after abrupt loss, reconcile the actual checkout.
Release, cancellation and EOF do not remove worktrees. Prune requires a
matching inactive checkout and uses Git's non-forced removal, retaining the branch.

Pass `loops` to `session.start` independently of durability. A verification
body calls `await ctx.check(commands)` once per iteration. The group contains
one to four commands, always offline and read-only. Rust joins them and
reports failures in command order. This typed result determines convergence,
not the body's return value. Factory returns the verified Git head and reads
it via `ctx.output(verify)`; an ordinary value like `{"failures":[]}` cannot
stand in for execution. A missing check fails the body.

Rust selects the next callback and exposes `ctx.iteration` and `ctx.failures`
in both modes. A loop has one repair callback and 1 to 8 iterations. A repair
does not inherit replay safety from the check. Factory owns budget policy and the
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
CPU or memory quota. Scratch mounts are capped at 64 MiB each for OS commands
and 512 MiB each for self-extracting tools.

Per-call `writable` and `network` may narrow the session grant. Network access
shares the host network, not an endpoint allowlist. Explicit `environment`
entries apply only to `/tool`; do not put secrets in arguments. `verify()` runs
an offline write, protected-path and route probe. Use `session.exec` or
`session.agent` directly, or `ctx.exec` and `ctx.agent` for invocation-scoped
cancellation. Await every scoped call. If a callback returns early, Rust
cancels and drains outstanding work before releasing the slot. That run fails;
the session remains usable. The Linux driver pins the namespace init before
exec so cancellation during startup does not orphan a process holding a pipe.

The handshake advertises chunk, capture and update limits. Each command
drains both pipes, retaining the first 64 KiB of each in chunks of up to
32 KiB. The four-process session cap, 32 updates of at most 8 KiB per turn
and independent input and output processing bound buffering. Consumers
must not block the host event loop. Event truncation does not discard usage.
The deadline defaults to 30 seconds (maximum five minutes), followed by at
most 250 ms of ACP cancellation grace and bounded teardown.

The Rust ACP v1 subset supports text prompts, capability checks and one-shot
permission decisions (deny by default, denial overrides allowance). The
[upstream transport](https://github.com/agentclientprotocol/rust-sdk/blob/main/src/agent-client-protocol/src/jsonrpc/transport_actor.rs)
uses an unbounded incoming channel. This driver instead bounds each frame
and each event queue. `token_usage` adds deltas; `usage_update.cumulativeUsage`
and final `usage` report totals, not additional consumption. Unknown counts
remain null. A 429 `retryAfterMs` cools the session's explicit `quotaKey` for
up to 60 seconds; nothing implicitly retries. Direct and scheduled jobs use
the same Rust admission policy. Up to 16 cooldown waiters retain their original
deadlines but hold no process slots. A running process retains its slot through
teardown. A check group must fit as a whole. This is separate from the one
graph callback slot.

### Separate provider qualification

```sh
PYTHONPATH=python python3 tests/qualify_copilot.py /absolute/path/to/copilot
```

On Linux x86-64, GitHub Copilot CLI 1.0.129 ran as `/tool --acp` in a fresh
read-only work directory. The opt-in check uses `COPILOT_OFFLINE=true`, an
explicit network grant and a controlled loopback OpenAI-compatible endpoint;
no GitHub credentials or live model subscription. Verified: ACP initialization,
session creation, model ID `cadre-local` requested at the endpoint, streamed
`CADRE_OK`, reported usage 10 input / 2 output, cancellation and teardown.
Live inference, vendor authentication, real-provider tool approval and billing
are unverified. The fake ACP peer independently exercises permission enforcement.

## Review A: run the same workflow twice

From the checkout root on Linux with stable Rust, Node.js 26 and Python 3.12:

```sh
cargo build --locked
node node/review-a.ts "$PWD/target/debug/cadre-runtime"
python3 python/review_a.py "$PWD/target/debug/cadre-runtime"
```

No runtime npm or Python dependencies. `make review-a` builds once, runs
[Node](node/review-a.ts) and [Python](python/review_a.py), and compares
`target/node.trace` and `target/python.trace` with the same
[expected trace](tests/review-a.txt) as the Rust virtual-clock test.

`build` holds the slot behind an explicit barrier. A background run (-1),
an urgent run (+1) and a waiter (+2) enter that same session. The waiter is
cancelled before the barrier opens. Neither preemption nor a sleep is needed:
urgent wins the next grant, `verify` (0) reads `build`'s 21 and returns 42,
then background runs. The trace logs actual callback entry and terminal results,
not submission order or a sorted event list.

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
`target/node-to-python.json` and `target/python-to-node.json`. Each case has
`beforeRestart` (the number of committed revisions), full `saves`, `launches`,
`effects`, `recovery` and `errors`. The ledger intentionally permits duplicates.
For `after-effect`, revision 1 records the launch, 2 adds `head=abc` while the
callback is running, and 3 commits the receipt `42` from reconciliation. There
is one launch and one effect. For `after-flush` the ledger is empty at restart:
the application authorizes a second launch with a new attempt ID.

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
at flush or successful return. Await one flush at a time inside the callback.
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
`Recovery.reset(revision)` clears all progress and metadata. Both commit before dispatch.
An unresolved attempt blocks reset and invalidation except for invalidating
the exact replay-safe interrupted task. IDs containing `/` are opaque.

## Boundary

- [Workflow state](src/workflow.rs) owns tasks, outputs, convergence, failures
  and repair history. Ephemeral and durable runs use the same transitions.
  The journal projects portable state at commit barriers; it never schedules.
- [`Scheduler::advance`](src/lib.rs) takes an input and monotonic time. Rust
  validates the graph, finds ready tasks, ranks them by run priority, longest
  remaining unit-cost path and enqueue order, and owns the single active grant.
  Strict priority can delay lower-priority work indefinitely. Cancellation removes
  waiters; running callbacks keep the grant until they settle or the session ends.
  [Process admission](src/admission.rs) owns capacity, cooldowns and deadlines;
  [runtime jobs](src/jobs.rs) own the I/O, not a second capacity counter.
- [`cadre-runtime serve`](src/main.rs) owns one scheduler and sequences its
  effects. A successful start yields a handle before any events. A response
  acknowledges an invocation; only the event stream dispatches or finishes work.
- [Node](node/src/cadre.ts) and [asyncio](python/cadre.py) launch one explicit
  binary per session, register callbacks by task ID and keep native values by
  invocation ID. `ctx.output(task)` only reads bindings supplied by Rust.
  IDs are opaque, not paths. Use the original typed task reference. Callback
  errors retain their local cause. AbortSignal and asyncio cancellation are
  cooperative; don't block the host event loop. Closing retires the session,
  not arbitrary user code. Runtime loss fails outstanding work without replay
  in that session.

The v1 `tasks` and `checkpoints` capabilities cover fail-fast task graphs
and bounded verification recovery.
There are at most 64 concurrent runs, 1 to 64 tasks per graph and 1 to 64 UTF-8 bytes
per task ID. Each request or event must fit in 64 KiB including the newline;
larger graphs are rejected, not chunked. Ephemeral outputs never cross the pipe.
Durable values are plain JSON, up to 48 nested containers, with finite numbers,
safe integers, no negative zero, and no lossy conversions. Full snapshots
including the definition are capped at 24 KiB to leave room for reload.
The generators preserve tagged unions and maps but not integer ranges; Rust
enforces the wire bounds. `cadre-runtime schema` prints the source schema.

## Development checks

```sh
npm ci --prefix node --ignore-scripts
make check
make review-c  # separate mandatory Linux gate; includes make native-check
make wire  # also requires uv; regenerates both checked-in wire modules
git diff --exit-code -- node/src/wire.ts python/wire.py
```

`make check` includes Reviews A and B, Rust formatting, Clippy, Rust and
pipe tests, TypeScript compilation, Pyright, and both SDK suites. The SDK tests
also use a [deliberately broken peer](tests/peer.py) for lifecycle faults.
The native gate also replays early callback return, a competing quota key
while four agents wait, and non-pair check groups in both SDKs. The dedicated
stdin reader, stdout writer and stall watchdog remain independent: a blocked
OS pipe must not prevent cancellation or keep a session alive indefinitely.
Review all changes relative to the clean starting commit `38769d0`, or
milestone 4.5 relative to Review C at `4e97c33`.
