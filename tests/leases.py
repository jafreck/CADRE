"""Only the temporary repository's candidate ref may be published."""
import asyncio
import subprocess
import tempfile
from pathlib import Path

from cadre import Context, Launch, Policy, Session, Task
from workspace import BINARY, ROOT, git, refused, setup


async def exercise(root: Path, base: str) -> str:
    async with Session(BINARY, {"root": str(root / "branches"), "writable": True},
                       str(root / "repo"), lanes={"default": 3}) as session:
        branches = await asyncio.gather(*(session.workspace.checkout(
            f"cadre/issue-{n}", base="main", base_sha=base) for n in (1, 2, 3)))

        async def edit(ctx: Context, i: int) -> str:
            checkout = ctx.use(branches[i])
            result = await checkout.exec({"program": "/usr/bin/sh", "args": ["-c", f"echo {i} > value"]})
            assert result.report.get("exitCode") == 0
            return (await checkout.commit("edit", expected_head=base)).head

        def worker(i: int) -> Task[str]:
            return Task(f"edit-{i}", lambda ctx: edit(ctx, i))

        edits = [worker(i) for i in range(3)]
        results = await (await session.start(edits)).result()
        assert len({results.output(t) for t in edits}) == 3
        await asyncio.gather(*(session.use(b).release() for b in branches))
        await refused(session.use(branches[0]).inspect())

        leases = await asyncio.gather(*(session.workspace.private_checkout(base, writable=write)
                                        for write in (True, True, False)))
        left, right, reader = map(session.use, leases)
        command: Launch = {"program": "/usr/bin/sh", "args": ["-c", "echo changed > value"]}
        assert (await left.exec(command)).report.get("exitCode") == 0
        assert (await reader.exec(command)).report.get("exitCode") != 0
        assert (await right.exec({"program": "/usr/bin/cat", "args": ["value"]})).stdout == b"initial"
        candidate = await left.commit("candidate", expected_head=base)
        await left.publish("candidate", expected_head=base)
        await refused(right.publish("candidate", expected_head=base))
        await left.release()
        await right.release()
        assert (await reader.inspect()).head == base
        return candidate.head


async def drain(root: Path, base: str) -> None:
    policy: Policy = {"root": str(root / "branches"), "writable": True}
    async with asyncio.timeout(15), Session(BINARY, policy, str(root / "repo")) as session:
        lease = await session.workspace.checkout("active", base="main", base_sha=base)
        active = session.use(lease)
        other = session.use(await session.workspace.private_checkout(base))
        async with Session(BINARY, policy, str(root / "repo")) as second:
            distinct = await second.workspace.checkout("different", base="main", base_sha=base)
            await refused(second.use(lease).inspect())
            await refused(second.workspace.checkout("active", base="main", base_sha=base, expected_head=base))
            assert (await second.use(distinct).inspect()).head == base
        path = root / "branches/active"
        work = asyncio.create_task(active.exec({"program": "/usr/bin/python3", "args": [
            "-I", "-c", "import pathlib,time; pathlib.Path('ready').touch()\n"
            "while not pathlib.Path('continue').exists(): time.sleep(.01)"]}))
        while not (path / "ready").exists():
            assert not work.done()
            await asyncio.sleep(.005)
        release = asyncio.create_task(active.release())
        assert (await other.inspect()).head == base
        assert not release.done()
        (path / "continue").touch()
        assert (await work).report.get("exitCode") == 0
        await release
        await refused(active.inspect())


with tempfile.TemporaryDirectory() as tmp:
    directory = Path(tmp)
    asyncio.run(drain(directory, setup(directory)))


for host in ("node", "python"):
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        base = setup(root)
        repo = root / "repo"
        git(repo, "branch", "candidate", base)
        head = (subprocess.check_output(["node", "node/leases.ts", root, base], cwd=ROOT, text=True, timeout=20).strip()
                if host == "node" else asyncio.run(exercise(root, base)))
        assert git(repo, "rev-parse", "HEAD") == base
        assert git(repo, "rev-parse", "candidate") == head
        assert git(repo, "show", "candidate:value") == "changed"
        for i in range(3):
            assert git(repo, "show", f"cadre/issue-{i+1}:value") == str(i)
        assert git(repo, "worktree", "list", "--porcelain").count("worktree ") == 4
        print(f"{host}: branches=3 private=3 candidate retained, stale publication refused")
