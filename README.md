# Cadre: workflows for Rust, Node.js and Python

Define tasks and their dependencies in your application. A Rust runtime
schedules callbacks across runs, validates results and executes confined
commands and agents. Your application owns persistence and decides which
work to submit after a restart.

## Rust

The [`cadre` crate](rust/) runs in your Tokio application. It shares the
runtime with the Node and Python SDKs but does not launch `cadre-runtime`
or use its wire protocol. Use a checkout with stable Rust; neither Rust
crate is published to crates.io. In an application `Cargo.toml`:

```toml
[dependencies]
cadre = { path = "/absolute/path/to/CADRE/rust" }
tokio = { version = "1", features = ["macros", "rt"] }
```

Copy [word_count.rs](examples/rust/word_count.rs) to `src/main.rs`, or
run `cargo run --locked -p cadre --example word-count` from the checkout.
The same two-task workflow in all three languages prints `5`.

```rust
use cadre::{Graph, Session};

#[tokio::main(flavor = "current_thread")]
async fn main() -> cadre::Result<()> {
    let session = Session::open().await?;
    let mut graph = Graph::new();
    let documents = graph.task("documents", |_| async {
        Ok(vec!["red blue", "green yellow orange"])
    });
    let count = graph.task("count", move |ctx| async move {
        let docs = ctx.output(documents)?;
        Ok(docs.iter().map(|doc| doc.split_whitespace().count()).sum::<usize>())
    });
    graph.depends_on(count, documents);
    let run = session.start(&graph).await?;
    println!("{}", run.result().await?.output(count)?);
    session.close().await
}
```

