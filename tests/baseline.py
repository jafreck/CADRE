"""Descriptive installed-runtime timings, not machine-dependent pass thresholds."""
import asyncio
import json
import tempfile
from pathlib import Path
from statistics import median
from time import perf_counter_ns

from cadre import Context, ExecutionCancelled, Session


async def noop(_: Context) -> None:
    pass


async def measure(root: Path, logs: Path) -> None:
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
