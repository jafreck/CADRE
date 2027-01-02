# Developing Cadre

See the [application guide](../README.md) for supported usage. The
[implementation plan](greenfield-rust-plan.md) records the design and
review criteria; the checks below exercise the implementation.

## Development checks

From a clean checkout on Ubuntu 24.04 x86-64, install stable Rust with
rustfmt and Clippy, Git, Make, binutils, Node.js 26, Python 3.12 and uv.
For native and installed-package checks, also set up
[Linux confinement](execution.md#prerequisites).

```sh
npm ci --prefix node --ignore-scripts
make wire  # regenerate both checked-in wire modules
git diff --exit-code -- node/src/wire.ts python/cadre/wire.py
make review-d  # make check, review-c and migration
make release-check  # build target/packages and exercise both offline installations
```

For just the packages, run the `npm ci` step and `make release-check`.
`make packages` builds without exercising the installed SDKs.
The Makefile exports `CADRE_RUNTIME` to examples that explicitly opt into
the development executable; neither SDK reads that variable itself.

`make check` includes Reviews A and B, Rust formatting, Clippy, Rust and
pipe tests, TypeScript compilation, Pyright, and both SDK suites. The SDK tests
also use a [deliberately broken peer](../tests/peer.py) for lifecycle faults.

`make review-c` includes the mandatory `make native-check`, which fails
if confinement is unavailable. It exercises [one test peer](../tests/acp_peer.py)
through the Rust library, raw pipe, [Node](../node/native.ts) and
[Python](../python/native.py). Both SDKs cover early callback return,
a competing quota key while four agents wait, non-pair check groups,
service exit, complete command output beyond 70,000 bytes and a final
sentinel beyond 8 MiB of agent text.

[Packaging](../tools/package.py) builds one executable for both artifacts.
`protocol.json` is the matching generated wire schema, not an application
result schema. [Clean installation](../tests/distribution.py) compares the
installed binaries byte for byte, checks the schema and executable modes,
rejects an incompatible peer, type-checks the applications and runs them
outside the checkout without SDK sources. No test peer or provider ships
in the packages.

The [Cadre workflow](../.github/workflows/cadre.yml) keeps deterministic
SDK, confinement and installed-package checks separate from real provider
qualification. The Linux job stages `unqualified-packages` for one day.
The provider job reinstalls those packages without rebuilding the runtime.
Only after all three jobs pass does the release job publish those same
files as `cadre-linux-x64-gnu`. It does not publish to a registry.

## Runtime and SDK boundary

- [Workflow state](../src/workflow.rs) owns tasks, outputs, convergence, failures
  and repair history. Ephemeral and durable runs use the same transitions.
  The journal projects portable state at commit barriers; it never schedules.
- [`Scheduler::advance`](../src/lib.rs) takes an input and monotonic time. Rust
  validates the graph and ranks eligible work by run priority, weighted
  critical-path tail, node weight and stable enqueue order. It owns all grants.
  Strict priority can delay lower-priority work indefinitely. Cancellation removes
  waiters; running callbacks keep the grant until they settle or the session ends.
  [Process admission](../src/admission.rs) owns capacity, cooldowns and deadlines;
  [runtime jobs](../src/session/jobs.rs) own the I/O, not a second capacity counter.
- [`cadre-runtime serve`](../src/main.rs) starts a [session](../src/session.rs)
  that owns one scheduler and sequences its
  effects. A successful start yields a handle before any events. A response
  acknowledges an invocation; only the event stream dispatches or finishes work.
- [Node](../node/src/cadre.ts) and [asyncio](../python/cadre/__init__.py) launch one
  binary per session, register callbacks by task ID and keep native values by
  invocation ID. `ctx.output(task)` only reads bindings supplied by Rust.
  Callback errors retain their local cause.

The protocol 3 handshake negotiates capabilities, stream limits, pending
request budgets and the methods that need admission or reserved reply capacity.
Lease release uses control capacity even when new admissions are paused. The
64 KiB limit applies to **individual encoded frames**
including the newline. Larger logical messages use identified 32 KiB
chunks in both directions. Both SDKs wait for pipe capacity, reserve space
for replies and control requests, and reject new admissions under pressure.
The [transport](../src/session/transport.rs) keeps the stdin reader
independent of nonblocking output and rotates bulk replies one frame at a
time. Under pressure new admissions can receive `BUSY`; accepted results
are not dropped.
A writer stalled for five seconds fails the session. A run's terminal event
cannot overtake a scoped bulk reply. Ordinary native outputs stay in the host;
explicitly schema-constrained values also cross the pipe for validation.
The generators preserve tagged unions and maps but not integer ranges; Rust
enforces the wire bounds. `cadre-runtime schema` prints the source schema.

## Review A: run the same workflow twice

`make review-a` builds once, runs
[Node](../node/review-a.ts) and [Python](../python/review_a.py), and compares
`target/node.trace` and `target/python.trace` with the same
[expected trace](../tests/review-a.txt) as the Rust virtual-clock test.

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

The [crash harness](../tests/crash_matrix.py) starts the [Node](../node/review-b.ts)
and [Python](../python/review_b.py) examples as separate processes. Each opens a
fresh runtime. The only shared state is a temporary [SQLite database](../tests/store.sql).
The host exits abruptly before a transaction commits, after each commit but
before acknowledgement, inside an unfinished callback after `flush()`, or
after the external effect but before returning its result. Three further cases
roll back writes and require the first run to fail. Each case runs in both
directions.

The harness checks [expected revisions](../tests/review-b.txt) and writes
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

## Review C: plan, implement, verify, repair, publish

```sh
make review-c
```

The [harness](../tests/factory.py) runs [Node](../node/factory.ts) and
[Python](../python/factory.py) against disposable repositories and a SQLite
ledger. No real model, account, network connection or publication target
is needed. The agents are deterministic; the checkouts, commits, offline
commands, process deaths and restarts are real.

1. A scan holds the first slot. The higher-priority planner wins the next
   grant. Rust validates one fragmented [WorkPlan](../tests/work-plan.json)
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

`commit-gap` and `missing-receipt` interrupt implementation and repair
after Git advances but before the checkpoint catches up. The next host
reconciles the commit against the recorded intent, with or without a ledger
receipt. A conflicting receipt, unexpected commit or moved base must stop
recovery rather than repeat an edit or silently accept a different tree.

Inspect `target/factory-node.json` and `target/factory-python.json` for
revisions, confinement proofs, branch heads, invocation charges, both check
results and publication receipts. Each run also covers no remaining iteration,
failed repair, exhausted application budget and rejected launch. None may
publish. `target/process-tree.json` records the detached descendant lock
checks on explicit cancellation, stdin EOF and forced runtime exit. Child PIDs
are relative to the private PID namespace. The temporary Git repositories are
removed after validation; their commit IDs in these reports are not Cadre commits.

## Review D: two consumers, one runtime

```sh
make review-d
```

This repeats Reviews A, B and C, compares [Node](../node/review-d.ts) and
[Python](../python/review_d.py) grant and join traces, and exercises two ways
of recovering work. [Factory](../tests/factory.py) uses Cadre checkpoints.
The [migration example](../tests/migration.py) uses an application ledger and
Git revisions to construct fresh ephemeral graphs. Both use the public SDKs;
neither needs a private repository, live model or publication target.

The [Node migration](../node/migration.ts) and [Python migration](../python/migration.py)
alternate hosts after a replan and again for selective undo. They verify
the merged candidate privately before advancing the integration branch.
A verified receipt lets the next host reconcile an interruption on either
side of the branch update. A retained header and tokenizer survive replacing
the word counter. `target/migration.json`
contains the normalized grants and receipts; `target/scheduling-*.trace`
records the width, weighted tails and joins. The harness compares both
directions before writing the normalized record.

These examples demonstrate consumer contracts, not ports of the applications.
Factory still owns budgets, tracker rules and publication. RewriteAlmostAnything
still owns indexing, file ownership, semantic validation, merge order and
selective undo. The examples do not migrate either application's existing state.

## Provider qualification

After `make release-check`, exercise the staged packages without repeating
the deterministic examples:

```sh
python3 tests/distribution.py --providers-only \
  --copilot /absolute/path/to/copilot --agy /absolute/path/to/antigravity
```

Use the actual executables, not installers or shell wrappers. The
provider job checks the archive hashes before
running both. [Qualification](../tests/qualify.py) uses real ACP clients and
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

## Release baseline

One Linux x86-64 run of [the installed Python SDK](../tests/baseline.py)
measured 2.03 ms median process start through handshake (10 fresh sessions),
152 microseconds per one-task run (100 runs) and 253 ms from cancellation to
settlement of an uncooperative agent (3 runs, including 250 ms grace).
Factory's final compact checkpoint was 101,366 bytes. Five alternating trials
per mode took 26.6 ms without recording and 37.2 ms with a 631,980-byte
transcript.

The four-slot durable expansion of a 100,000-byte manifest into 320 trivial
leaves processed 238 leaves/s. The runtime peaked at 23,824 KiB RSS.
The store received 643 writes totaling 82,624,399 compact JSON bytes; the
last snapshot was 131,271 bytes. Queued completions can share a save, but
these short callbacks did not accumulate behind a writer. Full snapshots
still amplify writes. Each launch keeps its own revision because the
`writer:revision` pair identifies an attempt during reconciliation.

Repeat with `make release-check`. The separate
`cargo test --lib stalled_writer_fails -- --nocapture` scenario measures
queued transcript bytes, not process RSS or total log capacity. Timings are
descriptive, not portable pass thresholds.
