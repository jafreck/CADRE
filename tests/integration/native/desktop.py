"""Shared installed-SDK gates using one standalone, native executable on all three OSes."""
import asyncio
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

from cadre import Policy, Session
from tests.workspace import git, setup


def private(path: Path) -> None:
    path.mkdir(mode=0o700)
    if os.name == "nt":
        user = subprocess.check_output(["whoami"], text=True).strip()
        subprocess.run(["icacls", path, "/inheritance:r", "/grant:r", f"{user}:(OI)(CI)F"],
                       check=True, stdout=subprocess.DEVNULL)


async def exercise(root: Path, peer: Path) -> None:
    base = setup(root)
    repo = root / "repo"
    tool = root / peer.name
    shutil.copy(peer, tool)
    (root / "source").write_bytes(b"input")
    (root / "compiler/bin").mkdir(parents=True)
    shutil.copy(tool, root / "compiler/bin" / tool.name)
    logs, commands = root / "logs", root / "commands"
    private(logs)
    private(commands)
    policy: Policy = {
        "root": str(root / "branches"), "writable": True, "tool": str(tool),
        "environment": {"CADRE_TEST_TOOL": "tool only"},
        "transcriptDirectory": str(logs), "commandDirectory": str(commands),
        "inputs": {"source": str(root / "source")}, "toolchains": {"compiler": str(root / "compiler")},
        "services": {"oracle": {"program": "/tool", "args": ["serve"]}},
    }
    os.environ["CADRE_TEST_AMBIENT"] = "not authorized"
    async with Session(runtime=os.environ.get("CADRE_RUNTIME"), policy=policy, repository=str(repo)) as session:
        lease = await session.workspace.private_checkout(base, writable=True)
        checkout = session.use(lease)
        proof = (await checkout.verify()).get("proof")
        assert proof and proof["workspaceWritable"] and proof["protectedWriteDenied"] and proof["networkDenied"]
        read = await checkout.exec({"program": "/tool", "args": ["read"], "writable": False})
        assert read.report["status"] == "completed", read
        check = await checkout.exec({
            "program": f"/tools/compiler/bin/{tool.name}", "args": ["check"], "scratch": True, "inputs": ["source"],
            "toolchains": ["compiler"], "services": ["oracle"], "log": "build",
        })
        assert check.report["status"] == "completed" and check.stdout == b"*" * 65536, check
        assert check.report["stdoutTruncated"] and check.stderr == b"\0end"
        assert (commands / "build.command/stdout").read_bytes() == b"*" * 70000
        assert (root / "source").read_bytes() == b"input" and (await checkout.inspect()).clean
        evidence = await checkout.exec({"program": "/tool", "args": ["evidence"], "evidence": ["build"]})
        assert evidence.report["status"] == "completed", evidence
        agent = await checkout.agent({"program": "/tool", "args": ["agent"]}, {
            "prompt": "run", "transcript": "answer", "output": {"mode": "text", "maxBytes": 100}})
        assert agent.output == "complete" and (logs / "answer.transcript").read_bytes().startswith(b"CADRE\x01")
        timeout = await checkout.exec({"program": "/tool", "args": ["tree"], "timeoutMs": 2000, "log": "tree"})
        assert timeout.report["status"] == "timedOut" and int(timeout.stdout) > 0, timeout
        # The descendant holds both pipes. Publication requires teardown and EOF on both.
        assert timeout.report.get("log") == {"id": "tree", "complete": True}, timeout.report
        edited = await checkout.exec({"program": "/tool", "args": ["edit"]})
        assert edited.report["status"] == "completed", edited
        candidate = await checkout.commit("python", expected_head=base)
        assert candidate.clean and git(repo, "show", f"{candidate.head}:value") == "changed"
        await checkout.release()
    subprocess.run(["node", Path(__file__).with_name("desktop.ts")], check=True, timeout=60, text=True,
                   input=json.dumps({"policy": policy, "repository": str(repo), "base": base}))
    if "CADRE_RUNTIME" not in os.environ:
        for command in ([sys.executable, "examples/python/verified_edit.py"], ["node", "examples/node/verified-edit.mjs"]):
            head = subprocess.check_output([*command, repo, root / "branches"], text=True, timeout=60).strip()
            assert git(repo, "show", f"{head}:CHANGELOG.md") == "# Changelog"
    assert git(repo, "worktree", "list", "--porcelain").count("worktree ") == 1
    print("Native commands, grants, services, ACP and Git passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="cadre native ") as folder:
        asyncio.run(exercise(Path(folder).resolve(), Path(sys.argv[1]).resolve(strict=True)))
