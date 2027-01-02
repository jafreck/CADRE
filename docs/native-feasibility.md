# Native confinement and installed SDK qualification

The [native workflow](../.github/workflows/native-feasibility.yml) has two
independent gates per target: an OS mechanism probe and the actual runtime
and installed SDK tests. Neither a probe alone nor a cross-build demonstrates
runtime confinement. No native run is claimed here.

| Target | [GitHub-hosted label](https://docs.github.com/en/actions/reference/runners/github-hosted-runners) | Evidence needed |
| --- | --- | --- |
| macOS arm64 | `macos-26` | Seatbelt probe and native runtime suite |
| macOS x86-64 | `macos-26-intel` | Same, on Intel hardware |
| Windows x86-64 | `windows-2025` | AppContainer probe and native runtime suite |

The labels are runner requests, not confirmed capacity or minimum OS
versions. Record the workflow URL, revision, OS build, architecture and
launcher privileges for each native result. A missing runner, unavailable
mechanism or failed assertion blocks that target; there is no direct-exec
fallback. Keep the existing Linux gates.

## Confined process probe

Run `python tests/platform/probe.py` from the checkout with Python 3.12.
Use Xcode command-line tools on macOS or an x64 Visual Studio developer
shell with the Windows SDK on Windows. No package install, signing identity,
network exemption or elevation step is requested. Use a disposable runner:
the harness creates a fresh directory under `target/` and Windows also
creates a per-run AppContainer profile. An interrupted runner can leave
resources behind.

Both the child and its descendant must read an input the host just wrote,
receive a permission error opening that same file for writing, write
distinct outputs, answer a local challenge and remain alive for teardown.
The host checks both outputs and the unchanged input. A timeout is a failure.

- **macOS:** Following the earlier Seatbelt driver on `main`,
  `/usr/bin/sandbox-exec` applies a deny-by-default profile with a single
  Unix socket endpoint. The C fixture forks inside the sandbox. The host
  checks both PIDs in its new process group, kills the group, waits for
  the direct child and requires the group to disappear. After a successful
  kill, a signal-zero check may return `EPERM` while Darwin reaps the last
  members. The probe and runtime keep polling within their existing deadlines;
  only `ESRCH` confirms disappearance. This tests an
  ordinary descendant, not escape into another session or host death.
  `sandbox-exec` is deprecated; do not assume a stable, supported production
  interface. The log includes the UID and local `codesign` inspection;
  an unsigned Intel build may have no signature to display.
- **Windows:** Following the earlier Windows Rust helper on `main`, a
  native SDK fixture creates a zero-capability AppContainer, grants its
  SID access only on the disposable fixtures and labels the output
  directory low integrity. The launcher supplies an explicit Unicode
  environment with system paths and disposable profile and temporary paths.
  Both processes check `TokenIsAppContainer`, required environment variables
  and the absence of a parent-only marker.
  The launcher restricts inheritance to two anonymous pipe ends for
  the local exchange and attaches a kill-on-close Job Object at creation.
  It verifies both live job members and waits on **both** process handles
  after closing the job. The launcher logs elevation and deletes the
  profile. An elevated runner cannot establish standard-user support.

These exchanges test offline local IPC, not general network denial,
service discovery or the legacy loopback/file-transfer regression.

## Runtime and installed SDK gates

The second job builds Rust with the lockfile, runs library, binary,
scheduler, pipe and downstream Rust application tests, then compares Rust,
Node 26 and Python 3.12 traces for [SDK parity](../tests/integration/sdk-parity/),
[scheduling](../tests/integration/scheduling/) and
[control flow](../tests/integration/control-flow/). Node and Python use the
same debug executable; Rust links the engine. The job also runs Rust
worktree and confinement tests and the Python workspace scenarios.

To reproduce the installed gates with the [platform prerequisites](execution.md#prerequisites),
stable Rust, Node 26, Python 3.12 and uv:

```sh
npm ci --prefix node --ignore-scripts
npm --prefix node run build
cargo build --locked --release
cargo build --locked --release --example native-peer
python tools/package.py
python tests/distribution.py
```

The [portable suite](../tests/integration/native/desktop.py) uses a standalone
[test peer](../tests/platform/peer.rs) outside the packages. It exercises
both installed SDKs, write narrowing, verification, service IPC, scratch,
selected inputs and toolchains, command logs, evidence, ACP transcripts,
timeout with a descendant, Git commits and the verified-edit examples.
Linux additionally runs the namespace, shell and Python-specific fixtures,
Factory, Migration, baseline and provider checks. `--callbacks-only` is
an installation diagnostic, not the native gate.

Before shipping, review the native runs, standard-user privileges,
detached-process and abrupt-exit behavior, downloaded binary launch,
signing, notarization and provider-specific compatibility. Passing the
fixture suite does not establish live provider support.
