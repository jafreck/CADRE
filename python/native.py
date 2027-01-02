import asyncio
import tempfile
from pathlib import Path

from cadre import Context, Execution, ExecutionCancelled, Launch, Policy, Session, Task, Update, VerificationLoop


def launch(mode: str) -> Launch:
    return {"program": "/tool", "args": [mode]}


async def main(root: str) -> None:
    policy: Policy = {"root": root, "writable": True, "tool": str(Path("tests/acp_peer.py").resolve())}
    async with Session(str(Path("target/debug/cadre-runtime").resolve()), policy) as session:
        proof = (await session.verify()).get("proof")
        assert proof and proof["networkDenied"] and proof["protectedWriteDenied"] and proof["workspaceWritable"]
        command = await session.exec({"program": "/usr/bin/python3",
            "args": ["-I", "-c", "import os; os.write(1,b'x'*100000); os.write(2,b'\\0'*100000)"]})
        assert command.report["stdoutTruncated"] and command.report["stderrTruncated"]
        assert command.stdout == b"x" * 65536 and command.stderr == b"\0" * 65536
        events: list[str] = []

        def observe(event: Update) -> None:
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

        pending = []

        async def unfinished(ctx: Context) -> str:
            started = asyncio.Event()

            async def child() -> None:
                started.set()
                result = await ctx.check([{"program": "/usr/bin/sleep", "args": ["20"]}])
                assert result["failures"] == [{"index": 0, "reason": "Cancelled"}]

            pending.append(asyncio.create_task(child()))
            await started.wait()
            return "too early"

        early = await session.start([Task("unfinished", unfinished)])
        try:
            await early.result()
        except RuntimeError as error:
            assert "unfinished runtime operations" in str(error)
        else:
            raise AssertionError("early return succeeded")
        await asyncio.gather(*pending)

        async def again(_: Context) -> int:
            return 2

        second = Task("again", again)
        assert (await (await session.start([second])).result()).output(second) == 2
        print("unfinished failed; session reusable")

        limited = await session.agent(launch("long-limit"), {"prompt": "test", "quotaKey": "shared"})
        outcome = limited.report.get("agent")
        assert outcome and outcome.get("retryAfterMs") == 60000
        log = Path(root, "log")
        before = log.read_text().count("launch\n")
        waiting = [asyncio.create_task(session.agent(launch("deltas"), {"prompt": "test", "quotaKey": "shared"}))
                   for _ in range(4)]

        async def independent(ctx: Context) -> Execution:
            return await ctx.agent(launch("deltas"), {"prompt": "test", "quotaKey": "other"})

        independent_task = Task("independent", independent)
        admitted = await asyncio.create_task(session.start([independent_task]))
        other = (await admitted.result()).output(independent_task)
        outcome = other.report.get("agent")
        assert outcome and outcome["usage"].get("inputTokens") == 150
        for waiter in waiting:
            waiter.cancel()
        for waiter in waiting:
            try:
                await waiter
            except ExecutionCancelled as cancelled:
                outcome = cancelled.execution.report.get("agent")
                assert outcome and not outcome["launched"]
            else:
                raise AssertionError("waiting agent launched")
        assert log.read_text().count("launch\n") == before + 1
        print("four waiting; other launched; zero waiting launches")

        repaired = False
        native = object()

        async def verify(ctx: Context) -> tuple[int, object]:
            success: Launch = {"program": "/usr/bin/true"}
            fail: Launch = {"program": "/usr/bin/false"}
            await ctx.check([success] if repaired else [fail, success, fail])
            return ctx.iteration, native

        async def repair(ctx: Context) -> None:
            nonlocal repaired
            assert [f["index"] for f in ctx.failures] == [0, 2]
            repaired = True

        body = Task("verify", verify)
        loop = await session.start([body], loops=[VerificationLoop(body, Task("repair", repair), 2)])
        assert (await loop.result()).output(body) == (2, native)
        print("three checks; repair; one check; native output")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        asyncio.run(main(directory))
