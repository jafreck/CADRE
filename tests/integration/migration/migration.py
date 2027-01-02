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
roles = json.loads(Path("tests/fixtures/role-schemas.json").read_text())
db = sqlite3.connect(root / "migration.db", isolation_level=None)
prior: dict[str, str] = dict(db.execute("SELECT name, value FROM receipts"))
grants: list[str] = []


def record(name: str, value: str) -> None:
    db.execute("INSERT INTO receipts VALUES (?, ?)", (name, value))


def git(*args: str) -> str:
    return subprocess.check_output(["/usr/bin/git", "-C", repo, *args], text=True,
                                   env={"PATH": "/usr/bin:/bin", "GIT_CONFIG_NOSYSTEM": "1"}).strip()


initial = "reason" not in prior
undo = sys.argv[2:3] == ["undo"] or "undo" in prior
expected = prior["integrated"] if undo else prior["base"]
verified = "reverified" if undo else "verified"
integrated = "reintegrated" if undo else "integrated"
if undo and expected != prior["verified"]:
    raise ValueError("unverified undo base")


def validate(ids: list[str]) -> list[str]:
    # Only trusted fixture data supplies scripts and ownership, never an agent response.
    paths = [roles["task"]["edits"][key][0] for key in ids if key != "T-1"]
    if len(set(paths)) != len(paths):
        raise ValueError("overlapping writers")
    # Both rendezvous partners are mandatory and only run in the initial graph.
    supported = ([["T-1", "T-2"]] if initial else [["T-5"]] if undo else
                 [["T-3", "T-4"], ["T-3", "T-6"]])
    if ids not in supported:
        raise ValueError("unsupported migration plan")
    return ids


async def migrate(session: Session, pin: str) -> str | None:
    answers = json.loads((root / "answers.json").read_text())
    header_done, draft = asyncio.Event(), asyncio.Event()
    if "header" in prior:
        header_done.set()
    replan = asyncio.get_running_loop().create_future()
    drained = False

    async def role(ctx: Context, name: str, answer: dict) -> dict:
        lease = await ctx.workspace.private_checkout(pin)
        try:
            result = await ctx.use(lease).agent({"program": "/tool", "args": ["role"], "writable": False}, {
                "prompt": json.dumps(answer),
                "output": {"mode": "json", "schema": roles[name]["schema"], "maxBytes": 8192}})
            assert isinstance(result.output, dict)
            return result.output
        finally:
            await ctx.use(lease).release()

    async def discover(ctx: Context) -> list[str]:
        grants.append("plan")
        if initial or undo:
            plan = await role(ctx, "plan-unit", answers["undo" if undo else "initial"])
            if plan["status"] != "pass":
                raise ValueError("unit planning failed")
            return validate(plan["tasks"])
        if "patch" in prior:
            return validate(json.loads(prior["patch"]))
        # The controlled peer echoes the response selected by the recorded failure.
        plan = await role(ctx, "replan", answers["patches"][prior["reason"]])
        if plan["status"] != "pass":
            raise ValueError("replanning failed")
        ids = validate(plan["planPatch"])
        record("patch", json.dumps(ids, separators=(",", ":")))
        return ids

    async def work(ctx: Context, key: str, tokenizer: Task[str] | None) -> str:
        nonlocal drained
        grants.append(key)
        if key == "T-1":
            reply = await role(ctx, "task", answers["failure"])
            if reply["status"] != "failed" or not reply.get("replanReason"):
                raise ValueError("expected a replan reason")
            await header_done.wait()
            await draft.wait()
            replan.set_result(reply["replanReason"])
            return reply["replanReason"]

        path, script = roles["task"]["edits"][key]
        base = pin
        if key == "T-6":
            base = ctx.output(tokenizer) if tokenizer else prior["T-3"]
        lease = await ctx.workspace.private_checkout(base, True)
        target = ctx.use(lease)
        try:
            if key == "header":
                probe = await target.exec({"program": "/usr/bin/cmp", "args": ["-s", "left", "/inputs/attachment"],
                                           "inputs": ["attachment"]})
                assert probe.report.get("exitCode") == 1
                record("spent", "1")  # Never replenish the unique repair allowance on restart.
            result = await target.exec({"program": "/usr/bin/sh", "args": ["-ec", script],
                                        "inputs": ["source", "attachment"]})
            assert result.report.get("exitCode") == 0
            if key == "T-2":
                draft.set()
                await asyncio.Future()
            head = (await target.commit(key, expected_head=base)).head
            diff = await target.diff()
            if not diff.clean or diff.changed_paths != (path,):
                raise ValueError("unexpected migration diff")
        finally:
            await target.release()
            if key == "T-2":
                drained = True
        record(key, head)
        if key == "header":
            header_done.set()
        return head

    def worker(key: str, tokenizer: Task[str] | None = None) -> Task[str]:
        return Task(key, lambda ctx: work(ctx, key, tokenizer), (tokenizer,) if tokenizer else (),
                    weight=50 if key == "header" else 5)

    def remaining(ids: list[str]) -> list[Task[str]]:
        tasks = {}
        for key in ids:
            if key not in prior:
                tasks[key] = worker(key, tasks.get("T-3") if key == "T-6" else None)
        return list(tasks.values())

    units = [worker("header")] if initial and "header" not in prior else []
    planner = Task("plan", discover, weight=10)
    children = expand("reader", planner, remaining)

    async def merge(ctx: Context) -> str:
        grants.append("merge")
        candidates = prior | ctx.output(children)
        head = pin
        for key in ctx.output(planner):
            candidate = candidates[key]
            parent = git("rev-parse", candidate + "^")
            if parent == head:
                head = candidate
            else:
                # Refuse a stale fast-forward; reconcile only our own disjoint siblings.
                if parent != pin or head != candidates["T-3"] or key != "T-4":
                    raise ValueError("unexpected candidate ancestry")
                if "stale" not in prior:
                    record("stale", candidate)
                elif prior["stale"] != candidate:
                    raise ValueError("changed stale candidate")
                tree = git("merge-tree", "--write-tree", head, candidate)
                head = git("commit-tree", tree, "-p", head, "-p", candidate, "-m", "Combine reader")
        return head

    merged = Task("merge", merge, (planner, children, *units))

    async def verify(ctx: Context) -> str:
        grants.append("verify")
        head = ctx.output(merged)
        lease = await ctx.workspace.private_checkout(head)
        try:
            script = "\n".join(roles["task"]["verify"])
            report = await ctx.use(lease).check([{
                "program": "/usr/bin/sh", "args": ["-ec", script, "check", "tokens:" if undo else ""],
                "inputs": ["source", "attachment"]}])
            if report["failures"] or report.get("revision") != head:
                raise ValueError("candidate verification failed")
            return head
        finally:
            await ctx.use(lease).release()

    check = Task("verify", verify, (merged,), weight=100)
    graph = [*units, planner, children, merged, check]
    await session.plan(graph)
    run = await session.start(graph)
    if not initial:
        return (await run.result()).output(check)
    result = asyncio.create_task(run.result())
    await asyncio.wait([result, replan], return_when=asyncio.FIRST_COMPLETED)
    if result.done():
        await result
        raise AssertionError("missing replan")
    await run.cancel()
    if not drained:
        raise ValueError("unfinished draft checkout")
    with db:
        db.execute("BEGIN")
        record("T-2", "drained")
        record("reason", replan.result())
    return None


