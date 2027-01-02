"""Descriptive installed-runtime timings, not machine-dependent pass thresholds."""
import asyncio
import json
import resource
import tempfile
from pathlib import Path
from statistics import median
from time import perf_counter_ns

from cadre import Context, Durability, ExecutionCancelled, Session, Snapshot, Task, expand


async def noop(_: Context) -> None:
    pass


async def checkpoint_load() -> None:
    """Measure compact store traffic for one wide graph, without retaining its history."""
    class Store:
        writes = total = last = 0

        async def load(self, run_key: str) -> None:
            return None

        async def save(self, run_key: str, expected_revision: int, snapshot: Snapshot) -> int:
            assert expected_revision == self.writes
            self.last = len(json.dumps(snapshot, separators=(",", ":")).encode())
            self.total += self.last
            self.writes += 1
            return snapshot["revision"]

    async def discover(_: Context) -> str:
        return "x" * 100_000

    store = Store()
    manifest = Task("manifest", discover)
    children = expand("children", manifest, lambda _: [Task(f"child-{i}", noop) for i in range(320)])
    async with Session(lanes={"default": 4}) as session:
        start = perf_counter_ns()
        run = await session.start([manifest, children], durable=Durability("load", "1", "wide", store))
        outputs = await run.result()
        elapsed = perf_counter_ns() - start
        assert len(outputs.output(children)) == 320
    # Run first so the only reaped child is the runtime, without sandbox workers.
    print(json.dumps({"checkpointWrites": store.writes, "cumulativeBytes": store.total,
                      "finalBytes": store.last, "durableLeavesPerSecond": 320e9 / elapsed,
                      "runtimePeakKiB": resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss}))


async def measure(root: Path, logs: Path) -> None:
    await checkpoint_load()
    startup, callbacks, cancellation = [], [], []
    for _ in range(10):
        start = perf_counter_ns()
        async with Session():
            startup.append(perf_counter_ns() - start)
    async with Session(policy={"root": str(root), "writable": True, "tool": str(Path("tests/acp_peer.py").resolve()),
                               "transcriptDirectory": str(logs)}) as session:
        for _ in range(100):
            start = perf_counter_ns()
            await session.run_slot(noop)
            callbacks.append(perf_counter_ns() - start)
        for _ in range(3):
            ready = root / "ready"
            child = asyncio.create_task(session.agent({"program": "/tool", "args": ["ignore"]}, {"prompt": "wait"}))
            async with asyncio.timeout(10):
                while not ready.exists():
                    if child.done():
                        await child
                        raise AssertionError("premature exit")
                    await asyncio.sleep(.005)
            start = perf_counter_ns()
            child.cancel()
            try:
                await child
            except ExecutionCancelled as exc:
                assert exc.execution.report["status"] == "cancelled"
                cancellation.append(perf_counter_ns() - start)
            else:
                raise AssertionError("agent ignored cancellation")
            ready.unlink()
        samples: list[list[int]] = [[], []]
        for i in range(10):
            log = f"trial{i}" if i % 2 else None
            start = perf_counter_ns()
            await session.agent({"program": "/tool", "args": ["audit"]}, {"prompt": "audit", "transcript": log})
            samples[i % 2].append(perf_counter_ns() - start)
    terminal = json.loads(Path("target/factory-node.json").read_text())["recorded"]["terminal"]
    print(json.dumps({
        "startupMs": median(startup) / 1e6, "slotRoundTripUs": median(callbacks) / 1e3,
        "cancelToReapedMs": median(cancellation) / 1e6,
        "factoryCheckpointBytes": len(json.dumps(terminal, separators=(",", ":")).encode()),
        "unrecordedMs": median(samples[0]) / 1e6, "recordedMs": median(samples[1]) / 1e6,
        "transcriptBytes": (logs / "trial9.transcript").stat().st_size,
    }))


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work, tempfile.TemporaryDirectory() as logs:
        asyncio.run(measure(Path(work), Path(logs)))
