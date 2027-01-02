import asyncio
import json
import os
import sqlite3
import subprocess
import sys
from dataclasses import replace
from pathlib import Path
from typing import TypedDict

from cadre import (Agent, AgentError, AgentResult, Checkout, Context, Durability, Execution, ExecutionCancelled,
                   Launch, Policy, Recovery, RuntimeFailure,
                   Session, Snapshot, Task, UncertainAttempt, VerificationLoop, expand)
from fixture import Store

directory, base, scenario, phase = sys.argv[1:]
root = Path(directory)
db = sqlite3.connect(root / "ledger.db", isolation_level=None)
store = Store(db)


class BudgetExhausted(Exception):
    pass


def git(*args: str) -> str:
    return subprocess.check_output(["/usr/bin/git", "--no-replace-objects", *args],
                                   cwd=root / "branches/fix", text=True,
                                   env={"PATH": "/usr/bin:/bin", "GIT_CONFIG_NOSYSTEM": "1"}).rstrip()


def message(name: str, attempt: str, operation: str) -> str:
    return f"Factory {name} {attempt} {operation}"


def expected_head(snapshot: Snapshot) -> str:
    parent = snapshot["metadata"]["lastGoodCommitSha"]
    if not isinstance(parent, str):
        raise RuntimeError("Missing last good commit")
    intent = snapshot["metadata"].get("pendingCommit")
    if not intent:
        return parent
    # A commit can reach Git before either the receipt or the new head reaches SQLite.
    head = git("rev-parse", "refs/heads/fix")
    if (git("show", "-s", "--format=%P%n%B", head) != f"{parent}\n{intent['message']}"
            or git("diff-tree", "--no-commit-id", "--name-only", "-r", head) != "value"
            or git("ls-tree", head, "value") != f"100644 blob {intent['blob']}\tvalue"):
        raise RuntimeError("Unrecognized Factory commit")
    row = db.execute("SELECT head FROM commits WHERE attempt=?", (intent["attemptId"],)).fetchone()
    if row and row[0] != head:
        raise RuntimeError("Conflicting Factory receipt")
    return head


def receipt(name: str, attempt: str, operation: str, head: str) -> None:
    db.execute("INSERT INTO commits VALUES (?, ?, ?, ?) ON CONFLICT(attempt) DO NOTHING",
               (name, head, attempt, operation))
    row = db.execute("SELECT name, head, operation FROM commits WHERE attempt=?", (attempt,)).fetchone()
    if row != (name, head, operation):
        raise RuntimeError("Conflicting Factory receipt")


async def agent(ctx: Context, lease: Checkout, name: str, mode: str, options: Agent | None = None) -> AgentResult:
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
        result = await ctx.use(lease).agent({
            "program": "/tool", "args": [mode], "writable": mode not in ("scan", "plan"),
            "evidence": [log["id"] for f in ctx.failures if (log := f.get("log")) and log["complete"]],
            "network": scenario == "denied" and name == "repair",
        }, options or {"prompt": name})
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


async def edit(ctx: Context, lease: Checkout, name: str, mode: str) -> str:
    cp = ctx.checkpoint
    assert cp
    head = cp.get_metadata("lastGoodCommitSha", base)
    assert isinstance(head, str)
    await agent(ctx, lease, name, mode)
    attempt, operation = cp.attempt["attemptId"], cp.attempt["operationKey"]
    intent = {"attemptId": attempt, "message": message(name, attempt, operation), "blob": git("hash-object", "value")}
    cp.set_metadata("lastGoodCommitSha", head)
    cp.set_metadata("pendingCommit", intent)
    await cp.flush()
    commit = await ctx.use(lease).commit(intent["message"], expected_head=head)
    assert commit.clean
    if phase == name and scenario == "missing-receipt":
        os._exit(75)
    receipt(name, attempt, operation, commit.head)
    if phase == name:
        os._exit(75)
    cp.set_metadata("pendingCommit", None)
    cp.set_metadata("lastGoodCommitSha", commit.head)
    await cp.flush()
    return commit.head


async def check(ctx: Context, lease: Checkout) -> str:
    cp = ctx.checkpoint
    assert cp
    workspace = ctx.use(lease)
    info = await workspace.diff()
    # Recovery.complete restores the result, not the callback's unflushed metadata.
    if cp.get_metadata("pendingCommit"):
        assert info.clean and info.head == lease.head
        cp.set_metadata("pendingCommit", None)
        cp.set_metadata("lastGoodCommitSha", info.head)
        await cp.flush()
    assert info.clean and info.head == cp.get_metadata("lastGoodCommitSha")
    cp.set_metadata("checkedHead", info.head)
    if phase == "interrupt":
        await cp.flush()
        os._exit(75)

    def command(side: str) -> Launch:
        return {"program": "/usr/bin/python3", "args": ["-I", "check.py", side], "log": f"{side}-{ctx.iteration}"}

    failure = None if info.changed_paths == ("value",) else "unexpected change"
    report = await workspace.check((command("left"), command("right")),
                                   policies=[{"name": "diff-guard", "failure": failure}])
    assert report.get("revision") == info.head
    db.execute("INSERT INTO checks VALUES (?, ?, ?)", (ctx.iteration, info.head, json.dumps(report)))
    return info.head


