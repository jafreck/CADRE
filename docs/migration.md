# Moving from `@cadre-dev/framework`

This is an opt-in port, not a package rename or an in-place upgrade. The
[legacy tree at `c182b1a`](https://github.com/jafreck/CADRE/tree/c182b1a4d0470759e1e0a8e48415bf1e41bc2df6)
contains `@cadre-dev/framework`, `@cadre-dev/workspace` and
`@cadre-dev/sandbox-docker`. The new Node package is `@cadre-dev/sdk`;
the Python distribution is `cadre-dev` (import `cadre`). Both need a
matching Rust executable. Follow the [candidate installation instructions](../README.md)
in a separate application directory. Don't alias old imports to the new SDK.

## Keep a working fallback

Keep the old lockfile, application build, provider versions and checkpoint
store. Pin the source revision corresponding to **your** installation. For
example, to maintain the reference tree independently of a moving `main`,
from a clone containing that commit:

```sh
git worktree add -b maintenance/framework ../cadre-framework c182b1a4d0470759e1e0a8e48415bf1e41bc2df6
cd ../cadre-framework
npm ci
npm run build
npm test
```

Use Node 26 and keep fixes and CI for those packages on that line. If you
require Docker isolation, a specific adapter or another missing contract,
stay on the legacy build until you can test a replacement. Neither a
candidate build nor these examples establish deployment support.

## Port one workflow

| Legacy entry point | New application code |
| --- | --- |
| `@cadre-dev/framework/graph`: `Scheduler.run(defineGraph(...), context)` | Open one `Session` with shared `lanes`. Call `session.start(tasks, { context })` in Node or `session.start(tasks, context=value)` in Python. Await `run.result` or `run.result()`, respectively. Use `session.plan(tasks)` for planning. |
| `NodeRef`, `dependsOn`, `outputAt(path)` | Pass task objects as dependencies and use `ctx.output(task)` or `outputs.output(task)`, not a string path. Read host context from `ctx.attempt.context`. Replace checkpoint-backed discovery with an explicit manifest task and `expand`; see [workflow contracts](workflows.md) for graph composition. |
| `@cadre-dev/framework/sandbox`: `Sandbox`, `runProcess`, driver selection | Callbacks run **on the host**. Grant a dedicated `policy.root`, probe with `session.verify()` and await `ctx.exec({ program, args })` for confined commands. Check `report.status` and `exitCode`; nonzero exit is not a thrown application error. Revisit timeouts, filesystem and network grants; don't substitute a host subprocess. |
| `@cadre-dev/framework/agent`: `AgentRunner`, adapters, `AgentEvent`, `CostEstimator` | Grant an [ACP executable](execution.md#agent-results) and call `ctx.agent(launch, request)`. Request complete text or schema-validated JSON. Old CLI adapters, MCP setup and event consumers don't plug in. Record usage and enforce budgets in the application; unknown usage isn't zero. |
| `@cadre-dev/workspace`: `WorktreeManager`, `CowSeedCache` | Configure `repository` and a separate writable checkout parent. Use `session.workspace.checkout` for persistent branches or `privateCheckout` / `private_checkout` for detached work. Bind operations with `ctx.use(lease)` and release in `finally`. There is no seed cache; grant selected read-only inputs or use scratch builds. |
| `@cadre-dev/sandbox-docker`: `DockerSandboxDriver` | No Docker driver, image selection or equivalent container resource limits. A native execution policy is not a container configuration. |

Don't copy `maxAttempts` or `maxInfraRetries` mechanically. A failed run
rejects/raises; inspect the local cause and `AgentError.execution` when
available. [Retries](execution.md#usage-and-retries) are opt-in for
retry-safe agent callbacks, not general exception retries. Use a
[verification loop](workflows.md#verification-and-repair) for a bounded
edit and recheck, not as a transport retry.

## Nested schedulers: the RewriteAlmostAnything pilot

This is a porting boundary, **not** a completed adoption. At
[`d41fa41`](https://github.com/jafreck/RewriteAlmostAnything/blob/d41fa415e58ccb8c60084c259c7711e81daa7ae7/src/migration/runner.ts#L551-L585)
the runner schedules remaining tasks inside each active unit, adjusting
leaf weights for the downstream unit tail. Its
[dispatch path](https://github.com/jafreck/RewriteAlmostAnything/blob/d41fa415e58ccb8c60084c259c7711e81daa7ae7/src/migration/dispatch.ts#L76-L157)
also acquires a work slot and records token usage and attempt results.
Do not mechanically replace every nested `run` with `session.start`. A
parent waiting on another grant can deadlock a width-one lane.

Instead, read the reconciled remaining tasks in a manifest task and
`expand` them, retaining only edges between those tasks. Rust includes
the downstream tail when it ranks generated children; don't add it twice.
Bind agent work to the scheduled invocation. Keep budget, usage, replan
and pause decisions in the application. Prove that interruption after an
edit does not replay that edit or count its usage twice before switching.

## Reconcile before switching writers

1. Stop new legacy submissions, drain or cancel outstanding work and exclude
   competing writers. Save `GraphCheckpointAdapter` snapshots, manifests,
   inputs, base revisions, pending operations, receipts and spend records.
   Cadre does not import `outputs`, `decisions` or `metadata`.
2. Match stable business keys and intended content to actual Git heads,
   publication receipts and provider charges. Neither a recorded start nor
   a missing completion proves whether an effect happened. Preserve unknown
   charges and stop on conflicts or uncertain outcomes.
3. Seed your own ledger with confirmed facts. Recheck changed inputs or
   revisions. Submit only remaining work as a **new run**. Use awaited
   [attempt hooks](workflows.md#attempt-hooks) for required writes, not the
   settlement observer. Invocation numbers are session-local, not durable keys.
4. Compare results on disposable data before handing over production work.
   To roll back, stop the new writer and repeat reconciliation in reverse.
   Don't simply replay a stale legacy checkpoint.

## Run the examples offline

Copy the scripts for your SDK into the installed application directory.
Run the Node line **or** its Python counterpart using the environment
with the SDK installed. No credentials or model service are needed.

**Parallel agents** ([Node](../examples/node/parallel-agents.mjs),
[Python](../examples/python/parallel_agents.py)). Copy the executable
[offline ACP peer](../tests/fixtures/acp_peer.py) alongside the scripts.
Its `role` mode echoes the two prompts, so the joined JSON shows which
answer belongs to each task. The scripts accept an executable and arguments;
only use a trusted offline tool supporting complete text output.

```sh
mkdir -m 700 inputs
chmod +x acp_peer.py
node parallel-agents.mjs inputs ./acp_peer.py role
python parallel_agents.py inputs ./acp_peer.py role
```

**Verified edit** ([Node](../examples/node/verified-edit.mjs),
[Python](../examples/python/verified_edit.py)). This and the agent example
require the [platform confinement prerequisites](execution.md#prerequisites).
The Python shebang peer above is a Unix example; use a standalone `.exe`
peer on Windows.
Use a disposable trusted Git repository with a commit, local Git author
identity and no `CHANGELOG.md`. The first check triggers one repair that
creates the file without overwriting it. The second checks the committed
revision. The script prints its SHA and releases the lease. The candidate
ref remains in the disposable repository; no branch is advanced or pushed.

```sh
mkdir -m 700 checkouts
node verified-edit.mjs /path/to/disposable-repo checkouts
python verified_edit.py /path/to/disposable-repo checkouts
```

**Application ledger** ([Node](../examples/node/ledger.mjs),
[Python](../examples/python/ledger.py)). This host-only example uses
built-in SQLite and a private single-writer directory. Run it twice, even
switching languages. The first run exports two files; the second exports
zero. A pending write with matching bytes is acknowledged without replay.
A conflicting file or missing completed export stops recovery. For a remote
sink, use authoritative receipts and idempotency keys instead of file checks.

```sh
mkdir -m 700 exports
node ledger.mjs exports
python ledger.py exports
```