async def prepare() -> str | None:
    if verified in prior:
        return prior[verified]
    if git("rev-parse", ref) != expected:
        raise ValueError("stale integration ref")
    if "spent" in prior and "header" not in prior:
        raise ValueError("unsettled header repair")
    if not initial and (not prior["header"] or prior["T-2"] != "drained" or prior["spent"] != "1"):
        raise ValueError("incomplete migration receipts")
    # Selective undo changes the private base, never the public ref.
    pin = prior["T-3"] if undo else prior.get("header", expected)
    if undo and "undo" not in prior:
        record("undo", pin)
    # The SDK hosts run the graph. The application owns restart and publication.
    if worker := sys.argv[4:]:
        result = subprocess.run([*worker, root, pin], stdout=subprocess.PIPE, text=True)
        trace = json.loads(result.stdout)
        grants.extend(trace["grants"])
        result.check_returncode()
        head = trace["head"]
    else:
        async with Session(runtime=os.environ.get("CADRE_RUNTIME"), repository=str(repo), lanes={"default": 2},
                           policy={"root": str(root / "branches"), "writable": True,
                                   "tool": str(Path("tests/fixtures/acp_peer.py").resolve()),
                                   "inputs": {key: str(root / key) for key in ("source", "attachment")}}) as session:
            head = await migrate(session, pin)
    if head:
        git("update-ref", f"refs/migration/{verified}", head)
        record(verified, head)
    return head


def integrate(head: str) -> None:
    # The verified receipt is also the durable CAS intent. Never replay a completed CAS.
    if sys.argv[3] == "before-cas":
        os._exit(75)
    current = git("rev-parse", ref)
    if current != head:
        if integrated in prior or current != expected:
            raise ValueError("stale integration ref")
        git("update-ref", ref, head, expected)
    if sys.argv[3] == "after-cas":
        os._exit(75)
    if integrated not in prior:
        record(integrated, head)


if __name__ == "__main__":
    try:
        candidate = asyncio.run(prepare())
    finally:
        print(json.dumps(grants), flush=True)
    if candidate:
        integrate(candidate)
    db.close()