`Task<T>` is a copyable handle. `output` returns an `Arc<T>`; native
values need not implement `Clone` or `Serialize`. See the [Rust workflow
guide](docs/workflows.md#rust-applications) for scheduling, hooks and
control flow. Confined operations have the same [platform prerequisites](docs/execution.md#prerequisites)
as the other SDKs.

## Install the candidates

These are **0.1.0 release candidates**, not registry publications.
The runtime has confinement and Git drivers for Linux x86-64 (Ubuntu 24.04,
glibc 2.39, `libgcc_s.so.1`), macOS (Apple Silicon and Intel) and Windows
x86-64. Use Node.js 26 or Python 3.12. Check the
[platform prerequisites](docs/execution.md#prerequisites) and the
[native qualification gates](docs/native-feasibility.md) before deployment.
The Linux provider qualification does not qualify providers on other hosts.

Download `cadre-linux-x64-gnu`, `cadre-darwin-arm64`, `cadre-darwin-x64`
or `cadre-win32-x64` from a passing Actions run for your platform, or
[build the packages locally](docs/development.md#development-checks).
Set `DIST` to the absolute path of the unpacked artifact or the local
`target/packages` directory. In a new application directory, choose one
SDK below. Both examples count the words in two documents and print `5`.
You can also copy [word-count.mjs](examples/node/word-count.mjs) or
[word_count.py](examples/python/word_count.py) to your application directory
and run `node word-count.mjs` or `.venv/bin/python word_count.py` after installation.
On Windows use `.venv\Scripts\python.exe` and PowerShell:

```powershell
npm install --offline --ignore-scripts (Get-ChildItem "$env:DIST\cadre-dev-*.tgz").FullName
uv venv --python 3.12
uv pip install --offline (Get-Item "$env:DIST\cadre_dev-*.whl").FullName
```

### Node.js

Install the ESM package (with TypeScript declarations) and its matching
platform dependency together:

```sh
npm install --offline --ignore-scripts "$DIST"/cadre-dev-*.tgz
node --input-type=module <<'JS'
import { Session, task } from "@cadre-dev/sdk";

const documents = task("documents", () => ["red blue", "green yellow orange"]);
const count = task("count", ctx =>
  ctx.output(documents).reduce((n, doc) => n + doc.split(" ").length, 0),
  [documents]);

await using session = await Session.open();
const run = await session.start([documents, count]);
console.log((await run.result).output(count));
JS
```

### Python

The wheel includes the typed `cadre` package and the same executable:

```sh
uv venv --python 3.12
uv pip install --offline "$DIST"/cadre_dev-*.whl
.venv/bin/python <<'PY'
import asyncio
from cadre import Context, Session, Task

async def read(ctx: Context) -> list[str]:
    return ["red blue", "green yellow orange"]

documents = Task("documents", read)

async def words(ctx: Context) -> int:
    return sum(len(doc.split(" ")) for doc in ctx.output(documents))

async def main():
    count = Task("count", words, (documents,))
    async with Session() as session:
        run = await session.start([documents, count])
        print((await run.result()).output(count))

asyncio.run(main())
PY
```

`start` returns a run handle. The dependency list, not the order of the
tasks passed to `start`, makes `count` wait for `documents`. Read results
with the original task reference, not its string ID. For a single callback,
use `await session.runSlot(fn)` in Node or `await session.run_slot(fn)` in Python.

## Configure a session

Each session shares one scheduler across runs. For the subprocess SDKs, pass
one options object to `Session.open()` in Node or keyword arguments only
to `Session()` in Python. All options are optional.

| Node.js | Python | Purpose |
| --- | --- | --- |
| `runtime` | `runtime` | Absolute executable path instead of the bundled runtime. Neither SDK searches `PATH` or downloads a binary. |
| `lanes` | `lanes` | Callback slots by lane, e.g. `{"default": 1, "work": 4}`. |
| `policy` | `policy` | Grant commands and agents access to a dedicated directory and selected resources. Without a policy, only host callbacks run. |
| `repository` | `repository` | Trusted local Git repository for managed checkouts. Requires a writable policy with a separate checkout parent. |
| `onBeforeAttempt` | `on_before_attempt` | Await application approval before entering a scheduled callback. |
| `onAttemptCompleted` | `on_attempt_completed` | Await the application after successful validation and before releasing dependent work. |
| `onAttemptSettled` | `on_attempt_settled` | Observe each attempt's final scheduling decision without gating work. |

Use matching SDKs and runtime (**protocol 5** with `controlFlow`). Runs are in memory only.
This version removes workflow checkpoints and automatic restoration. Before
upgrading, reconcile outstanding effects using your previous ledger. Starting
a graph always starts a new execution. Read iteration and retry feedback
through `ctx.attempt.iteration` and `ctx.attempt.retry` instead of `ctx.iteration`
and `ctx.retry`.

## Build a workflow

- [Schedule work](docs/workflows.md#shared-scheduling). Set priorities and
  lanes, expand a manifest into parallel tasks or cancel a run. Callbacks run
  in your own process; keep the event loop responsive.
- [Compose a graph](docs/workflows.md#control-flow). Use `map` for ordered
  parallel results, `branch` to select one path and `loop` for bounded iteration.
- [Run commands and agents](docs/execution.md). Use `ctx.exec` and `ctx.agent`
  inside a task. Await each call so cancellation and cleanup finish before
  the callback returns. Validate an agent's complete response independently
  of any private transcript.
- [Work on a Git revision](docs/workflows.md#git-workspaces). Bind operations
  to a lease with `ctx.use(lease)`. A [verification loop](docs/workflows.md#verification-and-repair)
  can join offline checks and call a repair function before trying again.
- [Record attempts](docs/workflows.md#attempt-hooks). Use awaitable hooks
  to record business facts in your own store. After interruption, reconcile
  external effects and submit a new graph with only the remaining tasks.

The [migration guide](docs/migration.md) covers porting an existing
`@cadre-dev/framework` application and includes runnable examples.
The [developer guide](docs/development.md) covers building the SDKs,
running the [Factory](tests/integration/factory/) and
[migration](tests/integration/migration/) integration tests, and
[provider qualification](docs/development.md#provider-qualification).
