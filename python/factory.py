import asyncio
import json
import os
import sqlite3
import sys
from dataclasses import replace
from pathlib import Path
from typing import TypedDict

from cadre import (Agent, AgentError, AgentResult, Context, Durability, Execution, ExecutionCancelled,
                   Launch, Policy, Recovery, RuntimeFailure,
                   Session, Task, UncertainAttempt, VerificationLoop)
from fixture import Store

directory, base, scenario, phase = sys.argv[1:]
root = Path(directory)
db = sqlite3.connect(root / "ledger.db", isolation_level=None)
store = Store(db)


class BudgetExhausted(Exception):
    pass


async def agent(ctx: Context, name: str, mode: str, options: Agent | None = None) -> AgentResult:
    attempt = ctx.checkpoint.attempt["attemptId"] if ctx.checkpoint else name
    reservation = db.execute("INSERT INTO budget(attempt,name) SELECT ?,? WHERE (SELECT count(*) FROM budget WHERE state!='released') < ?",
                             (attempt, name, 4 if scenario == "budget" else 5))
    if not reservation.rowcount:
        raise BudgetExhausted()

    def settle(execution: Execution | None, rejected: bool = False) -> None:
        outcome = execution.report.get("agent") if execution else None
        state = "settled" if outcome and outcome["launched"] else "released" if outcome or rejected else "unknown"
        row = db.execute("UPDATE budget SET state=?,invocation=?,tokens=? WHERE attempt=? AND state='reserved'",
                         (state, execution and execution.invocation, outcome and outcome["usage"].get("totalTokens"), attempt))
        assert row.rowcount == 1

    try:
        result = await ctx.agent({"program": "/tool", "args": [mode], "writable": mode not in ("scan", "plan"),
                                  "network": scenario == "denied" and name == "repair"}, options or {"prompt": name})
    except (AgentError, ExecutionCancelled) as error:
        settle(error.execution)
        raise
    except (Exception, asyncio.CancelledError) as error:
        settle(None, isinstance(error, RuntimeFailure) and error.problem["code"] == "LAUNCH_REJECTED")
        raise
    settle(result)
    outcome = result.report.get("agent")
    assert outcome and outcome.get("stopReason") == "end_turn"
    return result


class WorkPlan(TypedDict):
    edit: str
    details: str


def decode_plan(value: object) -> WorkPlan:
    assert isinstance(value, dict) and isinstance(value["edit"], str) and isinstance(value["details"], str)
    return {"edit": value["edit"], "details": value["details"]}


async def edit(ctx: Context, name: str, mode: str) -> str:
    cp = ctx.checkpoint
    assert cp
    head = cp.get_metadata("lastGoodCommitSha", base)
    assert isinstance(head, str)
    await agent(ctx, name, mode)
    commit = await ctx.workspace.commit(name, expected_head=head)
    assert commit.clean
    db.execute("INSERT INTO commits VALUES (?, ?, ?)", (name, commit.head, cp.attempt["attemptId"]))
    cp.set_metadata("lastGoodCommitSha", commit.head)
    await cp.flush()
    return commit.head


async def check(ctx: Context) -> str:
    cp = ctx.checkpoint
    assert cp
    info = await ctx.workspace.inspect()
    assert info.clean and info.head == cp.get_metadata("lastGoodCommitSha")
    cp.set_metadata("checkedHead", info.head)
    if phase == "interrupt":
        await cp.flush()
        os._exit(75)

    def command(side: str) -> Launch:
        return {"program": "/usr/bin/python3", "args": ["-I", "check.py", side]}

    report = await ctx.check((command("left"), command("right")))
    db.execute("INSERT INTO checks VALUES (?, ?, ?)", (ctx.iteration, info.head, json.dumps(report)))
    return info.head


async def repair(ctx: Context) -> str:
    assert len(ctx.failures) == 2
    return await edit(ctx, "repair", "bad-repair" if scenario == "exhausted" else "repair")


