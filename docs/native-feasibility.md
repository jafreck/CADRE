# Native feasibility (M0)

**Not platform qualification.** The [native workflow](../.github/workflows/native-feasibility.yml)
has two independent gates per target. The probes are test programs, not
runtime backends. Neither a host callback nor a cross-build demonstrates
confinement. No native run is claimed here.

| Target | [GitHub-hosted label](https://docs.github.com/en/actions/reference/runners/github-hosted-runners) | Evidence needed |
| --- | --- | --- |
| macOS arm64 | `macos-26` | Seatbelt probe and host callbacks |
| macOS x86-64 | `macos-26-intel` | Same, on Intel hardware |
| Windows x86-64 | `windows-2025` | AppContainer probe and host callbacks |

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
  the direct child and requires the group to disappear. This tests an
  ordinary descendant, not escape into another session or host death.
  `sandbox-exec` is deprecated; do not assume a stable, supported production
  interface. The log includes the UID and local `codesign` inspection;
  an unsigned Intel build may have no signature to display.
- **Windows:** Following the earlier Windows Rust helper on `main`, a
  native SDK fixture creates a zero-capability AppContainer, grants its
  SID access only on the disposable fixtures and labels the output
  directory low integrity. Both processes check `TokenIsAppContainer`.
  The launcher restricts inheritance to two anonymous pipe ends for
  the local exchange and attaches a kill-on-close Job Object at creation.
  It verifies both live job members and waits on **both** process handles
  after closing the job. The launcher logs elevation and deletes the
  profile. An elevated runner cannot establish standard-user support.

These exchanges test offline local IPC, not general network denial,
service discovery or the legacy loopback/file-transfer regression.

## Host callbacks and remaining gates

The second job builds Rust with the lockfile, runs library, binary,
scheduler, pipe and downstream Rust application tests, then compares Rust,
Node 26 and Python 3.12 traces for [SDK parity](../tests/integration/sdk-parity/),
[scheduling](../tests/integration/scheduling/) and
[control flow](../tests/integration/control-flow/). Node and Python use the
same debug executable; Rust links the engine. These use source SDKs without policy or
repository grants. The runtime override and Python source path apply
only to those subprocesses.

The same job then builds a native release executable and the two subprocess SDKs,
stages packages with `python tools/package.py`, and runs
`python tests/distribution.py --callbacks-only`. This is an offline
**installation smoke test** of the local packages and host callbacks,
not confinement or release qualification. Nothing is published or promoted.

Before committing to a backend, resolve any native failures and verify
privileges on representative machines. Production work still needs
protected paths and Git, service lifecycle, network isolation, cancellation,
detached and abrupt-exit cleanup, downloaded binary launch, signing and
notarization requirements, installed SDK parity and provider qualification.
