# Native confinement and installed SDK qualification

The [native workflow](../.github/workflows/native-feasibility.yml) requires
a live process-tree probe using Cadre's launcher and the installed SDK tests
on each target. Neither a probe alone nor a cross-build demonstrates runtime
confinement.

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

From the checkout, set `CADRE_TEST_AMBIENT=parent-only` in the environment and run:

```sh
cargo build --locked --example native-peer
cargo test --locked -p cadre-runtime --lib confined_process_tree -- --ignored --nocapture
```

The [probe](../tests/platform/probe.rs) launches the same [peer](../tests/platform/peer.rs)
as the installed suite. The child and descendant each check environment isolation,
read a protected input, verify write denial, write separate scratch files and
contact a confined local service. Both must report their PIDs before teardown.

- **macOS:** The host checks membership in a separate process group and uses
  production teardown. Darwin can return `EPERM` while reaping; only `ESRCH`
  confirms disappearance. This does not cover descendants leaving the group.
  `sandbox-exec` is deprecated. CI logs the UID and signature inspection.
- **Windows:** Both processes check `TokenIsAppContainer` and required environment
  variables. The host verifies both live members of the actual Job Object,
  closes its last handle and waits for both processes to exit. The installed
  suite separately checks explicit termination. An elevated runner cannot
  establish standard-user support.

## Runtime and installed SDK gates

The same job builds Rust with the lockfile, runs library, binary,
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
