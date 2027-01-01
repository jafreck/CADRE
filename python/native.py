import asyncio
import tempfile
from pathlib import Path

import wire
from cadre import Context, Execution, Session, Task


def launch(mode: str) -> wire.Launch:
    return {"program": "/tool", "args": [mode]}


async def main(root: str) -> None:
    policy: wire.Policy = {"root": root, "writable": True, "tool": str(Path("tests/acp_peer.py").resolve())}
    async with Session(str(Path("target/debug/cadre-runtime").resolve()), policy) as session:
        proof = (await session.verify()).get("proof")
        assert proof and proof["networkDenied"] and proof["protectedWriteDenied"] and proof["workspaceWritable"]
        command = await session.exec({"program": "/usr/bin/python3",
            "args": ["-I", "-c", "import os; os.write(1,b'x'*100000); os.write(2,b'\\0'*100000)"]})
        assert command.report["stdoutTruncated"] and command.report["stderrTruncated"]
        assert command.stdout == b"x" * 65536 and command.stderr == b"\0" * 65536
        events: list[str] = []

        def observe(event: wire.Update) -> None:
            if event["type"] == "message":
                events.append(event["text"])
            if event["type"] == "usage":
                events.append(str(event["usage"].get("inputTokens")))

        direct = await session.agent(launch("deltas"), {"prompt": "test"}, observe)
        agent = direct.report.get("agent")
        assert agent and agent["usage"].get("inputTokens") == 150 and direct.invocation is None

        async def work(ctx: Context) -> int | None:
            result = await ctx.agent(launch("totals"), {"prompt": "test"}, observe)
            outcome = result.report.get("agent")
            assert result.invocation and outcome
            return outcome["usage"].get("inputTokens")

        task = Task("work", work)
        run = await session.start([task])
        assert (await run.result()).output(task) == 150
        assert events == ["begin", "100", "150", "end"] * 2
        print(*events)
        entered = asyncio.Event()

        async def stalled(ctx: Context) -> Execution:
            return await ctx.agent(launch("flood"), {"prompt": "test"}, lambda _: entered.set())

        async def following(ctx: Context) -> Execution:
            return await ctx.exec({"program": "/usr/bin/flock", "args": ["-n", "alive", "/usr/bin/true"]})

        active = await session.start([Task("stalled", stalled)])
        await entered.wait()
        after = Task("next", following)
        waiter = await session.start([after])
        await active.cancel()
        try:
            await active.result()
        except asyncio.CancelledError:
            pass
        else:
            raise AssertionError("cancellation lost")
        assert (await waiter.result()).output(after).report.get("exitCode") == 0
        print("cancelled reaped next")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        asyncio.run(main(directory))
