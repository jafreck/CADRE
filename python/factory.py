import asyncio
import json
import os
import sqlite3
import sys
from dataclasses import replace
from pathlib import Path

import wire
from cadre import Context, Durability, RuntimeFailure, Session, Task, UncertainAttempt, VerificationLoop
from fixture import Store

directory, base, scenario, phase = sys.argv[1:]
root = Path(directory)
db = sqlite3.connect(root / "ledger.db", isolation_level=None)
store = Store(db)


class BudgetExhausted(Exception):
    pass


async def agent(ctx: Context, name: str, mode: str) -> None:
    attempt = ctx.checkpoint.attempt["attemptId"] if ctx.checkpoint else name
    reservation = db.execute("INSERT INTO budget(attempt,name) SELECT ?,? WHERE (SELECT count(*) FROM budget WHERE state!='released') < ?",
                             (attempt, name, 3 if scenario == "budget" else 4))
    if not reservation.rowcount:
        raise BudgetExhausted()
    try:
        result = await ctx.agent({"program": "/tool", "args": [mode], "writable": mode != "scan",
                                  "network": scenario == "denied" and name == "repair"}, {"prompt": name})
    except (Exception, asyncio.CancelledError) as error:
        rejected = isinstance(error, RuntimeFailure) and error.problem["code"] == "LAUNCH_REJECTED"
        db.execute("UPDATE budget SET state=? WHERE attempt=? AND state='reserved'",
                   ("released" if rejected else "unknown", attempt))
        raise
    outcome = result.report.get("agent")
    assert outcome and result.invocation
    settled = db.execute("UPDATE budget SET state=?,invocation=?,tokens=? WHERE attempt=? AND state='reserved'",
                         ("settled" if outcome["launched"] else "released", result.invocation,
                          outcome["usage"].get("totalTokens"), attempt))
    assert settled.rowcount == 1 and outcome.get("stopReason") == "end_turn"


async def edit(ctx: Context, name: str, mode: str) -> str:
    cp = ctx.checkpoint
    assert cp
    head = cp.get_metadata("lastGoodCommitSha", base)
    assert isinstance(head, str)
    await agent(ctx, name, mode)
    commit = await ctx.workspace({"action": "commit", "expectedHead": head, "message": name})
    assert commit["clean"]
    db.execute("INSERT INTO commits VALUES (?, ?, ?)", (name, commit["head"], cp.attempt["attemptId"]))
    cp.set_metadata("lastGoodCommitSha", commit["head"])
    await cp.flush()
    return commit["head"]


async def check(ctx: Context) -> wire.Verification:
    cp = ctx.checkpoint
    assert cp
    info = await ctx.workspace({"action": "inspect"})
    assert info["clean"] and info["head"] == cp.get_metadata("lastGoodCommitSha")
    cp.set_metadata("checkedHead", info["head"])
    if phase == "interrupt":
        await cp.flush()
        os._exit(75)

    def command(side: str) -> wire.Launch:
        return {"program": "/usr/bin/python3", "args": ["-I", "check.py", side]}

    report = await ctx.check((command("left"), command("right")))
    db.execute("INSERT INTO checks VALUES (?, ?, ?)", (cp.iteration, info["head"], json.dumps(report)))
    return report


async def repair(ctx: Context) -> str:
    assert ctx.checkpoint and len(ctx.checkpoint.failures) == 2
    return await edit(ctx, "repair", "bad-repair" if scenario == "exhausted" else "repair")


async def publish(ctx: Context) -> str:
    cp = ctx.checkpoint
    assert cp
    info = await ctx.workspace({"action": "inspect"})
    assert info["clean"] and info["baseSha"] == base and info["head"] == cp.get_metadata("checkedHead")
    db.execute("INSERT INTO publications VALUES (?, ?) ON CONFLICT DO NOTHING",
               (cp.attempt["operationKey"], info["head"]))
    assert db.execute("SELECT head FROM publications WHERE operation=?",
                      (cp.attempt["operationKey"],)).fetchone()[0] == info["head"]
    if phase == "publish":
        os._exit(75)
    return info["head"]


async def execute(session: Session) -> None:
    saved = await store.load("fix")
    expected = saved["metadata"]["lastGoodCommitSha"] if saved else None
    lease = await session.workspace({"action": "checkout", "branch": "fix", "base": "main",
                                     "baseSha": base, "expectedHead": expected})
    assert lease["clean"]
    proof = (await session.verify()).get("proof")
    assert proof and proof["networkDenied"] and proof["protectedWriteDenied"] and proof["workspaceWritable"]
    db.execute("INSERT INTO openings VALUES (?, ?, ?)", (phase, lease["head"], json.dumps(proof)))
    implemented = Task("implement", lambda ctx: edit(ctx, "implement", "implement"))
    verified = Task("verify", check, (implemented,))
    published = Task("publish", publish, (verified,))
    tasks = [implemented, verified, published]
    loop = VerificationLoop(verified, Task("repair", repair), 1 if scenario == "no-repair" else 2)
    durable = Durability("factory", "1", "fix", store, replay_safe=("verify",), loops=(loop,))
    if phase == "publish" and saved:
        durable = replace(durable, recovery={"action": "invalidate", "task": "verify",
                                             "revision": saved["revision"]})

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
        fix = await session.start(tasks, durable=durable, priority=10)
        release.set()
        if scan:
            await scan.result()
        print((await fix.result()).output(published))
    except UncertainAttempt as error:
        assert error.attempt["task"] == "publish"
        row = db.execute("SELECT head FROM publications WHERE operation=?",
                         (error.attempt["operationKey"],)).fetchone()
        assert row and row[0] == lease["head"]
        reconciled = replace(durable, recovery={"action": "complete", "attemptId": error.attempt["attemptId"],
                                                "revision": error.revision, "value": row[0]})
        fix = await session.start(tasks, durable=reconciled, priority=10)
        print((await fix.result()).output(published))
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
        await session.workspace({"action": "release"})


async def main() -> None:
    policy: wire.Policy = {"root": str(root / "branches"), "writable": True,
                           "tool": str(Path("tests/acp_peer.py").resolve())}
    async with Session(str(Path("target/debug/cadre-runtime").resolve()), policy, str(root / "repo")) as session:
        await execute(session)


try:
    asyncio.run(main())
finally:
    db.close()
