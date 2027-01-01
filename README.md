# Cadre: Review A

One in-memory Rust scheduler, one slot per session, two host SDKs. This is the
first vertical slice of the [implementation plan](docs/greenfield-rust-plan.md),
not a published package. No persistence, agents, workspaces or sandbox.

## Run the same workflow twice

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
  not arbitrary user code. Runtime loss fails outstanding work without replay.

The v1 `tasks` capability covers flat, fail-fast, single-attempt graphs only.
There are at most 64 concurrent runs, 1–64 tasks per graph and 1–64 UTF-8 bytes
per task ID. Each request or event must fit in 64 KiB including the newline;
larger graphs are rejected, not chunked. Task outputs never cross the pipe.
The generators preserve tagged unions and maps but not integer ranges; Rust
enforces the wire bounds. `cadre-runtime schema` prints the source schema.

## Development checks

```sh
npm ci --prefix node --ignore-scripts
make check
make wire  # also requires uv; regenerates both checked-in wire modules
git diff --exit-code -- node/src/wire.ts python/wire.py
```

`make check` includes the trace comparison, Rust formatting, Clippy, Rust and
pipe tests, TypeScript compilation, Pyright, and both SDK suites. The SDK tests
also use a [deliberately broken peer](tests/peer.py) for lifecycle faults.
Review implementation changes relative to the clean starting commit `38769d0`.
