"""Exercise the public workspace operations on disposable Git repositories only."""
import asyncio
import subprocess
import tempfile
from collections.abc import Awaitable
from pathlib import Path

from cadre import Policy, RuntimeFailure, Session

ROOT = Path(__file__).resolve().parents[1]
BINARY = str(ROOT / "target/debug/cadre-runtime")


def git(repo: Path, *args: str) -> str:
    return subprocess.check_output(["/usr/bin/git", "-C", repo, *args], text=True,
                                   env={"PATH": "/usr/bin:/bin", "GIT_CONFIG_NOSYSTEM": "1"}).strip()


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
    (repo / "check.py").write_bytes((ROOT / "tests/offline_check.py").read_bytes())
    git(repo, "add", ".")
    git(repo, "commit", "-qm", "Initial fixture")
    return git(repo, "rev-parse", "HEAD")


async def refused(operation: Awaitable[object]) -> None:
    try:
        await operation
    except RuntimeFailure as exc:
        assert exc.problem["code"] == "WORKSPACE_FAILED"
    else:
        raise AssertionError("unexpected workspace success")


async def check(root: Path) -> None:
    base = setup(root)
    repo = root / "repo"
    path = root / "branches" / "fix"
    policy: Policy = {"root": str(path.parent), "writable": True}
    async with Session(BINARY, policy, str(repo)) as second:
        workspace = second.workspace

        async def resume():
            return await workspace.checkout("fix", base="main", base_sha=base, expected_head=base)

        await refused(resume())
        async with Session(BINARY, policy, str(repo)) as first:
            assert (await first.workspace.checkout("fix", base="main", base_sha=base)).head == base
            await refused(resume())
            await refused(workspace.prune("fix", expected_head=base))
            await refused(first.workspace.commit("no", expected_head="stale"))
        assert path.is_dir()
        await refused(workspace.checkout("fix", base="main", base_sha=base))
        assert (await resume()).clean
        await workspace.release()
        await refused(workspace.prune("fix", expected_head="stale"))
        await workspace.prune("fix", expected_head=base)
        assert not path.exists()
        await refused(resume())
        interrupted = path.parent / "incomplete"
        interrupted.mkdir()
        (interrupted / ".git").write_text("incomplete")
        await refused(workspace.checkout("incomplete", base="main", base_sha=base, expected_head=base))
        assert interrupted.is_dir()
        other = await workspace.checkout("other", base="main", base_sha=base)
        assert other.head == base
        git(repo, "commit", "--allow-empty", "-qm", "Advance the base")
        await refused(workspace.inspect())
        await refused(workspace.commit("stale", expected_head=base))
        await refused(workspace.release())


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        asyncio.run(check(Path(temp)))
