# Developing Cadre

See the [application guide](../README.md) for supported usage.

## Development checks

From a clean checkout on Ubuntu 24.04 x86-64, install stable Rust with
rustfmt and Clippy, Git, Make, binutils, Node.js 26, Python 3.12 and uv.
For native and installed-package checks, also set up
[Linux confinement](execution.md#prerequisites).

```sh
npm ci --prefix node --ignore-scripts
make wire  # regenerate both checked-in wire modules
git diff --exit-code -- node/src/wire.ts python/cadre/wire.py
make integration  # make check, factory and migration
make release-check  # build target/packages and exercise both offline installations
```

For just the packages, run the `npm ci` step and `make release-check`.
`make packages` builds without exercising the installed SDKs.
The [standalone examples](../examples/) use installed packages. The paired
integration scenarios live in `tests/integration/`, with shared test data and
peers in `tests/fixtures/`. For source runs, Make links the Node SDK under
`tests/node_modules/`, sets `PYTHONPATH` for Python and exports `CADRE_RUNTIME`
to scenarios that opt into the development executable. Neither SDK reads that
variable itself. Clean-install checks run without the link or these variables.

`make control-flow` compares all three SDKs' discovery, ordered map, branch,
bounded edit/check loop and result-consumption traces with one and three
slots. Both the selected and skipped paths also run from installed archives.

`make check` includes scheduling and control-flow demonstrations, Rust formatting, Clippy, Rust and
pipe tests, TypeScript compilation, Pyright, and all three SDK suites.
[An external Cargo project](../tests/rust_application.py) consumes the public
`cadre` path dependency without a runtime executable. The subprocess SDK tests
also use a [deliberately broken peer](../tests/fixtures/peer.py) for lifecycle faults.

`make factory` includes the mandatory `make native-check`, which fails
if confinement is unavailable. It exercises [one test peer](../tests/fixtures/acp_peer.py)
through the Rust library, raw pipe, [Node](../tests/integration/native/native.ts) and
[Python](../tests/integration/native/native.py). Both SDKs cover early callback return,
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
files as `cadre-linux-x64-gnu`. Branch and PR runs never publish to a registry.
The required `build-and-test` check passes only when the Linux release
candidate and the full [native qualification](native-feasibility.md) matrix
succeed. The same gate applies before tag publication.

## Release gates

The workspace package in `Cargo.toml` supplies the version for both Rust crates, exact npm platform
dependencies and wheels (`0.1.0-rc.1` becomes `0.1.0rc1`). Native builds
produce `SHA256SUMS` and `provenance.json` in addition to the archives and
protocol. A build manifest is not qualification. `--callbacks-only` checks
installation without confinement and cannot promote an artifact.

Only a protected `v<version>` tag can promote. The native workflow requires
the installed desktop suite on branches, PRs and tags. A failing native
job blocks publication. Confirm minimum systems, signing and notarization before
signing and testing the final binaries. Never sign or rebuild after testing.

Before enabling publishing, configure protected tags, required reviewers
on the `cadre-release` environment, and trusted publishing for `cadre.yml`
in that environment on npm (SDK and all four runtimes) and PyPI (`cadre-dev`).
Do not store registry tokens. Rehearse a prerelease first. Approvers must
review the full matrix, an authorized cost-bounded live provider run and
a downstream port with real ledger reconciliation. Loopback qualification,
Factory and Migration are not that evidence. Set environment variable
`CADRE_QUALIFIED_SHA` to the exact approved commit only after this review.

For a local, read-only rehearsal, download the four `cadre-<target>`
artifact directories into `target/promotion/` on the release revision and
run `python3 -m tools.promote`. The job checks commit, cleanliness, version,
checksums and identical SDK and protocol bytes. It promotes runtime packages
before the SDK (`next` for prereleases, `latest` otherwise), then wheels.
Rerun only failed jobs with the original artifacts: existing registry files
must match their digest. New registry installs exercise both SDKs on every
target. Only then attach the tested archives, checksums, provenance, schema
and release notes to the GitHub release. Roll back by moving the npm dist-tag
to a known good version and yanking affected PyPI files. Never overwrite a
version or move a release Git tag.

## Runtime and SDK boundary

- [Workflow state](../runtime/src/workflow.rs) owns tasks, output references,
  convergence and the current repair round for each live run. A successful loop
  body requests only the postcondition. Rust handles exhaustion before requesting
  another body. It schedules recovery directly with the failed invocation ID
  and parent bindings; the SDK supplies the native exception. Verification uses
  the same round and recovery limits, but only a runtime check can establish convergence.
- [`Scheduler::advance`](../runtime/src/lib.rs) takes an input and monotonic time. Rust
  validates the graph and ranks eligible work by run priority, weighted
  critical-path tail, node weight and stable enqueue order. It owns all grants.
  Strict priority can delay lower-priority work indefinitely. Cancellation removes
  waiters; running callbacks keep the grant until they settle or the session ends.
  [Process admission](../runtime/src/admission.rs) owns capacity, cooldowns and deadlines;
  [runtime jobs](../runtime/src/session/jobs.rs) own the I/O, not a second capacity counter.
- Commands, ACP agents and services use the same [execution pipeline](../runtime/src/execution/pipeline.rs).
  It selects grants, constructs the child environment and checks cancellation
  before releasing a prepared launch. Only one backend is compiled:
  [Linux](../runtime/src/execution/linux.rs), [macOS](../runtime/src/execution/macos.rs)
  or [Windows](../runtime/src/execution/windows.rs). The backend owns OS
  confinement and tree teardown. [Settlement](../runtime/src/execution/settlement.rs)
  drains pipes before a recording can be published or a slot reused.
- The [session engine](../runtime/src/session/engine.rs) owns one scheduler
  and sequences its effects. The [Rust SDK](../rust/src/lib.rs) sends typed
  commands directly to it. A [Tokio driver](../rust/src/driver.rs) dispatches
  callbacks and hooks separately from the engine, retaining native outputs
  by invocation. No protocol handshake or subprocess is involved.
- [`cadre-runtime serve`](../runtime/src/main.rs) starts the [pipe adapter](../runtime/src/session.rs)
  for the same engine. A successful start yields a handle before any events. A response
  acknowledges an invocation; only the event stream dispatches or finishes work.
- The [Node](../node/src/cadre.ts) and [Python](../python/cadre/__init__.py)
  sessions expose the public API. Their transports ([Node](../node/src/transport.ts),
  [Python](../python/cadre/transport.py)) manage the subprocess, bounded pipe
  and reply routing. Run handlers ([Node](../node/src/run.ts), [Python](../python/cadre/run.py))
  dispatch callbacks and hooks, preserve local causes and keep native values by
  invocation ID. `ctx.output(task)` only reads bindings supplied by Rust.

The protocol 5 handshake requires `controlFlow` and negotiates stream limits, pending
request budgets and the methods that need admission or reserved reply capacity.
Lease release uses control capacity even when new admissions are paused. The
64 KiB limit applies to **individual encoded frames**
including the newline. Larger logical messages use identified 32 KiB
chunks in both directions. Both SDKs wait for pipe capacity and reserve space
for replies and control requests. The runtime advertises default and maximum
launch timeouts. SDKs bound their wait by the shortest command deadline and
send `admissionMs` so Rust charges that wait once against every launch.
The [transport](../runtime/src/session/transport.rs) keeps the stdin reader
independent of nonblocking output and rotates bulk replies one frame at a
time. The SDKs wait for room in the admission window, sized for the
configured callbacks and processes plus 64 requests. Cancellation, lease
release and callback replies bypass that wait. Pipe clients assign fresh
request IDs after waiting so control traffic can overtake an admission.
Raw clients exceeding the negotiated window can receive `BUSY`; accepted
results are not dropped.
A writer stalled for five seconds fails the session. A run's terminal event
cannot overtake a scoped bulk reply. Ordinary native outputs stay in the host;
explicitly schema-constrained values also cross the pipe for validation.
The generators preserve tagged unions and maps but not integer ranges; Rust
enforces the wire bounds. `cadre-runtime schema` prints the source schema.

For runs with a completion hook, `graph.start` sets `awaitCompletion`.
After `graph.respond`, Rust checks scoped jobs, verification and any output
schema before emitting `attemptCompleted`. This retires the invocation's
ability to launch work but holds its slot. `graph.acknowledge` either
publishes the reference or fails the run. An unhooked run has no additional
round trip. The SDK awaits the before hook locally when handling `invoke`.

## SDK parity: run the same workflow in three languages

`make sdk-parity` runs [Rust](../tests/integration/sdk-parity/sdk_parity.rs),
[Node](../tests/integration/sdk-parity/sdk-parity.ts) and [Python](../tests/integration/sdk-parity/sdk_parity.py), and compares
`target/rust.trace`, `target/node.trace` and `target/python.trace` with the same
[expected trace](../tests/integration/sdk-parity/sdk-parity.txt) as the Rust virtual-clock test.

`build` holds the slot behind an explicit barrier. A background run (-1),
an urgent run (+1) and a waiter (+2) enter that same session. The waiter is
cancelled before the barrier opens. Neither preemption nor a sleep is needed:
urgent wins the next grant, `verify` (0) reads `build`'s 21 and returns 42,
then background runs. The trace logs actual callback entry and terminal results,
not submission order or a sorted event list.

## Factory: plan, implement, verify, repair, publish

```sh
make factory
```

The [harness](../tests/integration/factory/test_factory.py) runs [Rust](../tests/integration/factory/factory.rs),
[Node](../tests/integration/factory/factory.ts) and
[Python](../tests/integration/factory/factory.py) against disposable repositories and a SQLite
ledger. No real model, account, network connection or publication target
is needed. The agents are deterministic; the checkouts, commits, offline
commands, process deaths and restarts are real.

1. A scan holds the first slot. The higher-priority planner wins the next
   grant. Rust validates one fragmented [WorkPlan](../tests/fixtures/work-plan.json)
   with a 100,000-byte details field. Factory uses attempt hooks to record
   selected starts and results in SQLite. It reserves and settles each launch
   and records the intended parent and staged Git tree before committing.
2. The host exits inside verification. The next host checks the saved head
   and submits verification and publication without repeating implementation.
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
after Git advances but before the completion hook runs. The next host
reconciles the commit against the recorded intent, with or without a ledger
receipt. A conflicting receipt, unexpected commit or moved base must stop
recovery rather than repeat an edit or silently accept a different tree.

`callback-gap` and `command-gap` switch SDKs at each interruption. The
application ledger, not the runtime, determines what remains:

- A planner or edit start without a reservation is safe to retry. A charged
  or possibly launched call without a plan or commit intent instead requires
  reconciliation. The refusal cases preserve the charge and any dirty files.
- Each session has a fresh command log directory. Finalized logs without
  a saved check report allow a read-only retry, not publication. A saved
  successful report for the live revision lets Factory finish recording
  verification and submit only publication, even at the iteration limit.
  A failed final check stays exhausted.
- A publication start alone is not a receipt. Factory retries the same
  operation only if the local sink confirms absence; a matching receipt
  completes the attempt without another call.

`target/factory-rust.json` covers `success` and the recorded Rust/Node handoff.
Inspect `target/factory-node.json` and `target/factory-python.json` for
revisions, confinement proofs, branch heads, invocation charges, both check
results and publication receipts. Each run also covers no remaining iteration,
failed repair, exhausted application budget and rejected launch. None may
publish. `target/process-tree.json` records the detached descendant lock
checks on explicit cancellation, stdin EOF and forced runtime exit. Child PIDs
are relative to the private PID namespace. The temporary Git repositories are
removed after validation; their commit IDs in these reports are not Cadre commits.

## Integration: three SDKs, one runtime

```sh
make integration
```

This runs the SDK parity and Factory checks, compares [Rust](../tests/integration/scheduling/scheduling.rs),
[Node](../tests/integration/scheduling/scheduling.ts) and
[Python](../tests/integration/scheduling/scheduling.py) grant and join traces, and exercises two ways
of recovering work. [Factory](../tests/integration/factory/test_factory.py) records selected results
through hooks. The [migration test](../tests/integration/migration/test_migration.py) records Git
receipts directly. Both construct fresh graphs through the public SDKs;
neither needs a private repository, live model or publication target.

The [Rust migration](../tests/integration/migration/migration.rs),
[Node migration](../tests/integration/migration/migration.ts) and [Python migration](../tests/integration/migration/migration.py)
alternate hosts after a replan and again for selective undo. They verify
the merged candidate privately before advancing the integration branch.
The shared Python application owns the integration branch update and uses
a verified receipt to reconcile interruptions on either side of that update
without loading another SDK worker. A retained header and tokenizer survive replacing
the word counter. `target/migration.json`
contains the normalized grants and receipts; `target/scheduling-*.trace`
records the width, weighted tails and joins. The source harness compares all
six ordered SDK pairs. The Rust scenarios use a [test-only SQLite bridge](../tests/integration/ledger.rs)
to the Python harness's ledger. Installed npm/wheel tests still compare just those two packages.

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
running both. [Qualification](../tests/integration/native/qualify.py) uses real ACP clients and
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

`make release-check` runs [the installed Python SDK](../tests/baseline.py)
with a 100,000-byte manifest and 320 leaves on four slots. It checks that
the completion hook receives the manifest once and observes all 320 leaf
results, and reports throughput and peak runtime RSS. It also measures
handshake latency, callback round trips, cancellation and recording overhead.
Timings are descriptive, not portable pass thresholds.
