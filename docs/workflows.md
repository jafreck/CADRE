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
Rust validates the whole graph before granting any child. See
[Node](../tests/integration/scheduling/scheduling.ts) and
[Python](../tests/integration/scheduling/scheduling.py) examples of weighted graphs and keyed results.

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

Pass `loops` to `session.start`. A verification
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

Rust selects the next callback and exposes `ctx.attempt.iteration` and `ctx.failures`
in both languages. A loop has one repair callback and 1 to 8 iterations. Pass
`{ body: verify, repair: { id: "repair", run: fix }, maxIterations: 2 }` in Node
or `VerificationLoop(verify, "repair", fix, 2)` in Python. A repair is not a
task. Its return value is ignored; successful repair authorizes a new check.

## Attempt hooks

Both hooks are optional. These examples assume an application-provided
`ledger` and a unique `sessionKey` or `session_key` for this session.

```ts
await using session = await Session.open({
  async onBeforeAttempt(event) {
    await ledger.begin(sessionKey, event.invocation, event.task, event.callback);
  },
  async onAttemptCompleted(event) {
    await ledger.complete(sessionKey, event.invocation, event.output);
  },
});
```

```python
from cadre import Attempt, CompletedAttempt, Session

async def before(event: Attempt) -> None:
    await ledger.begin(session_key, event.invocation, event.task, event.callback)

async def completed(event: CompletedAttempt) -> None:
    await ledger.complete(session_key, event.invocation, event.output)

async with Session(on_before_attempt=before, on_attempt_completed=completed) as session:
    run = await session.start(tasks)
    outputs = await run.result()
```

The SDK awaits the before hook before entering a scheduled callback. Rust
waits for scoped operations to settle and validates the result before asking
the SDK to run the completion hook. Only after that hook succeeds can
dependents, expansion builders or the final result use the output. Throwing
or raising in either hook fails the run and preserves the local cause.
Hooks hold the callback slot. They can overlap across slots; don't wait on
work that requires the slot you're holding.

To distinguish concurrent runs of the same graph, pass `session.start(tasks,
{ context: issue })` or `session.start(tasks, context=issue)`. Both hooks and
`ctx.attempt.context` receive that same host object, including on retries,
repairs and expanded tasks. It is never sent to Rust or stored by Cadre.
`runSlot` / `run_slot` accepts the same option.

Each grant, including a retry or repair, has a fresh `invocation`. The event
and `ctx.attempt` identify the run (`handleId` / `handle_id`), logical `task`,
actual `callback`, `iteration` and optional `retry` feedback. For a generated
task, `parentExpansion` (Python: `parent_expansion`) is the ID passed to
the immediate `expand`, not its manifest task or an outer expansion.
Retries keep the same parent. Top-level tasks have no parent (`undefined`
in Node, `None` in Python). These IDs are
session-local, not stable idempotency keys. The completion event adds
`output`, a host value, not necessarily JSON. Treat native objects as
read-only. A repair has no output (`undefined` / `None`). A nonconverged
verification, failed attempt or cancelled callback need not produce a
completion. Builders, joins and direct session commands aren't callbacks.
Cancellation drains completion hooks already in progress without dispatching
dependents. Completion failures remain available on `run.hookErrors` /
`run.hook_errors` even when a sibling fails first. On cancellation they
are also chained as the cancellation's cause; Python `run.cancel()` raises
that cancellation rather than reporting a clean drain. Graceful session close
also waits for started completion hooks, within the five-second shutdown
deadline. A timeout fails close; session loss can interrupt a hook. Node
cannot forcibly stop an arbitrary promise, so bound external writes too.

### Observing outcomes

Use `onAttemptSettled` / `on_attempt_settled` for a synchronous notification
per retired grant. The event adds `status` (`success`, `failed`, `cancelled`,
`retrying` or `repairing`) and an optional `message` to the attempt identity.
`repairing` means the check failed and Rust scheduled a repair. That repair
has its own invocation. `retrying` includes the agent error code.
The observer cannot veto publication; exceptions are reported as Node warnings
or via the asyncio exception handler. Use the awaited hooks for required writes.
Shutdown reports outstanding grants as cancelled; transport loss can prevent
delivery. This is not a durable record of external effects.

## Restarting work

Every `start` creates a fresh in-memory run. Applications choose what facts
to persist, including intermediate progress, stable operation keys and spent
budgets. A start without a completion is **not proof an effect didn't happen**.
Check the actual Git head or publication sink, exclude competing writers,
then build a graph of the remaining valid work. Cadre never reads the
application's records or replays work after a restart.

The [Factory integration test](../tests/integration/factory/) shares an application
ledger across SDKs. The [migration test](../tests/integration/migration/) exercises
recovery without hooks. Run them with `make factory` and `make migration`.
