import asyncio
import json
import os
import sqlite3
import subprocess
import sys
from pathlib import Path
from typing import TypedDict

from cadre import (Agent, AgentError, AgentResult, Attempt, Checkout, CompletedAttempt, Context, Execution,
                   ExecutionCancelled, Launch, Policy, RuntimeFailure, Session, Task, VerificationLoop, expand)

directory, base, scenario, phase = sys.argv[1:]
root = Path(directory)
db = sqlite3.connect(root / "ledger.db", isolation_level=None)
checked = db.execute("SELECT count(*) FROM checks").fetchone()[0]
tracked = {"plan", "implement", "verify", "repair", "publish"}


def attempt_id(event: Attempt) -> str:
    return f"{phase}:{event.invocation}"


def last_head() -> str:
    row = db.execute("SELECT head FROM commits ORDER BY rowid DESC LIMIT 1").fetchone()
    return row[0] if row else base


def record(attempt: str, result: object) -> None:
    row = db.execute("UPDATE work SET result=? WHERE attempt=? AND result IS NULL", (json.dumps(result), attempt))
    if row.rowcount != 1:
        raise RuntimeError("Missing or settled Factory attempt")


async def before(event: Attempt) -> None:
    if event.callback in tracked:
        db.execute("INSERT INTO work(attempt, name) VALUES (?, ?)", (attempt_id(event), event.callback))
        if phase == f"{event.callback}-start":
            os._exit(75)


async def completed(event: CompletedAttempt) -> None:
    if event.callback in tracked:
        record(attempt_id(event), last_head() if event.callback == "repair" else event.output)
        if phase == "verified" and event.callback == "verify":
            os._exit(75)


class BudgetExhausted(Exception):
    pass


def git(*args: str) -> str:
    return subprocess.check_output(["/usr/bin/git", "--no-replace-objects", *args],
                                   cwd=root / "repo", text=True,
                                   env={"PATH": "/usr/bin:/bin", "GIT_CONFIG_NOSYSTEM": "1"}).rstrip()


def message(name: str, attempt: str) -> str:
    return f"Factory {name} {attempt} fix/{name}"


def expected_head(name: str, attempt: str, parent: str, tree: str) -> str:
    head = git("rev-parse", "refs/heads/fix")
    if (git("show", "-s", "--format=%P%n%B", head) != f"{parent}\n{message(name, attempt)}"
            or git("diff-tree", "--no-commit-id", "--name-only", "-r", head) != "value"
            or git("rev-parse", f"{head}^{{tree}}") != tree):
        raise RuntimeError("Unrecognized Factory commit")
    row = db.execute("SELECT head FROM commits WHERE attempt=?", (attempt,)).fetchone()
    if row and row[0] != head:
        raise RuntimeError("Conflicting Factory receipt")
    return head


def receipt(name: str, attempt: str, head: str) -> None:
    operation = f"fix/{name}"
    db.execute("INSERT INTO commits VALUES (?, ?, ?, ?) ON CONFLICT(attempt) DO NOTHING",
               (name, head, attempt, operation))
    row = db.execute("SELECT name, head, operation FROM commits WHERE attempt=?", (attempt,)).fetchone()
    if row != (name, head, operation):
        raise RuntimeError("Conflicting Factory receipt")


async def agent(ctx: Context, lease: Checkout, name: str, mode: str, options: Agent | None = None) -> AgentResult:
    attempt = attempt_id(ctx.attempt)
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
    if phase == f"{name}-unsettled":
        os._exit(75)
    settle(result)
    if phase == f"{name}-settled":
        os._exit(75)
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
    attempt = attempt_id(ctx.attempt)
    head = last_head()
    await agent(ctx, lease, name, mode)
    workspace = ctx.use(lease)
    tree = (await workspace.stage(expected_head=head)).staged_tree
    assert tree
    row = db.execute("UPDATE work SET parent=?, tree=? WHERE attempt=?", (head, tree, attempt))
    if row.rowcount != 1:
        raise RuntimeError("Missing Factory intent")
    commit = await workspace.commit(message(name, attempt), expected_head=head, expected_tree=tree)
    assert commit.clean
    if phase == name and scenario == "missing-receipt":
        os._exit(75)
    receipt(name, attempt, commit.head)
    if phase == name:
        os._exit(75)
    return commit.head


async def check(ctx: Context, lease: Checkout) -> str:
    workspace = ctx.use(lease)
    info = await workspace.diff()
    assert info.clean and info.head == last_head()
    if phase == "interrupt":
        os._exit(75)
    iteration = checked + ctx.attempt.iteration

    def command(side: str) -> Launch:
        return {"program": "/usr/bin/python3", "args": ["-I", "check.py", side], "log": f"{side}-{iteration}"}

    failure = None if info.changed_paths == ("value",) else "unexpected change"
    report = await workspace.check((command("left"), command("right")),
                                   policies=[{"name": "diff-guard", "failure": failure}])
    assert report.get("revision") == info.head
    if phase == "logs":
        os._exit(75)
    db.execute("INSERT INTO checks VALUES (?, ?, ?, ?)", (iteration, info.head, json.dumps(report), attempt_id(ctx.attempt)))
    if phase == "checked" and not report["failures"]:
        os._exit(75)
    return info.head


