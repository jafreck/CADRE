# Workflows in Node.js and Python

Start with the [two-task examples](../README.md#install-the-candidates).

## Shared scheduling

Sessions start with one `default` callback slot. To add a `work` lane, use
`await Session.open({ lanes: { default: 1, work: 4 } })` in Node or
`Session(lanes={"default": 1, "work": 4})` in Python. Select a lane and
weight in the fourth argument of `task` or with `Task` keyword arguments.
Weights estimate remaining work, not the number of slots a callback needs.
`await session.plan(tasks)` returns a topological `order` and critical-path
`tails` without invoking callbacks. Run priority takes precedence over
weighted tails; high-priority runs can starve other work. Priority does not
preempt callbacks already running.

Each session supports up to 64 concurrent runs and 64 callback slots across
all lanes. An expanded graph contains 1 to 1024 tasks. Each task ID must be
1 to 64 UTF-8 bytes.

`await run.pause()` stops new grants without cancelling active work.
`await run.resume()` resumes scheduling within the same session. To cancel
in Node, pass `{ signal: controller.signal }` to `start` and call
`controller.abort()`; callbacks should observe `ctx.signal`. In Python
use `await run.cancel()` and let `asyncio.CancelledError` propagate after
cleanup. Cancellation removes waiters, but running callbacks keep their
slots until they settle or the session ends. Closing a session cannot stop
arbitrary host code. Runtime loss fails outstanding work without replay.

`expand(id, source, build)` returns a task whose value is a map keyed by
child ID. `source` is a scheduled manifest task. Its synchronous, pure
builder returns a list of tasks with unique IDs across the run and
dependencies on the source or one another. Nest expansions up to 16 levels.
Rust validates the whole graph before granting any child. On restart it
checks the rebuilt definitions against the checkpoint without rerunning
committed discovery. See [Node](../node/review-d.ts) and
[Python](../python/review_d.py) examples of weighted graphs and keyed results.

## Git workspaces

Use `Session.open({ repository, policy })` or `Session(repository=repo, policy=policy)`
with a writable [policy](execution.md#access-policy) whose `root` is a
dedicated, separate checkout parent. Use trusted local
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

Release the lease in a `finally` block with `await ctx.use(lease).release()`.
Cleanup remains available after cancellation. Cancellation can withdraw a
queued mutation, but a mutation that has already started must settle.
If a Python caller is cancelled while `commit`, `publish` or `prune` succeeds,
`WorkspaceCancelled.checkout` carries the resulting revision. Do not treat
cancellation or transport loss as proof that Git state is unchanged.

`diff()` lists paths changed between the lease's base and committed head;
the application decides whether those changes are allowed. `commit` checks
the expected head. Private commits remain at `refs/cadre/candidates/<sha>`
after release. `publish` updates a local, unchecked-out
branch only if its expected head still matches. It does not push. Release
or graceful shutdown removes private worktrees and preserves persistent
branches. `workspace.prune` requires a matching inactive checkout.
After abrupt loss, reconcile the actual checkout before resuming.

## Verification and repair

Pass `loops` to `session.start` independently of durability. A verification
body calls `await ctx.check(commands)` once per iteration, or uses
`ctx.use(lease).check` to bind the report to a clean Git revision. For a
leased group containing commands, Rust creates one private read-only checkout
of that commit. Ignored files and concurrent edits to the original checkout
cannot change the inputs, even for scratch builds. Policy-only groups need
no extra checkout. An unleased `ctx.check` has no Git revision guarantee.

Supply up to four parallel offline commands and optional application policy checks
(`policies`, each with `name` and an optional failure string). A group has
one to sixteen checks in all; policies alone are valid. `advisory` lists
zero-based indices (commands first, then policies) whose failures do not
block convergence. Pass these options in a second argument in Node and
as keywords in Python. Rust joins results in definition order and returns
`failures` separately from `advisories`. `commands` retains each status,
known exit code, service error and log reference in declaration order.
`VerificationError.verification` exposes the report on recording failure;
catching the exception cannot make that invocation succeed.
The check report determines convergence, not the body's return value.
You can return the verified Git head and read it via `ctx.output(verify)`;
returning `{"failures":[]}` without running a check fails the body.

Rust selects the next callback and exposes `ctx.iteration` and `ctx.failures`
in both modes. A loop has one repair callback and 1 to 8 iterations. Pass
`{ body: verify, repair: { id: "repair", run: fix }, maxIterations: 2 }` in Node
or `VerificationLoop(verify, "repair", fix, 2)` in Python. A repair is not a
task. It can flush metadata, but its return value is ignored and it does
not inherit replay safety from the check.

## Durability and recovery

Pass a workflow ID, application version, stable run key and async store:

- Node: `await session.start(tasks, { durable: { workflowId, version, runKey, store } })`
- Python: `await session.start(tasks, durable=Durability(workflow_id, version, run_key, store))`

The store loads the latest snapshot (absent only for a new key) and atomically saves against
an expected revision. Return the committed revision **after** commit or throw.
An identical replay at the head may return that revision; stale or competing
writes must fail. Each start supplies a unique writer ID so competing launches
cannot look like identical saves. See the example SQLite stores in
[Node](../node/fixture.ts) and [Python](../python/fixture.py).

[Rust](../src/checkpoint.rs) compares the full ordered definition and policies
instead of hashing them. Bump the version for changes inside callbacks. It
commits intent before invocation, and outputs before reuse or success. The
slot is reserved while launch intent commits; result saves release the slot
for other runs. A callback's `ctx.checkpoint` provides the attempt, metadata
and `flush()`. Metadata changes are visible locally at once and sent together
at flush or successful return. Await one flush at a time inside each callback.
Concurrent callbacks may have outstanding flushes, but only one save per
run can be in flight. Adjacent completions queued behind a save can share a
revision. Launch intents and explicit flushes keep individual revisions.
The session also bounds the combined encoded size of durable changes waiting
on writers by the snapshot budget. `PENDING_RESULTS_TOO_LARGE` stops the
affected run; reopen against the store and reconcile outstanding attempts.
Snapshots store leaf outputs once. Rust rebuilds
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
Exclude live writers and reconcile with an authoritative
system or use idempotency keys.

`Recovery.invalidate(task, revision)` takes a task reference. Rust clears that result and
its transitive consumers, retaining unrelated outputs and run-level metadata.
The change commits before dispatch. An uncertain effect blocks invalidation.
An interrupted replay-safe check can be invalidated without refunding spent
repairs. Use a **new run key** for a new execution, not a reset of an existing
run: this creates new operation keys and does not reconcile old effects.
IDs containing `/` are opaque.

Durable values are plain JSON, up to 48 nested containers per value or schema, with finite numbers,
safe integers, no negative zero, and no lossy conversions. Repeated
references to a mutable object become
independent copies both before and after restart. Budget for
the full snapshot including the definition and all retained values.
Adjust the [session budget](../README.md#configure-a-session) with
`snapshotBytes` in Node or `snapshot_bytes` in Python. Exceeding it fails the
save before dispatch. Restart with the same or larger budget. For data
not suited to in-memory JSON, persist it in application storage and return
a stable, content-identified reference, not a transcript path.
