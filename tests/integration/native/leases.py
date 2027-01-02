"""Only the temporary repository's candidate ref may be published."""
import asyncio
import shutil
import subprocess
import tempfile
from pathlib import Path

from cadre import Context, Launch, Policy, Session, Task
from tests.workspace import BINARY, ROOT, git, refused, setup


async def exercise(root: Path, base: str) -> str:
    async with Session(runtime=BINARY, policy={"root": str(root / "branches"), "writable": True,
                                               "inputs": {"source": str(root / "input")},
                                               "toolchains": {"build": str(root / "toolchain")}},
                       repository=str(root / "repo"), lanes={"default": 3}) as session:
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

        async def verify(ctx: Context) -> None:
            target = ctx.use(leases[2])
            report = await target.check([{"program": "/usr/bin/sh", "args": [
                "-ec", "compile -I /inputs/source && test -s artifact"], "scratch": True,
                "inputs": ["source"], "toolchains": ["build"]}],
                policies=[{"name": "lint", "failure": "advisory only"}], advisory=[1])
            assert not report["failures"] and report.get("revision") == base
            advisory = report.get("advisories")
            assert advisory and advisory[0].get("policy") == "lint"

        async def guard(ctx: Context) -> None:
            report = await ctx.use(leases[2]).check([], policies=[{"name": "diff"}])
            assert not report["failures"] and report.get("revision") == base

        await (await session.start([Task("build", verify), Task("guard", guard)])).result()
        assert (await reader.exec({"program": "/usr/bin/test", "args": ["!", "-e", "artifact"]})).report.get("exitCode") == 0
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
    async with asyncio.timeout(15), Session(runtime=BINARY, policy=policy, repository=str(root / "repo")) as session:
        lease = await session.workspace.checkout("active", base="main", base_sha=base)
        active = session.use(lease)
        other = session.use(await session.workspace.private_checkout(base))
        async with Session(runtime=BINARY, policy=policy, repository=str(root / "repo")) as second:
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


async def immutable_checks(root: Path, base: str) -> None:
    repo, branches, logs, gate = (root / name for name in ("repo", "branches", "logs", "gate"))
    logs.mkdir(mode=0o700)
    gate.mkdir()
    policy: Policy = {"root": str(branches), "writable": True, "commandDirectory": str(logs),
                      "inputs": {"gate": str(gate)}}
    async with asyncio.timeout(15), Session(runtime=BINARY, policy=policy, repository=str(repo)) as session:
        lease = await session.workspace.checkout("edit", base="main", base_sha=base)
        active = session.use(lease)
        sibling = session.use(await session.workspace.private_checkout(base))
        edited = await active.exec({"program": "/usr/bin/sh", "args": [
            "-ec", "echo artifact > .gitignore; echo stale > artifact; printf pinned > value"]})
        assert edited.report.get("exitCode") == 0
        candidate = await active.commit("candidate", expected_head=base)
        assert candidate.clean and candidate.head != base and (branches / "edit/artifact").exists()

        # Wait for both readers to start before editing the original. Neither
        # the read-only mount nor a scratch copy may include the ignored file.
        readers = ("plain", "scratch")

        async def verify(ctx: Context) -> None:
            report = await ctx.use(lease).check([{
                "program": "/usr/bin/python3", "inputs": ["gate"], "scratch": name == "scratch", "log": name,
                "args": ["-I", "-c", "import time\nfrom pathlib import Path\nprint('ready', flush=True)\n"
                         "while not Path('/inputs/gate/open').exists(): time.sleep(.01)\n"
                         "assert Path('value').read_bytes() == b'pinned'\n"
                         "assert not Path('artifact').exists()"],
            } for name in readers])
            assert not report["failures"] and report.get("revision") == candidate.head

        run = await session.start([Task("verify", verify)])
        async with asyncio.TaskGroup() as tasks:
            checking = tasks.create_task(run.result())
            for name in readers:
                ready = logs / f"{name}.partial/stdout"
                while not ready.exists() or not ready.stat().st_size:
                    assert not checking.done()
                    await asyncio.sleep(.005)
            edited = await active.exec({"program": "/usr/bin/sh", "args": ["-ec", "echo changed > value"]})
            assert edited.report.get("exitCode") == 0
            release = tasks.create_task(active.release())
            await sibling.release()
            assert not checking.done() and not release.done()
            (gate / "open").touch()
        await refused(active.inspect())
        assert (branches / "edit/value").read_text() == "changed\n"
        assert git(repo, "worktree", "list", "--porcelain").count("worktree ") == 2


for scenario in (drain, immutable_checks):
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        asyncio.run(scenario(directory, setup(directory)))


for host in ("node", "python"):
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        base = setup(root)
        repo = root / "repo"
        (root / "toolchain/bin").mkdir(parents=True)
        shutil.copy("/usr/bin/python3", root / "toolchain/bin/compile")
        (root / "input").write_text("from pathlib import Path\nPath('artifact').write_bytes(Path('value').read_bytes())\n")
        git(repo, "branch", "candidate", base)
        head = (subprocess.check_output(["node", Path(__file__).with_name("leases.ts"), root, base], cwd=ROOT, text=True, timeout=20).strip()
                if host == "node" else asyncio.run(exercise(root, base)))
        assert git(repo, "rev-parse", "HEAD") == base
        assert git(repo, "rev-parse", "candidate") == head
        assert git(repo, "show", "candidate:value") == "changed"
        for i in range(3):
            assert git(repo, "show", f"cadre/issue-{i+1}:value") == str(i)
        assert git(repo, "worktree", "list", "--porcelain").count("worktree ") == 4
        print(f"{host}: branches=3 private=3 candidate retained, stale publication refused")
