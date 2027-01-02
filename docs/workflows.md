# Workflows in Rust, Node.js and Python

Start with the [two-task examples](../README.md).

## Rust applications

Build a `Graph` once and start it as often as needed. Each run has separate
outputs, scopes and attempt IDs. Use `graph.depends_on(consumer, source)` or
`graph.chain([source.id(), consumer.id()])` for dependencies between unlike
types. A callback can read only its declared inputs. Use `session.plan(&graph)`
to inspect the submitted graph without running user code.

```rust
use cadre::{Graph, RunOptions, Session};

let session = Session::builder().lane("work", 4).open().await?;
let mut graph = Graph::new();
let files = graph.task("files", |_| async { Ok(vec!["a", "bb", "a"]) });
graph.lane(files, "work").weight(files, 2);
let sizes = graph.map("sizes", files, |&file, _, _| async move { Ok(file.len()) });
let options = RunOptions::default().priority(1).context("request-1");
let run = session.start_with(&graph, options).await?;
let results = run.result().await?.output(sizes)?;
assert_eq!(*results[1], 2);
session.close().await?;
```

Tasks are reusable `Fn` closures returning `Send` futures and `cadre::Result<T>`.
Move owned state into closures and clone shared handles for each future.
Outputs must be `Send + Sync + 'static`. `graph.output_schema(task, schema)`
adds serialization and validation before publication. `map` produces ordered
`Vec<Arc<T>>` values; `expand` returns `Outputs` with `get::<T>(name)` for
dynamic children. See [scheduling](../tests/integration/scheduling/scheduling.rs)
and [branch, map and bounded loops](../tests/integration/control-flow/control_flow.rs).

For a single callback use `session.run_slot`. `run.pause()` and `run.resume()`
control new grants; `run.cancel()` requests cancellation, and `run.result()`
waits for settlement. Cancellation drops the active callback future and drains
its scoped operations. It cannot stop blocking host code or independent tasks
you spawn. Dropping a run handle does not cancel it. Await `session.close()`
before shutting down Tokio.

