"""A migration owns its Git history, repair budget and restart decisions."""
import asyncio
import json
import os
import sqlite3
import subprocess
import sys
from pathlib import Path

from cadre import Context, Session, Task, expand

root = Path(sys.argv[1])
repo = root / "repo"
ref = "refs/heads/migration"
roles = json.loads(Path("tests/role-schemas.json").read_text())
db = sqlite3.connect(root / "migration.db", isolation_level=None)
prior = dict(db.execute("SELECT name, value FROM receipts"))
grants: list[str] = []


def record(name: str, value: str) -> str:
    db.execute("INSERT INTO receipts VALUES (?, ?)", (name, value))
    return value


def git(*args: str) -> str:
    return subprocess.check_output(["/usr/bin/git", "-C", repo, *args], text=True,
                                   env={"PATH": "/usr/bin:/bin", "GIT_CONFIG_NOSYSTEM": "1"}).strip()


def advance(head: str, expected: str) -> None:
    git("update-ref", ref, head, expected)


# The planner can select work, not shell commands or arbitrary target paths.
edits = {
    "header": ("left", "cp /inputs/attachment left"),
    "T-2": ("right", "echo draft > right"),
    "T-3": ("value", "tr ' ' '\\n' < /inputs/source > value"),
    "T-4": ("right", "wc -w < /inputs/source > right"),
    "T-5": ("right", 'echo "tokens:$(wc -l < value)" > right'),
}


async def migrate(session: Session) -> None:
    undo = sys.argv[2:] == ["undo"]
    initial = "reason" not in prior
    pin = prior.get("header", git("rev-parse", "main"))
    if undo:
        # Drop only the count merge. The tokenizer and header are still valid.
        pin = prior["T-3"]
        advance(pin, prior["verified"])
        record("undo", pin)
    elif not initial:
        assert prior["reason"] and prior["T-2"] == "drained" and prior["spent"] == "1"
    assert git("rev-parse", ref) == pin
    header_done, draft = asyncio.Event(), asyncio.Event()
    replan = asyncio.get_running_loop().create_future()

    async def role(ctx: Context, name: str, answer: dict) -> dict:
        lease = await session.workspace.private_checkout(pin)
        try:
            result = await ctx.use(lease).agent({"program": "/tool", "args": ["role"], "writable": False}, {
                "prompt": json.dumps(answer),
                "output": {"mode": "json", "schema": roles[name]["schema"], "maxBytes": 8192}})
            assert isinstance(result.output, dict)
            return result.output
        finally:
            await session.use(lease).release()

    async def discover(ctx: Context) -> list[str]:
        grants.append("plan")
        if initial or undo:
            answer = {"status": "pass", "tasks": ["T-5"]} if undo else roles["plan-unit"]["valid"]
            plan = await role(ctx, "plan-unit", answer)
            ids = plan["tasks"]
        else:
            plan = await role(ctx, "replan", {"status": "pass", "planPatch": ["T-3", "T-4"]})
            ids = plan["planPatch"]
        assert plan["status"] == "pass"
        paths = [edits[key][0] for key in ids if key != "T-1"]
        if len(set(paths)) != len(paths):
            raise ValueError("overlapping writers")
        return ids

    async def work(ctx: Context, key: str) -> str:
        grants.append(key)
        if key == "T-1":
            # A schema-valid semantic failure is not an infrastructure retry.
            reply = await role(ctx, "task", roles["task"]["valid"])
            assert reply["status"] == "failed" and reply["replanReason"]
            await header_done.wait()
            await draft.wait()
            replan.set_result(reply["replanReason"])
            return reply["replanReason"]

        path, script = edits[key]
        lease = await session.workspace.private_checkout(pin, True)
        target = ctx.use(lease)
        try:
            if key == "header":
                probe = await target.exec({"program": "/usr/bin/cmp", "args": ["-s", "left", "/inputs/attachment"],
                                           "inputs": ["attachment"]})
                assert probe.report.get("exitCode") == 1
                record("spent", "1")  # One repair allowed; the receipt is unique.
            result = await target.exec({"program": "/usr/bin/sh", "args": ["-ec", script],
                                        "inputs": ["source", "attachment"]})
            assert result.report.get("exitCode") == 0
            if key == "T-2":
                draft.set()
                await asyncio.Future()
            head = (await target.commit(key, expected_head=pin)).head
            diff = await target.diff()
            assert diff.clean and diff.changed_paths == (path,)
        finally:
            await session.use(lease).release()
            if key == "T-2":
                record(key, "drained")
        if key == "header":
            advance(head, pin)
        record(key, head)
        if key == "header":
            header_done.set()
        return head

    def worker(key: str) -> Task[str]:
        return Task(key, lambda ctx: work(ctx, key), weight=50 if key == "header" else 5)

    planner = Task("plan", discover, weight=10)
    children = expand("reader", planner, lambda ids: [worker(key) for key in ids])

    async def merge(ctx: Context) -> str:
        grants.append("merge")
        candidates = ctx.output(children)
        head = pin
        for key in ctx.output(planner):
            candidate = candidates[key]
            if git("rev-parse", ref) != pin:
                # Refuse the stale fast-forward. Only merge our own disjoint edits.
                assert git("rev-parse", ref) == head == candidates["T-3"]
                record("stale", candidate)
                tree = git("merge-tree", "--write-tree", head, candidate)
                candidate = git("commit-tree", tree, "-p", head, "-p", candidate, "-m", "Combine reader")
            advance(candidate, head)
            head = candidate
        return head

    units = [worker("header")] if initial else []
    merged = Task("merge", merge, (planner, children, *units))

    async def verify(ctx: Context) -> str:
        grants.append("verify")
        head = ctx.output(merged)
        lease = await session.workspace.private_checkout(head)
        try:
            expected = "tokens:2" if undo else "2"
            script = ('cmp left /inputs/attachment; test "$(paste -sd " " value)" = "$(cat /inputs/source)"; '
                      'test "$(wc -l < value)" = 2; test "$(cat right)" = "$1"')
            report = await ctx.use(lease).check([{"program": "/usr/bin/sh", "args": ["-ec", script, "check", expected],
                                                  "inputs": ["source", "attachment"]}])
            assert not report["failures"] and report.get("revision") == git("rev-parse", ref) == head
            return record("reverified" if undo else "verified", head)
        finally:
            await session.use(lease).release()

    verified = Task("verify", verify, (merged,), weight=100)
    graph = [*units, planner, children, merged, verified]
    await session.plan(graph)
    run = await session.start(graph)
    if initial:
        result = asyncio.create_task(run.result())
        await asyncio.wait([result, replan], return_when=asyncio.FIRST_COMPLETED)
        if result.done():
            await result
            raise AssertionError("missing replan")
        await run.cancel()
        record("reason", replan.result())
    else:
        await run.result()


async def main() -> None:
    async with Session(runtime=os.environ.get("CADRE_RUNTIME"), policy={
        "root": str(root / "branches"), "writable": True, "tool": str(Path("tests/acp_peer.py").resolve()),
        "inputs": {key: str(root / key) for key in ("source", "attachment")},
    }, repository=str(repo), lanes={"default": 2}) as session:
        await migrate(session)
    print(json.dumps(grants))


if __name__ == "__main__":
    asyncio.run(main())
    db.close()