async def publish(ctx: Context, verified_head: str) -> str:
    cp = ctx.checkpoint
    assert cp
    info = await ctx.workspace.inspect()
    assert info.clean and info.base_sha == base and info.head == verified_head
    db.execute("INSERT INTO publications VALUES (?, ?) ON CONFLICT DO NOTHING",
               (cp.attempt["operationKey"], info.head))
    assert db.execute("SELECT head FROM publications WHERE operation=?",
                      (cp.attempt["operationKey"],)).fetchone()[0] == info.head
    if phase == "publish":
        os._exit(75)
    return info.head


async def execute(session: Session) -> None:
    saved = await store.load("fix")
    expected = saved["metadata"]["lastGoodCommitSha"] if saved else None
    lease = await session.workspace.checkout("fix", base="main", base_sha=base, expected_head=expected)
    assert lease.clean
    proof = (await session.verify()).get("proof")
    assert proof and proof["networkDenied"] and proof["protectedWriteDenied"] and proof["workspaceWritable"]
    db.execute("INSERT INTO openings VALUES (?, ?, ?)", (phase, lease.head, json.dumps(proof)))
    schema = json.loads(Path("tests/work-plan.json").read_text())

    async def plan(ctx: Context) -> WorkPlan:
        assert not saved, "planner unavailable after restart"
        result = await agent(ctx, "plan", "plan", {
            "prompt": "Return a WorkPlan", "output": {"mode": "json", "schema": schema, "maxBytes": 150000},
            "transcript": "planner" if scenario == "recorded" else None})
        return result.decode(decode_plan)

    planned = Task("plan", plan, output_schema=schema)
    implemented = Task("implement", lambda ctx: edit(ctx, "implement", ctx.output(planned)["edit"]), (planned,))
    verified = Task("verify", check, (implemented,))
    published = Task("publish", lambda ctx: publish(ctx, ctx.output(verified)), (verified,))
    tasks = [planned, implemented, verified, published]
    loop = VerificationLoop(verified, Task("repair", repair), 1 if scenario == "no-repair" else 2)
    durable = Durability("factory", "1", "fix", store, replay_safe=(verified,))
    if phase == "publish" and saved:
        durable = replace(durable, recovery=Recovery.invalidate(verified, saved["revision"]))

    entered, release = asyncio.Event(), asyncio.Event()

    async def begin(ctx: Context) -> None:
        try:
            await agent(ctx, "scan", "scan")
        finally:
            entered.set()
        await release.wait()

    scan = None
    if not saved:
        first = Task("scan", begin)
        following = Task("scan-next", lambda ctx: agent(ctx, "scan-next", "scan"), (first,))
        scan = await session.start([first, following], priority=-1)
        await entered.wait()
    try:
        fix = await session.start(tasks, durable=durable, loops=[loop], priority=10)
        release.set()
        if scan:
            await scan.result()
        print((await fix.result()).output(published))
    except UncertainAttempt as error:
        assert error.attempt["task"] == "publish"
        row = db.execute("SELECT head FROM publications WHERE operation=?",
                         (error.attempt["operationKey"],)).fetchone()
        assert row and row[0] == lease.head
        reconciled = replace(durable, recovery=Recovery.complete(error, row[0]))
        fix = await session.start(tasks, durable=reconciled, loops=[loop], priority=10)
        restored = await fix.result()
        assert restored.output(planned)["details"] == "x" * 100000
        print(restored.output(published))
    except RuntimeError as error:
        rejected = isinstance(error.__cause__, RuntimeFailure) and error.__cause__.problem["code"] == "LAUNCH_REJECTED"
        if str(error) != "verification exhausted" and not isinstance(error.__cause__, BudgetExhausted) and not rejected:
            raise
        print(str(error))
        sys.exit(2)
    finally:
        async def free(_: Context) -> bool:
            return True

        probe = Task("free", free)
        assert (await (await session.start([probe])).result()).output(probe)
        await session.workspace.release()


async def main() -> None:
    policy: Policy = {"root": str(root / "branches"), "writable": True,
                           "tool": str(Path("tests/acp_peer.py").resolve())}
    if scenario == "recorded" and phase == "interrupt":
        policy["transcriptDirectory"] = str(root / "logs")
    async with Session(str(Path("target/debug/cadre-runtime").resolve()), policy, str(root / "repo")) as session:
        await execute(session)


try:
    asyncio.run(main())
finally:
    db.close()