async def repair(ctx: Context, lease: Checkout) -> str:
    assert len(ctx.failures) == 2
    return await edit(ctx, lease, "repair", "bad-repair" if scenario == "exhausted" else "repair")


async def publish(ctx: Context, lease: Checkout, verified_head: str) -> str:
    db.execute("INSERT INTO publication_calls VALUES ('fix/publish', ?)", (attempt_id(ctx.attempt),))
    info = await ctx.use(lease).inspect()
    assert info.clean and info.base_sha == base and info.head == verified_head
    db.execute("INSERT INTO publications VALUES ('fix/publish', ?) ON CONFLICT DO NOTHING", (info.head,))
    assert db.execute("SELECT head FROM publications WHERE operation='fix/publish'").fetchone()[0] == info.head
    if phase == "publish":
        os._exit(75)
    return info.head


async def execute(session: Session) -> None:
    reopened = db.execute("SELECT 1 FROM openings LIMIT 1").fetchone()
    saved = db.execute("SELECT result FROM work WHERE name='plan' AND result IS NOT NULL").fetchone()
    pending = db.execute("SELECT name, attempt, parent, tree, state FROM pending").fetchone()
    expected = last_head() if reopened else None
    if pending:
        name, attempt, parent, tree, state = pending
        if not tree:
            raise RuntimeError(f"Factory {name} requires reconciliation ({state})")
        expected = expected_head(name, attempt, parent, tree)
    lease = await session.workspace.checkout("fix", base="main", base_sha=base, expected_head=expected)
    assert lease.clean
    if pending:
        receipt(pending[0], pending[1], lease.head)
        record(pending[1], lease.head)
    verified = db.execute("SELECT head, attempt, result FROM verified").fetchone()
    if verified:
        head, attempt, result = verified
        if head != lease.head or result not in (None, json.dumps(lease.head)):
            raise RuntimeError("Unconfirmed Factory verification")
        if result is None:
            record(attempt, lease.head)
    proof = (await session.use(lease).verify()).get("proof")
    assert proof and proof["networkDenied"] and proof["protectedWriteDenied"] and proof["workspaceWritable"]
    db.execute("INSERT INTO openings VALUES (?, ?, ?)", (phase, lease.head, json.dumps(proof)))
    schema = json.loads(Path("tests/fixtures/work-plan.json").read_text())

    async def plan(ctx: Context) -> WorkPlan:
        assert not saved, "planner unavailable after restart"
        result = await agent(ctx, lease, "plan", "plan", {
            "prompt": "Return a WorkPlan", "output": {"mode": "json", "schema": schema, "maxBytes": 150000},
            "transcript": "planner" if scenario == "recorded" else None})
        return result.decode(decode_plan)

    planned = Task("plan", plan, output_schema=schema)
    async def implement(ctx: Context) -> str:
        return await edit(ctx, lease, "implement", work["edit"])

    implemented = Task("implement", implement)
    remaining = (implemented,) if last_head() == base else ()
    verify = Task("verify", lambda ctx: check(ctx, lease), remaining, output_schema={"type": "string"})
    published = Task("publish", lambda ctx: publish(ctx, lease, verified[0] if verified else ctx.output(verify)),
                     () if verified else (verify,))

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

    if saved:
        work = decode_plan(json.loads(saved[0]))
    elif reopened:
        work = (await (await session.start([planned])).result()).output(planned)
    else:
        scan = asyncio.create_task(background())
        scan.add_done_callback(lambda _: entered.set())
        await entered.wait()
        if scan.done():
            await scan
        planning = await session.start([planned], priority=10)
        release.set()
        await scan
        work = (await planning.result()).output(planned)
    try:
        prior = db.execute("SELECT attempt, result FROM work WHERE name='publish' ORDER BY rowid DESC LIMIT 1").fetchone()
        publication = db.execute("SELECT head FROM publications WHERE operation='fix/publish'").fetchone()
        if publication or (prior and prior[1] is not None):
            if not prior or not verified or publication != (lease.head,):
                raise RuntimeError("Unconfirmed Factory publication")
            if prior[1] is None:
                record(prior[0], lease.head)
            else:
                assert prior[1] == json.dumps(lease.head)
            print(lease.head)
            return
        if verified:
            fix = await session.start([published], priority=10)
        else:
            assert not prior, "Unverified Factory publication"
            limit = (1 if scenario == "no-repair" else 2) - checked
            if limit <= 0:
                raise RuntimeError("verification exhausted")
            loop = VerificationLoop(verify, "repair", lambda ctx: repair(ctx, lease), limit)
            fix = await session.start([*remaining, verify, published], loops=[loop], priority=10)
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
        await session.use(lease).release()


async def main() -> None:
    policy: Policy = {"root": str(root / "branches"), "writable": True,
                       "commandDirectory": str(root / "commands" / phase),
                       "tool": str(Path("tests/fixtures/acp_peer.py").resolve())}
    if scenario == "recorded" and phase == "interrupt":
        policy["transcriptDirectory"] = str(root / "logs")
    async with Session(runtime=os.environ.get("CADRE_RUNTIME"), policy=policy, repository=str(root / "repo"),
                       on_before_attempt=before, on_attempt_completed=completed) as session:
        await execute(session)


try:
    asyncio.run(main())
finally:
    db.close()
