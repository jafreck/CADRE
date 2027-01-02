# Commands and agents

## Prerequisites

There is no unrestricted fallback. Run `session.verify()` (or the leased
equivalent) on each host before relying on its policy.

**Linux** requires user, mount, PID and network namespaces,
`openat2`, pidfds, `/usr/bin/bwrap` (tested with 0.9.0), `/usr/bin/python3` and a
merged `/usr`.

On Ubuntu 24.04 with restricted unprivileged user namespaces, CI loads
`/usr/share/apparmor/extra-profiles/bwrap-userns-restrict` from
`apparmor-profiles` with `sudo apparmor_parser -r`. This allows bubblewrap
to set up the private loopback interface without disabling the host restriction
or granting capabilities to the sandboxed program.

**macOS** uses `/usr/bin/sandbox-exec` with a default-deny Seatbelt
profile, `/usr/bin/perl` for verification, `/bin/sh` for the process-group
monitor and `/usr/bin/git` for worktrees. Install Xcode command-line tools.
The monitor terminates the group if the runtime exits. This is not a PID
namespace: do not rely on it to reap a process that leaves the group.
Seatbelt is deprecated; check availability on the target OS.

**Windows** requires a local NTFS workspace, AppContainer profiles, Job
Objects, Windows PowerShell for verification, and Git for Windows installed
in `%ProgramFiles%\Git` for worktrees. Allow only the session user, SYSTEM
and Administrators access to the log directories and their children.
An `OWNER RIGHTS` entry (as used by Python's `mkdir(mode=0o700)`) applies
only to the verified owner and is accepted. The
runtime creates a separate AppContainer and kill-on-close job per launch.
Offline jobs have no network capabilities. Online jobs receive Windows
Internet and private-network capabilities, not a loopback exemption.
AppContainer can also read OS resources accessible to application packages.

### Portable launches

Use `/tool` for one self-contained, explicitly granted executable, or
`/tools/<name>/bin/<file>` with a selected toolchain. Use native binaries
(`.exe` on Windows). For OS commands use an absolute executable directly
in `/usr/bin` on Linux, `/bin` or `/usr/bin` on macOS, or the system
directory on Windows (also `WindowsPowerShell\v1.0\powershell.exe`).
There is no implicit shell, translation of script text or rewriting of argv.
The word-count snippets below use Unix `wc`; the [verified edit](../examples/python/verified_edit.py)
example chooses programs per platform.

Use the current directory or `CADRE_WORK` for work, `CADRE_CANDIDATE`
for the original scratch input, and `CADRE_INPUTS`, `CADRE_TOOLS` and
`CADRE_EVIDENCE` as directory prefixes. Join names with the host path API.
The runtime reserves these environment keys and `CADRE_SERVICE_<name>`.
ACP receives the actual working directory. On macOS and Windows selected
inputs, toolchains and evidence are copied into private staging. Use plain
files and directories without symlinks, hard links or reparse points.
Scratch space uses the host temporary volume, not a Linux tmpfs quota.

Windows also stages the working tree, excluding Git metadata, so it never
grants the container access to the original directory or changes its ACL.
Writable launches copy edits back after job teardown, not during execution.
Copy-back is not a transaction. Keep concurrent writers on separate leases;
changes to the original tree can cause settlement to fail. Scratch and
read-only launches never copy back.

## Access policy

Pass a `policy` to `Session::builder().policy(policy)` in Rust,
`Session.open({ policy })` in Node or `Session(policy=policy)` in Python.
`root` must be a dedicated canonical directory. No policy means no execution.
The defaults are read-only and offline. For example, with a dedicated
directory `root` containing `input.txt`, run a word count from your application:

```rust
use cadre::{Launch, Policy, Session};
let policy = Policy { root, ..Policy::default() };
let session = Session::builder().policy(policy).open().await?;
let result = session.exec(Launch::new("/usr/bin/wc", ["-w", "input.txt"])).await?;
println!("{:?} {}", result.report.status, String::from_utf8_lossy(&result.stdout));
session.close().await?;
```

```js
await using session = await Session.open({ policy: { root } });
const result = await session.exec({ program: "/usr/bin/wc", args: ["-w", "input.txt"] });
console.log(result.report.status, result.stdout.toString());
```

```python
async with Session(policy={"root": root}) as session:
    result = await session.exec({"program": "/usr/bin/wc", "args": ["-w", "input.txt"]})
    print(result.report["status"], result.stdout.decode())
```

Relative `directory` selects a subdirectory. On Linux the child sees
only that directory at `/work`, OS runtime mounts,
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
with those same keys. On Linux inputs appear under `/inputs/<name>` and toolchain
directories under `/tools/<name>` with their `bin` directories on `PATH`.
Both are read-only. Do not grant entire home directories or state trees.

Per-call `writable` and `network` may narrow the session grant. Network access
shares the host network, not an endpoint allowlist. Explicit `environment`
entries apply only to `/tool`; do not put secrets in arguments. `verify()` runs
an offline write, protected-path and route probe. Use `session.exec` or
`session.agent` directly, or `ctx.exec` and `ctx.agent` for invocation-scoped
cancellation. Await every scoped call. If a callback returns early, Rust
cancels and drains outstanding work before releasing the slot. That run fails;
the session remains usable.

### Offline dependencies in a leased check

Prepare a dedicated, credential-free package cache outside the checkout.
For example, grant it as `policy.inputs["cache"]` and grant a `node`
toolchain containing `bin/node` and `npm/bin/npm-cli.js`. On Linux, run
the install and its dependent tests in **one** offline scratch command:

```rust
let mut test = Launch::new("/usr/bin/sh", ["-ec", r#"
    cp -R "$CADRE_INPUTS/cache" /tmp/npm-cache
    export npm_config_cache=/tmp/npm-cache npm_config_offline=true
    node "$CADRE_TOOLS/node/npm/bin/npm-cli.js" ci --ignore-scripts --no-audit --no-fund
    node "$CADRE_TOOLS/node/npm/bin/npm-cli.js" test
"#]);
test.scratch = true;
test.inputs.push("cache".into());
test.toolchains.push("node".into());
let report = ctx.use_lease(&checkout).check([test]).await?;
```

Use a writable copy because npm updates cache metadata. This example
assumes dependencies do not require install scripts. Missing cache entries
or a lockfile requiring a different integrity hash fail the check rather
than going online. Neither ignored `node_modules` nor earlier scratch
outputs enter the verification checkout. Keep the granted inputs stable
and record their identities alongside the report when reusing evidence:
the Git revision does not identify the cache or toolchain. Size both the
cache copy and expanded dependencies for the scratch limits above.

## Process capacity

Direct and callback-scoped work share 16 process slots per session by default, separate
from graph callback lanes. Each command and each selected service needs one
slot. A check group must fit as a whole; requests needing more than the
[configured capacity](workflows.md#shared-scheduling) are rejected.
Running work keeps its slots through teardown.

When the session fills, the SDK waits for admission instead of rejecting the
next request. Requests admitted by the runtime can wait for capacity or a
quota cooldown without holding process slots. Eligible requests
run in arrival order: a smaller request cannot jump ahead of an older group,
but a cooling quota key does not block unrelated work. Cancelling a waiting
request starts no process. Waiting counts against each command or agent's
original timeout. If any command in a group expires before dispatch, the
whole group times out without launching. Expiry while still waiting in the
SDK returns `TIMED_OUT` before submission; there is no agent settlement for
an unsubmitted request. An operation that conflicts with a pending lease
mutation can still return `BUSY`.

## Command output

Each command drains both pipes, retaining the first 64 KiB of each as a
diagnostic preview with explicit truncation flags. For full binary output
grant a separate owner-only `commandDirectory` and set `log` to a fresh ID
on the launch. Only `<id>.command/{stdout,stderr}` is complete, never
`<id>.partial`. A required recording failure fails the operation even
for advisory checks. Grant a repair read-only access with `evidence: [id]`;
it sees `<CADRE_EVIDENCE>/<id>/{stdout,stderr}`, not the parent or agent transcripts.
The deadline defaults to 30 seconds (maximum one hour), followed by at
most 250 ms of ACP cancellation grace and bounded teardown.

When teardown or recording fails, the execution report and individual
verification command reports include `settlementErrors` (`settlement_errors`
in Rust). Each entry identifies the failing `stage`, I/O `kind` and, when
available, numeric `osCode`. For example, `waitProcessGroup` with `TimedOut`
means the macOS process group did not disappear before the teardown deadline.
`drainStdout` and `drainStderr` distinguish pipe failures from `recordStream`,
`finishRecording` and `publishRecording`. A command can retain its original
`timedOut` status and still have a cleanup error. Never use an incomplete log.

## Local verification services

Declare a service by name under `policy.services` with its `program` and
`args`. Select it on an offline command with `services: ["oracle"]`. Each
service must listen on the filesystem Unix socket named by the
`CADRE_SERVICE_<name>` environment variable (`/services/<name>/socket`
on Linux) and write `READY` followed
by a newline to stdout. See [the example oracle](../tests/fixtures/oracle.py). The
command and selected services consume process capacity together, including
startup and teardown. A missing readiness signal, service exit or cancellation
must not be mistaken for a successful comparison.

Windows services need Winsock `AF_UNIX` support. The client receives the
write permission Winsock needs to connect on the selected socket file,
not permission to create files in the service directory. The runtime checks the
endpoint type before dispatch; Linux also checks the listener in `/proc`.
This integration does not
expose arbitrary host ports or implement a host TCP forwarding service.
Use `scratch: true` to test build products without editing the candidate.

## Agent results

Supply an authorized executable via `policy.tool` and launch it as `/tool`.
Alternatively, set `policy.tools` to a map of names to `{ executable,
environment }` grants. Select one with `Launch::tool("review", ["--acp"])`
in Rust or `program: "/tool/review"` in Node and Python. Do not combine
named grants with a default tool or default environment. Use canonical
executables outside the worktree and other grants. Each invocation gets
only the selected tool and its environment, never a union of credentials.
The selector also works for commands; do not select a credentialed tool
for untrusted checks. Quota keys are independent of tool names. Separate
credentials do not isolate agents that share a writable worktree.
See the [qualified clients and launch arguments](development.md#provider-qualification).
Cadre supports a subset of Agent Client Protocol (ACP) v1: text prompts,
capability checks and one-shot permission decisions (deny by default, denial
overrides allowance).

Omit `output` for edit-only calls. Request complete text with
`{mode: "text", maxBytes: n}` or JSON with `{mode: "json", maxBytes: n, schema}`.
These options go alongside `prompt` in the second argument of `session.agent`
or `ctx.agent`. `maxBytes` is the application's UTF-8 budget for the full
final response. The session policy `maxResultBytes` defaults to 8 MiB;
raise it explicitly for larger workloads.
No preview, prefix or best-effort substitute is accepted. Overflow,
ambiguous or malformed output, a refusal and token exhaustion fail the call.
`AgentError.execution` carries the available report, including usage,
recording status and the launch decision. Transport loss means the outcome
may be unknown. Never infer a refund or a retry from missing output.

`result.output` is the validated portable value. `result.decode(fn)` maps it
to a typed host value. Declare the **task's** output schema separately
(`task(id, fn, deps, { outputSchema: schema })` or `Task(id, fn, output_schema=schema)`) if
the contract should be checked before exposing the task result. It
may differ from the agent's schema when a callback transforms the result.
Without `$schema` Rust uses a reference-free JSON Schema Draft 7 subset: `type` (including
nullable unions), `const`, `enum`, `properties`, `required`, boolean
`additionalProperties`, one `items` schema, `minimum`, `maximum`,
`minLength`, `maxLength`, `minItems`, `maxItems`. Set `$schema` to
`https://json-schema.org/draft/2020-12/schema` for `oneOf`, `anyOf`,
local references to `$defs`, linear-time patterns, exclusive bounds and
annotations including `default`. Remote references, cycles and unsupported
constraints fail before launch. Rust does not coerce values or supply
defaults. See [example role schemas](../tests/fixtures/role-schemas.json).

### Agent inactivity

Set `Agent.inactivity_ms` in Rust or `inactivityMs` in the Node/Python agent
request to opt into a silence deadline (1 to 3,600,000 ms). It starts at
launch and resets on a complete response, current-session update or
permission request, not stderr, partial frames or traffic for another session.
Expiry returns `timedOut` with `INACTIVITY_TIMEOUT` and follows the normal
ACP cancellation and teardown path. This measures communication, not useful
progress. Activity never extends the total launch deadline, which includes
queue time. No log subscription or transcript is required.

### Usage and retries

In Rust, use `agent_with_settlement(launch, agent, move |facts| async move { ... })`
on a session, context or lease for required per-call accounting. Reserve first
and capture the application's unique reservation key in the closure. The
session owns this write once the engine admits the request, even if queued
or the callback future is dropped. An immediate rejection (e.g. `BUSY` or
`LAUNCH_REJECTED`) does not invoke the closure. The write sees launch status,
usage parsed before interruption and recording/cleanup metadata, not agent
content. `launched: None` means unknown. Attempts can contain multiple calls.

Teardown frees process capacity before the write. The caller and run wait
for acknowledgement; failures prevent publication and are retained in
`run.hook_errors()` even during cancellation. A pending settlement retains
its admission permit. Bound the write and don't wait on the current
run. Graceful close drains writes within its shutdown deadline; process
death, unsubmitted requests and interrupted shutdown can leave outstanding
reservations. Reconcile those in the application, not by repeating the call.
See the [Rust ledger example](../tests/integration/factory/factory.rs).

`token_usage` adds deltas; `usage_update.cumulativeUsage` and final `usage`
report totals, not additional consumption. Unknown counts remain null.
A 429 `retryAfterMs` cools the session's explicit `quotaKey` for up to
60 seconds. Cooldown and [capacity waits](#process-capacity) share one queue
and never reset the caller's deadline.

An agent call never retries itself. For a callback that performs one
retry-safe agent call, opt in on the **task** with `retry` set to e.g.
`{ "infrastructure": 1, "corrections": 1, "delayMs": 100 }`. Let the
settled `AgentError` propagate after recording usage. Rust releases
the grant during backoff and supplies `ctx.attempt.retry` with the previous
code and separate counters on the next attempt. Each budget is an
application-selected nonnegative 32-bit count. A rate limit consumes infrastructure budget; missing,
malformed or schema-invalid results consume correction budget. Counters and
backoff apply only to the live run. Applications enforce budgets across runs.
Choose a new prompt if needed and a fresh transcript ID per attempt. Do not opt in for a callback
that cannot be rerun safely. Transport loss with unknown effects, failed
recording and application exceptions do not authorize a retry.

### Transcripts

Recording is independent. Grant a dedicated, owner-only `transcriptDirectory`
outside the workspace and runtime paths in the session policy, then supply
`transcript: "unique_attempt_id"` per invocation (1-128 ASCII letters,
digits, `_` or `-`). Keep this directory private and on a local filesystem.
Each new private file (mode 0600 on Unix) starts as `<id>.partial`. Only after teardown,
drain, sync and close does Rust publish `<id>.transcript` without replacement.
The application controls access, retention and deletion. These files may
contain credentials and private application data. They are not proof of an external effect.

Tail complete records at an offset or read the file later. The header is
`CADRE` followed by byte `0x01`. Each record contains a big-endian u64
sequence starting at zero, u8 channel (1 to agent, 2 from agent, 3 agent
stderr), big-endian u16 byte count, then the original bytes. Reassemble
each channel in order, including malformed frames and binary data.
There is no cumulative log cap or SDK progress subscription. The writer
queues up to 32 records of 8 KiB each. Storage failure or a two-second
writer stall fails that invocation, never silently drops records or retries.
A cancelled agent can still produce a complete log.
