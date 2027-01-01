"""Exercise the public workspace operations on disposable Git repositories only."""
import asyncio
import subprocess
import tempfile
from pathlib import Path

import wire
from cadre import RuntimeFailure, Session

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


async def refused(session: Session, op: wire.Operation) -> None:
    try:
        await session.workspace(op)
    except RuntimeFailure as exc:
        assert exc.problem["code"] == "WORKSPACE_FAILED"
    else:
        raise AssertionError(f"unexpected workspace success: {op}")


async def check(root: Path) -> None:
    base = setup(root)
    repo = root / "repo"
    path = root / "branches" / "fix"
    policy: wire.Policy = {"root": str(path.parent), "writable": True}
    checkout: wire.Operation = {"action": "checkout", "branch": "fix", "base": "main", "baseSha": base}
    resume: wire.Operation = {**checkout, "expectedHead": base}
    prune: wire.Operation = {"action": "prune", "branch": "fix", "expectedHead": base}
    async with Session(BINARY, policy, str(repo)) as second:
        await refused(second, resume)
        async with Session(BINARY, policy, str(repo)) as first:
            assert (await first.workspace(checkout))["head"] == base
            await refused(second, resume)
            await refused(second, prune)
            await refused(first, {"action": "commit", "expectedHead": "stale", "message": "no"})
        assert path.is_dir()
        await refused(second, checkout)
        assert (await second.workspace(resume))["clean"]
        await second.workspace({"action": "release"})
        await refused(second, {"action": "prune", "branch": "fix", "expectedHead": "stale"})
        await second.workspace(prune)
        assert not path.exists()
        await refused(second, resume)
        interrupted = path.parent / "incomplete"
        interrupted.mkdir()
        (interrupted / ".git").write_text("incomplete")
        await refused(second, {"action": "checkout", "branch": "incomplete", "base": "main",
                               "baseSha": base, "expectedHead": base})
        assert interrupted.is_dir()
        other = await second.workspace({"action": "checkout", "branch": "other", "base": "main", "baseSha": base})
        assert other["head"] == base
        git(repo, "commit", "--allow-empty", "-qm", "Advance the base")
        await refused(second, {"action": "inspect"})
        await refused(second, {"action": "commit", "expectedHead": base, "message": "stale"})
        await refused(second, {"action": "release"})


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        asyncio.run(check(Path(temp)))
