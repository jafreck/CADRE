"""Exercise the public workspace operations on disposable Git repositories only."""
import asyncio
import os
import subprocess
import tempfile
from collections.abc import Awaitable
from pathlib import Path

from cadre import Context, Policy, RuntimeFailure, Session, Task

ROOT = Path(__file__).resolve().parents[1]
BINARY = str(ROOT / "target/debug" / ("cadre-runtime.exe" if os.name == "nt" else "cadre-runtime"))


def git(repo: Path, *args: str) -> str:
    git_exe = Path(os.environ["ProgramFiles"]) / "Git/cmd/git.exe" if os.name == "nt" else Path("/usr/bin/git")
    env = {key: os.environ[key] for key in ("PATH", "SystemRoot", "TEMP", "TMP") if key in os.environ}
    return subprocess.check_output([git_exe, "-C", repo, "-c", "core.autocrlf=false", *args], text=True,
                                   env={**env, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull}).strip()


def setup(root: Path) -> str:
    repo = root / "repo"
    repo.mkdir()
    (root / "branches").mkdir()
    git(repo, "init", "-q", "-b", "main")
    git(repo, "config", "user.name", "Cadre Fixture")
    git(repo, "config", "user.email", "fixture@example.invalid")
    (repo / "value").write_text("initial")
    for name in ["left", "right"]:
        (repo / name).touch()
    (repo / "check.py").write_bytes((ROOT / "tests/fixtures/offline_check.py").read_bytes())
    git(repo, "add", ".")
    git(repo, "commit", "-qm", "Initial fixture")
    return git(repo, "rev-parse", "HEAD")


async def refused(operation: Awaitable[object], code: str = "WORKSPACE_FAILED") -> None:
    try:
        await operation
    except RuntimeFailure as exc:
        assert exc.problem["code"] == code
    else:
        raise AssertionError("unexpected workspace success")


async def check(root: Path) -> None:
    base = setup(root)
    repo = root / "repo"
    path = root / "branches" / "fix"
    policy: Policy = {"root": str(path.parent), "writable": True}
    async with Session(runtime=BINARY, policy=policy, repository=str(repo)) as second:
        workspace = second.workspace

        async def resume():
            return await workspace.checkout("fix", base="main", base_sha=base, expected_head=base)

        await refused(resume())
        async with Session(runtime=BINARY, policy=policy, repository=str(repo)) as first:
            lease = await first.workspace.checkout("fix", base="main", base_sha=base)
            assert lease.lease_id and lease.head == base and lease.clean
            assert await first.use(lease).inspect() == lease
            await refused(second.use(lease).inspect())
            await refused(resume())
            await refused(workspace.prune("fix", expected_head=base))
            await refused(first.use(lease).commit("no", expected_head="stale"))
        assert path.is_dir()
        await refused(workspace.checkout("fix", base="main", base_sha=base))
        resumed = await resume()
        assert resumed.clean and resumed.head == base and resumed.lease_id != lease.lease_id
        await refused(second.use(lease).inspect())
        active = second.use(resumed)
        assert await active.inspect() == resumed

        async def dirty(ctx: Context) -> None:
            await refused(ctx.use(resumed).check([], policies=[{"name": "guard"}]), "EXECUTION_FAILED")

        (path / "value").write_text("uncommitted")
        await (await second.start([Task("dirty", dirty)])).result()
        (path / "value").write_text("initial")

        async def invalid_launch(ctx: Context) -> None:
            await refused(ctx.use(resumed).check([{"program": "/usr/bin/true", "writable": True}]),
                          "EXECUTION_FAILED")

        await (await second.start([Task("invalid-launch", invalid_launch)])).result()
        assert git(repo, "worktree", "list", "--porcelain").count("worktree ") == 2
        await active.release()
        await refused(active.inspect())
        acquired = asyncio.Event()

        async def cancelled(ctx: Context) -> None:
            held = await ctx.workspace.checkout("fix", base="main", base_sha=base, expected_head=base)
            try:
                acquired.set()
                await asyncio.Event().wait()
            finally:
                await ctx.use(held).release()

        run = await second.start([Task("cancel", cancelled)])
        await acquired.wait()
        await run.cancel()
        try:
            await run.result()
        except asyncio.CancelledError:
            pass
        else:
            raise AssertionError("expected cancellation")
        await second.use(await resume()).release()
        await refused(workspace.prune("fix", expected_head="stale"))
        await workspace.prune("fix", expected_head=base)
        assert not path.exists()
        await refused(resume())
        interrupted = path.parent / "incomplete"
        interrupted.mkdir()
        (interrupted / ".git").write_text("incomplete")
        await refused(workspace.checkout("incomplete", base="main", base_sha=base, expected_head=base))
        assert interrupted.is_dir()
        other = second.use(await workspace.checkout("other", base="main", base_sha=base))
        assert (await other.inspect()).head == base
        git(repo, "commit", "--allow-empty", "-qm", "Advance the base")
        await refused(other.inspect())
        await refused(other.commit("stale", expected_head=base))
        await refused(other.release())


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        asyncio.run(check(Path(temp).resolve()))