async def repair(ctx: Context, lease: Checkout) -> str:
    assert len(ctx.failures) == 2
    return await edit(ctx, lease, "repair", "bad-repair" if scenario == "exhausted" else "repair")


async def publish(ctx: Context, lease: Checkout, verified_head: str) -> str:
    cp = ctx.checkpoint
    assert cp
    db.execute("INSERT INTO publication_calls VALUES (?, ?)",
               (cp.attempt["operationKey"], cp.attempt["attemptId"]))
    info = await ctx.use(lease).inspect()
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
    expected = expected_head(saved) if saved else None
    lease = await session.workspace.checkout("fix", base="main", base_sha=base, expected_head=expected)
    assert lease.clean
    proof = (await session.use(lease).verify()).get("proof")
    assert proof and proof["networkDenied"] and proof["protectedWriteDenied"] and proof["workspaceWritable"]
    db.execute("INSERT INTO openings VALUES (?, ?, ?)", (phase, lease.head, json.dumps(proof)))
    schema = json.loads(Path("tests/work-plan.json").read_text())

    async def plan(ctx: Context) -> WorkPlan:
        assert not saved, "planner unavailable after restart"
        result = await agent(ctx, lease, "plan", "plan", {
            "prompt": "Return a WorkPlan", "output": {"mode": "json", "schema": schema, "maxBytes": 150000},
            "transcript": "planner" if scenario == "recorded" else None})
        return result.decode(decode_plan)

    planned = Task("plan", plan, output_schema=schema)
    implemented = Task("implement", lambda ctx: edit(ctx, lease, "implement", ctx.output(planned)["edit"]), (planned,))
    verified = Task("verify", lambda ctx: check(ctx, lease), (implemented,), output_schema={"type": "string"})
    published = Task("publish", lambda ctx: publish(ctx, lease, ctx.output(verified)), (verified,))
    tasks = [planned, implemented, verified, published]
    loop = VerificationLoop(verified, "repair", lambda ctx: repair(ctx, lease), 1 if scenario == "no-repair" else 2)
    durable = Durability("factory", "1", "fix", store, replay_safe=(verified,))
    if phase == "publish" and saved and saved["attempts"] and saved["attempts"][0].get("callback") == "verify":
        durable = replace(durable, recovery=Recovery.invalidate(verified, saved["revision"]))

    entered, release = asyncio.Event(), asyncio.Event()

    async def background() -> None:
        snapshot = await session.workspace.private_checkout(base)

        async def begin(ctx: Context) -> list[str]:
            try:
                await agent(ctx, snapshot, "scan", "scan")
            finally:
                entered.set()
            await release.wait()
            return ["scan-next"]

        def unit(name: str) -> Task[AgentResult]:
            return Task(name, lambda ctx: agent(ctx, snapshot, name, "scan"))

        first = Task("scan", begin)
        following = expand("units", first, lambda ids: [unit(i) for i in ids])
        try:
            run = await session.start([first, following], priority=-1)
            results = await run.result()
            assert "scan-next" in results.output(following)
        finally:
            await session.use(snapshot).release()

    scan = None
    if not saved:
        scan = asyncio.create_task(background())
        scan.add_done_callback(lambda _: entered.set())
        await entered.wait()
        if scan.done():
            await scan
    try:
        fix = await session.start(tasks, durable=durable, loops=[loop], priority=10)
        release.set()
        if scan:
            await scan
        print((await fix.result()).output(published))
    except UncertainAttempt as error:
        attempt, operation = error.attempt["attemptId"], error.attempt["operationKey"]
        if not saved or error.revision != saved["revision"] or saved["attempts"] != [error.attempt]:
            raise
        info = await session.use(lease).inspect()
        if not info.clean or info.base_sha != base:
            raise
        name = error.attempt.get("callback") or error.attempt["task"]
        if name == "publish":
            row = db.execute("SELECT head FROM publications WHERE operation=?", (operation,)).fetchone()
            if not row or row[0] != info.head or info.head != saved["outputs"]["verify"]:
                raise
        elif name in ("implement", "repair"):
            intent = error.metadata.get("pendingCommit")
            if intent:
                if (not isinstance(intent, dict) or intent["attemptId"] != attempt
                        or intent["message"] != message(name, attempt, operation)):
                    raise
            elif db.execute("SELECT head FROM commits WHERE attempt=?", (attempt,)).fetchone() != (info.head,):
                raise
            receipt(name, attempt, operation, info.head)
        else:
            raise
        reconciled = replace(durable, recovery=Recovery.complete(error, info.head))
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
        await session.use(lease).release()


async def main() -> None:
    policy: Policy = {"root": str(root / "branches"), "writable": True,
                       "commandDirectory": str(root / "commands"),
                       "tool": str(Path("tests/acp_peer.py").resolve())}
    if scenario == "recorded" and phase == "interrupt":
        policy["transcriptDirectory"] = str(root / "logs")
    async with Session(runtime=os.environ.get("CADRE_RUNTIME"), policy=policy, repository=str(root / "repo")) as session:
        await execute(session)


try:
    asyncio.run(main())
finally:
    db.close()