The builder accepts `on_before_attempt`, `on_attempt_completed` and
`on_attempt_settled` with the [same publication rules](#attempt-hooks).
Read `ctx.attempt().context::<T>()` with the type supplied to `RunOptions`,
or `event.output::<T>()` in a completion hook. `run.hook_errors()` retains
completion errors even after cancellation. Use `Error::application` to
preserve an application error as the cause.

Use `Session::builder().policy(policy).repository(repo)` for managed Git
workspaces. Acquire via `session.workspace().checkout(...)` or `private_checkout`,
bind operations with `ctx.use_lease(&checkout)`, then await
`session.use_lease(&checkout).release()`. `graph.verify(body, repair_id, limit, repair)`
uses the actual `ctx.check(...)` report to determine convergence. See the
[Factory application](../tests/integration/factory/factory.rs) for scoped agents,
verification, repair and application-owned restart decisions.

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
builder returns a list of tasks with unique IDs in the enclosing scope and
dependencies on the source or one another. Nest expansions up to 16 levels.
Rust validates the whole graph before granting any child. See
[Node](../tests/integration/scheduling/scheduling.ts) and
[Python](../tests/integration/scheduling/scheduling.py) examples of weighted graphs and keyed results.

## Control flow

The four primitives are `task`, `branch`, `loop` and `expand`. Python also
accepts `Task(...)`. Use the same `session.start` for the whole graph.
Rust schedules all children on the session's lanes. Waiting for a subgraph
does not take a callback slot, so a single slot is enough.

```ts
const files = task("files", () => ["a", "b", "a"]);
const sizes = map("sizes", files, name => name.length);
const edit = task("edit", ctx => ctx.attempt.iteration);
const check = task("check", ctx => ctx.output(edit) === 2);
const fix = loop("fix", chain(edit, check), {
  maxIterations: 2, until: state => state.previous?.check === true,
  requireConvergence: true,
});
const choose = branch("choose", ctx => ctx.output(sizes).length ? "edit" : null,
  { edit: [fix] }, [sizes]);
const run = await session.start([files, sizes, choose]);
console.log((await run.result).output(choose)); // selected: "edit", outputs.fix.reason: "until"
```

The same control decisions in Python, using async `discover`, `size(name,
index, ctx)`, `edit_file` and `check_edit` callbacks:

```python
files = cadre.task("files", discover)
sizes = cadre.map("sizes", files, size)
edit = cadre.task("edit", edit_file)
check = cadre.task("check", check_edit)
fix = cadre.loop("fix", cadre.chain(edit, check), max_iterations=2,
                 until=lambda state: state.previous is not None and state.previous["check"] is True,
                 require_convergence=True)
choose = cadre.branch("choose", lambda ctx: "edit" if ctx.output(sizes) else None,
                      {"edit": [fix]}, [sizes])
run = await session.start([files, sizes, choose])
print((await run.result()).output(choose))
```

See the complete [Node](../tests/integration/control-flow/control-flow.ts) and
[Python](../tests/integration/control-flow/control_flow.py) programs. These
checks are application predicates, not proof of a verified Git revision.

- `branch` calls the selector once. A name selects a case; booleans select
  `then`/`else`. An unknown case fails the run. `null`/`None` skips with
  `selected` null and empty `outputs`. A selected empty graph retains its name.
  No callback or hook runs for unselected cases.
- `loop` takes a fixed task list or a synchronous factory receiving `state`.
  Set `maxIterations`/`max_iterations` from 1 to 4,294,967,294. The final
  decision needs one more iteration number. `while`/`while_` can stop
  before the first body. `until` tests each successful body, including the
  last, before the next precondition. `state.iteration` starts at 1 and
  `state.previous` holds the latest successful outputs, including the current
  body during `until`. Pass dependencies in the loop options to read them
  with `state.output(task)`. The result has successful `iterations` keyed by
  local task ID within each round and a `reason`: `while`, `until` or
  `exhausted`. `requireConvergence`/`require_convergence` turns exhaustion
  into failure.
- `recover(ctx, cause)` is an optional scheduled callback for a failed body
  with a remaining iteration. Rust cancels and drains unfinished siblings
  before recovery. A successful recovery permits the next body; the failed
  round counts against the bound but is not a result. Recovery cannot undo
  effects or completed hooks. Cancellation, builder errors and hook failures
  do not request recovery. Agent retries stay in the same iteration.

Selectors, predicates and builders are synchronous host code. Keep them pure;
use tasks for I/O. `plan` reports only the submitted graph and its estimates,
without running these functions. Every branch case, loop body, recovery and
map gets its own numeric `attempt.scope` (root `0`); IDs can repeat across
scopes but cannot shadow imported dependencies. Declare imported dependencies
on the composite and on the child reading them. A plain expansion shares its
enclosing scope. Read scoped outputs via the composite, not the root view.
The 1,024-node limit includes all generated tasks across all rounds, even
discarded ones. Composite nesting is limited to 16 levels. Keep retained
native outputs small; the node bound is not a byte limit.

### SDK helpers

`chain(a, b, c)` adds sequential edges and preserves existing dependencies
and original task references without mutating the originals. `map` (Python:
`cadre.map`) expands a sequence into independent `(item, index, ctx)` callbacks.
Results preserve input order and duplicates; empty input yields `[]`.
Use `expand` instead for dependencies between children or named results.

`agentTask(id, launch, agent)` / `agent_task` returns the full agent result
with usage, decoding and opt-in retries. `commandTask(id, launch)` /
`command_task` returns the execution report, streams and any log reference.
A nonzero exit **does not throw**. Inspect `report.status` and `exitCode`
before treating a command as successful. Both helpers are ordinary tasks
and use the invocation's cancellation and policy.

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

On a resumed lease, `status()` returns `changes` with staged, unstaged and
untracked paths relative to the checkout (renames appear as delete/add).
Ignored paths are excluded. Git output must fit 64 KiB and be UTF-8; errors
are not partial lists. On writable leases `discard(expected_head)` explicitly
removes non-ignored untracked files and restores index and tracked edits to
that same HEAD. It does not rewind a branch or remove ignored setup files.
Conflicting ignored paths can prevent recovery. Use the pre-discard ignore
rules; re-inspect after any failure, since filesystem changes are not atomic.
Exclude competing writers even at the same head. Python takes `expected_head`
by keyword.

For a durable commit intent, `stage(expected_head)` stages all changes as
`commit` would and returns `staged_tree` (`stagedTree` in Node). Persist this
tree ID and the parent, then use `commit_if_tree(message, parent, tree)` in
Rust, `commit(message, parent, tree)` in Node or `commit(message,
expected_head=parent, expected_tree=tree)` in Python. A mismatch can leave
the new changes staged but never advances HEAD. After interruption, compare
the trusted repository ref, parent, tree and operation identity before
adopting a commit. Cadre does not persist intents.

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
in both languages. A loop has one repair callback and an application-selected
positive iteration bound, as for general loops. Pass
`{ body: verify, repair: { id: "repair", run: fix }, maxIterations: 2 }` in Node
or `VerificationLoop(verify, "repair", fix, 2)` in Python. A repair is not a
task. Its return value is ignored; successful repair authorizes a new check.
Repairs use the body's lane by default. To schedule them alongside other
agents, configure an `agent` lane and call `graph.repair_lane(verify, "agent")`
after `graph.verify` in Rust, set `repair.lane` in Node or pass
`repair_lane="agent"` to `VerificationLoop` in Python. A waiting repair
does not hold the verification lane. Process capacity remains separate.

Rust applications can validate configuration against `cadre::MAX_ITERATIONS`,
`MAX_RETRIES`, `MAX_TASKS`, `MAX_CHECKS` and `PROCESS_LIMIT` before starting
work. A repair budget must be **less than** `MAX_ITERATIONS` because the
first check counts as a round. Count each command and its selected services
against `PROCESS_LIMIT`, but only commands and policies against `MAX_CHECKS`.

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
