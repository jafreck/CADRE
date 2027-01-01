# Cadre: Review B

One in-memory Rust scheduler, one slot per session, two host SDKs. This is the
durability slice of the [implementation plan](docs/greenfield-rust-plan.md),
not a published package. No agents, workspaces or sandbox.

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
supplies a `retry` decision. A `complete` decision supplies a reconciled value
without invoking the callback. Both decisions must name the exact attempt and
revision. **Effects are not exactly once.** The demo can infer absence from its
ledger because the previous host is dead and the effect is the ledger insert.
Real applications must exclude live writers and reconcile with an authoritative
system or use idempotency keys.

`invalidate` names a revision and exact task ID. Rust clears that result and
its transitive consumers, retaining unrelated outputs and run-level metadata.
`reset` clears all progress and metadata. Both require resolved attempts and
commit before dispatch. IDs containing `/` are still opaque; there are no
composite nodes in this slice.

## Boundary

- [`Scheduler::advance`](src/lib.rs) takes an input and monotonic time. Rust
  validates the graph, finds ready tasks, ranks them by run priority, longest
  remaining unit-cost path and enqueue order, and owns the single active grant.
  Strict priority can delay lower-priority work indefinitely. Cancellation removes
  waiters; running callbacks keep the grant until they settle or the session ends.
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

The v1 `tasks` and `checkpoints` capabilities cover flat, fail-fast graphs.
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
make wire  # also requires uv; regenerates both checked-in wire modules
git diff --exit-code -- node/src/wire.ts python/wire.py
```

`make check` includes both demonstrations, Rust formatting, Clippy, Rust and
pipe tests, TypeScript compilation, Pyright, and both SDK suites. The SDK tests
also use a [deliberately broken peer](tests/peer.py) for lifecycle faults.
Review all changes relative to the clean starting commit `38769d0` or just
milestone 2 relative to Review A at `a8a0f59`.
