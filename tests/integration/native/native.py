import asyncio
import json
import os
import tempfile
from pathlib import Path

from cadre import (Agent, AgentError, Context, Execution, ExecutionCancelled, Launch, Policy, Session, Task,
                   VerificationError, VerificationLoop, agent_task, command_task)


def launch(mode: str) -> Launch:
    return {"program": "/tool", "args": [mode]}


async def main(root: str, logs: str, commands: str) -> None:
    oracle = Path("tests/fixtures/oracle.py").read_text()

    def args(mode: str) -> list[str]:
        return ["-I", "-c", oracle, mode]

    policy: Policy = {"root": root, "writable": True, "tool": str(Path("tests/fixtures/acp_peer.py").resolve()),
                      "commandDirectory": commands, "services": {"oracle": {"program": "/usr/bin/python3", "args": args("serve")}},
                      "transcriptDirectory": logs, "maxResultBytes": 9 * 1024**2}
    async with Session(runtime=os.environ.get("CADRE_RUNTIME"), policy=policy) as session:
        proof = (await session.verify()).get("proof")
        assert proof and proof["networkDenied"] and proof["protectedWriteDenied"] and proof["workspaceWritable"]
        command = await session.exec({"program": "/usr/bin/python3",
            "args": ["-I", "-c", "import os; os.write(1,b'x'*100000); os.write(2,b'\\0'*100000)"]})
        assert command.report["stdoutTruncated"] and command.report["stderrTruncated"]
        assert command.stdout == b"x" * 65536 and command.stderr == b"\0" * 65536

        async def check_oracle(ctx: Context) -> None:
            report = await ctx.check([{"program": "/usr/bin/python3", "args": args("verify"), "scratch": True,
                                       "services": ["oracle"], "log": "comparison"}])
            assert report["failures"] == [{"index": 0, "reason": "exit 7", "log": {"id": "comparison", "complete": True}}]
            broken = await ctx.exec({"program": "/usr/bin/python3", "args": args("fail"), "scratch": True,
                                     "services": ["oracle"], "timeoutMs": 5000})
            assert broken.report.get("serviceError") == "SERVICE_EXITED"

        await (await session.start([Task("oracle", check_oracle)])).result()
        tail = await session.exec({"program": "/usr/bin/tail", "args": ["-c", "14", "/evidence/comparison/stdout"],
                                   "evidence": ["comparison"], "writable": False})
        assert tail.stdout == b"REFERENCE_END\n"
        print("oracle offline; tail preserved; service failure detected")

        async def lost_log(ctx: Context) -> None:
            partial = Path(commands, "lost.partial/stdout")
            recording = asyncio.create_task(ctx.check([
                {"program": "/usr/bin/sh", "args": ["-c", "while [ ! -f removed ]; do sleep .01; done; exit 7"], "log": "lost"},
                {"program": "/usr/bin/true"},
            ]))
            while not partial.exists():
                if recording.done():
                    await recording
                    raise AssertionError("recording finished before removal")
                await asyncio.sleep(.005)
            partial.unlink()
            Path(root, "removed").touch()
            await recording

        lost = await session.start([Task("lost-log", lost_log)])
        try:
            await lost.result()
        except RuntimeError as error:
            assert isinstance(error.__cause__, VerificationError)
            assert str(error) == str(error.__cause__) == "RECORDING_FAILED"
            facts = error.__cause__.verification["commands"]
            assert [c.get("exitCode") for c in facts] == [7, 0]
            assert facts[0].get("log") == {"id": "lost", "complete": False}
        else:
            raise AssertionError("incomplete command log accepted")
        text: Agent = {"prompt": "test", "output": {"mode": "text", "maxBytes": 8}}
        large = await session.agent(launch("large-text"), {
            "prompt": "test", "output": {"mode": "text", "maxBytes": 8 * 1024**2 + 1}})
        assert large.output == "x" * (8 * 1024**2) + "!"
        direct = await session.agent(launch("deltas"), text)
        assert direct.output == "beginend"
        agent = direct.report.get("agent")
        assert agent and agent["usage"].get("inputTokens") == 150 and direct.invocation is None

        work = agent_task("work", launch("totals"), {**text, "transcript": "totals"})
        nonzero = command_task("nonzero", {"program": "/usr/bin/false", "log": "nonzero"}, [work])
        outputs = await (await session.start([work, nonzero])).result()
        result = outputs.output(work)
        outcome = result.report.get("agent")
        assert result.invocation and outcome
        log = outcome.get("transcript")
        assert result.output == direct.output and log and log["complete"]
        assert outcome["usage"].get("inputTokens") == 150
        command_result = outputs.output(nonzero)
        command_log = command_result.report.get("log")
        assert command_result.invocation and command_log and command_log["complete"]
        assert command_result.report.get("exitCode") == 1

        consumed = False

        async def consume(_: Context) -> None:
            nonlocal consumed
            consumed = True

        bad = agent_task("invalid", launch("invalid"), {"prompt": "test", "output": {"mode": "json", "maxBytes": 1024,
                         "schema": {"type": "object", "properties": {"edit": {"type": "string"}}}}})
        blocked = await session.start([bad, Task("consumer", consume, (bad,))])
        try:
            await blocked.result()
        except RuntimeError as error:
            assert isinstance(error.__cause__, AgentError)
            failed = error.__cause__.execution.report.get("agent")
            assert failed and failed.get("errorCode") == "INVALID_RESULT"
        else:
            raise AssertionError("invalid result accepted")
        assert not consumed
        print("beginend 150; recorded 150; invalid blocked")

        roles = json.loads(Path("tests/fixtures/role-schemas.json").read_text())
        for name, case in roles.items():
            schema = roles[case.get("schemaFrom", name)]["schema"]
            request: Agent = {"prompt": json.dumps(case["valid"]),
                              "output": {"mode": "json", "maxBytes": 8192, "schema": schema}}
            result = await session.agent(launch("role"), request)
            assert result.output == case["valid"]
            request["prompt"] = json.dumps(case["invalid"])
            try:
                await session.agent(launch("role"), request)
            except AgentError as invalid_role:
                assert str(invalid_role) == "INVALID_RESULT"
            else:
                raise AssertionError("invalid role accepted")
        receipts: dict[int, str] = {}

        async def correct(ctx: Context) -> object:
            correction = ctx.attempt.retry and ctx.attempt.retry["code"] == "INVALID_RESULT"
            try:
                response = await ctx.agent(launch("role" if ctx.attempt.retry else "brief-limit"), {
                    "prompt": "42" if correction else "false", "transcript": f"attempt-{len(receipts)}",
                    "output": {"mode": "json", "maxBytes": 1024, "schema": {"type": "integer"}}})
            except AgentError as failure:
                attempt = failure.execution.report.get("agent")
                assert failure.execution.invocation and attempt and attempt["launched"]
                receipts[failure.execution.invocation] = str(failure)
                raise
            assert ctx.attempt.retry and ctx.attempt.retry["corrections"] == ctx.attempt.retry["infrastructure"] == 1
            assert response.invocation
            receipts[response.invocation] = response.report["status"]
            return response.output

        corrected = Task("correct", correct, retry={"infrastructure": 1, "corrections": 1, "delayMs": 5})
        recovered = await session.start([corrected])
        assert (await recovered.result()).output(corrected) == 42
        assert list(receipts.values()) == ["RATE_LIMITED", "INVALID_RESULT", "completed"]
        assert all(Path(logs, f"attempt-{i}.transcript").exists() for i in range(3))
        print(f"roles={len(roles)} {' -> '.join(receipts.values())}")

        retry_started = asyncio.Event()
        attempts = 0

        async def cooling(ctx: Context) -> Execution:
            nonlocal attempts
            attempts += 1
            retry_started.set()
            return await ctx.agent(launch("long-limit"), {"prompt": "test"})

        retrying = Task("backoff", cooling, retry={"infrastructure": 1, "corrections": 0, "delayMs": 5})
        backing_off = await session.start([retrying])
        await retry_started.wait()

        async def stop_retry(_: Context) -> None:
            await backing_off.cancel()

        await session.run_slot(stop_retry)
        try:
            await backing_off.result()
        except asyncio.CancelledError:
            assert attempts == 1
        else:
            raise AssertionError("retry survived cancellation")

        async def stalled(ctx: Context) -> Execution:
            return await ctx.agent(launch("flood"), {"prompt": "test", "transcript": "flood"})

        async def following(ctx: Context) -> Execution:
            return await ctx.exec({"program": "/usr/bin/flock", "args": ["-n", "alive", "/usr/bin/true"]})

        active = await session.start([Task("stalled", stalled)])
        while not Path(root, "ready").exists():
            await asyncio.sleep(.005)
        after = Task("next", following)
        waiter = await session.start([after])
        await active.cancel()
        try:
            await active.result()
        except asyncio.CancelledError:
            pass
        else:
            raise AssertionError("cancellation lost")
        assert Path(logs, "flood.transcript").exists()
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

        try:
            await session.agent(launch("long-limit"), {"prompt": "test", "quotaKey": "shared"})
        except AgentError as limited:
            outcome = limited.execution.report.get("agent")
            assert outcome and outcome.get("retryAfterMs") == 60000
        else:
            raise AssertionError("rate limit not reported")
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
        await asyncio.sleep(0)
        for waiter in waiting:
            waiter.cancel()
        assert await session.run_slot(again) == 2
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
            return ctx.attempt.iteration, native

        async def repair(ctx: Context) -> None:
            nonlocal repaired
            assert [f["index"] for f in ctx.failures] == [0, 2]
            repaired = True

        body = Task("verify", verify)
        loop = await session.start([body], loops=[VerificationLoop(body, "repair", repair, 2)])
        assert (await loop.result()).output(body) == (2, native)
        print("three checks; repair; one check; native output")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory, tempfile.TemporaryDirectory() as logs, tempfile.TemporaryDirectory() as commands:
        asyncio.run(main(directory, logs, commands))
