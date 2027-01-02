"""Review C: real commits, synthetic ACP calls and an idempotent local publication."""
import json
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

from workspace import ROOT, git, setup

LEDGER = """
CREATE TABLE openings(phase TEXT PRIMARY KEY, head TEXT, proof TEXT);
CREATE TABLE budget(attempt TEXT PRIMARY KEY, name TEXT, state TEXT DEFAULT 'reserved',
                    invocation INTEGER, tokens INTEGER);
CREATE TABLE commits(name TEXT, head TEXT, attempt TEXT PRIMARY KEY, operation TEXT UNIQUE);
CREATE TABLE checks(iteration INTEGER, head TEXT, report TEXT);
-- No uniqueness constraint here: the idempotent sink alone would hide callback re-entry.
CREATE TABLE publication_calls(operation TEXT, attempt TEXT);
CREATE TABLE publications(operation TEXT PRIMARY KEY, head TEXT);
"""


def check_guards(root: Path, command: list[str], base: str, case: str, head: str, message: str) -> None:
    repo = root / "repo"
    tree = git(repo, "rev-parse", f"{head}^{{tree}}")

    def refused(branch: str, original: str, moved: str, reason: str) -> None:
        ref = "refs/heads/" + branch
        git(repo, "update-ref", ref, moved, original)
        try:
            result = subprocess.run([*command, root, base, case, "refuse"], cwd=ROOT, text=True,
                                    capture_output=True, timeout=40)
            assert result.returncode != 0 and reason in result.stderr, (case, branch, result)
        finally:
            git(repo, "update-ref", ref, original, moved)

    if case == "commit-gap":
        replacement = git(repo, "-c", "user.name=Other", "commit-tree", tree, "-p", base, "-m", message)
        refused("fix", head, replacement, "Conflicting Factory receipt")
    else:
        for parent, candidate, subject in ((base, tree, "Unrelated edit"), (head, tree, message),
                                            (base, f"{base}^{{tree}}", message)):
            moved = git(repo, "commit-tree", candidate, "-p", parent, "-m", subject)
            refused("fix", head, moved, "Unrecognized Factory commit")
        refused("main", base, head, "WORKSPACE_FAILED")


def run(root: Path, host: str, case: str) -> dict:
    base = setup(root)
    db = sqlite3.connect(root / "ledger.db", isolation_level=None)
    db.row_factory = sqlite3.Row
    db.executescript((ROOT / "tests/store.sql").read_text() + LEDGER)
    commands = {"node": ["node", "node/factory.ts"], "python": [sys.executable, "python/factory.py"]}
    (root / "commands").mkdir(mode=0o700)
    commit_gap = case in ("commit-gap", "missing-receipt")
    success = commit_gap or case in ("success", "recorded")
    steps = [("implement", 75), ("repair", 75)] if commit_gap else [("interrupt", 75)]
    steps = steps + [("publish", 75), ("resume", 0)] if success else [("normal", 2)]
    if case == "recorded":
        (root / "logs").mkdir(mode=0o700)
    boundaries = []
    snapshots = []
    published = None
    other = "python" if host == "node" else "node"
    for index, (phase, code) in enumerate(steps):
        sdk = other if (case == "recorded" and index) or (commit_gap and index % 2) else host
        result = subprocess.run([*commands[sdk], root, base, case, phase], cwd=ROOT, text=True,
                                capture_output=True, timeout=40)
        assert result.returncode == code, (host, case, phase, result.stdout, result.stderr)
        snapshot = json.loads(db.execute("SELECT snapshot FROM saves ORDER BY revision DESC LIMIT 1").fetchone()[0])
        live = git(root / "branches/fix", "rev-parse", "HEAD")
        assert not git(root / "branches/fix", "status", "--porcelain")
        attempts = snapshot["attempts"]
        assert snapshot["outputs"]["plan"] == {"edit": "implement", "details": "x" * 100000}
        if phase in ("implement", "repair"):
            attempt, = attempts
            assert attempt.get("callback", attempt["task"]) == phase
            assert git(root / "repo", "rev-parse", f"{live}^") == snapshot["metadata"]["lastGoodCommitSha"]
            message = f"Factory {phase} {attempt['attemptId']} {attempt['operationKey']}"
            assert git(root / "repo", "show", "-s", "--format=%B", live) == message
            if phase == "implement":
                check_guards(root, commands[other], base, case, live, message)
                assert db.execute("SELECT max(revision) FROM saves").fetchone()[0] == snapshot["revision"]
            receipt = db.execute("SELECT head FROM commits WHERE attempt=?", (attempt["attemptId"],)).fetchone()
            if case == "missing-receipt":
                assert receipt is None
            else:
                assert receipt and receipt[0] == live
        else:
            assert live == snapshot["metadata"]["lastGoodCommitSha"]
            assert not snapshot["metadata"].get("pendingCommit")
        if phase == "interrupt":
            assert [a["task"] for a in attempts] == ["verify"] and not snapshot["outputs"].get("verify")
            if case == "recorded":
                log = root / "logs/planner.transcript"
                assert log.stat().st_size > 100000
                log.unlink()
                log.parent.rmdir()
        if phase == "publish":
            assert [a["task"] for a in attempts] == ["publish"]
            assert db.execute("SELECT head FROM publications").fetchone()[0] == live
            if case == "recorded":
                # The local sink squashes the accepted change, not the live checkout.
                repo = root / "repo"
                tree = git(repo, "merge-tree", "--write-tree", base, live)
                verified = snapshot["outputs"]["verify"]
                assert tree == git(repo, "rev-parse", f"{verified}^{{tree}}")
                published = git(repo, "commit-tree", tree, "-p", base, "-m", "Squashed fix")
                git(repo, "update-ref", "refs/heads/published", published, "")
        if phase == "resume":
            assert result.stdout.strip() == live
            if published:
                assert git(root / "repo", "rev-list", "main..published") == published
                assert git(root / "repo", "rev-parse", "published^{tree}") == git(
                    root / "repo", "rev-parse", f"{live}^{{tree}}")
        snapshots.append(snapshot)
        boundaries.append({"phase": phase, "sdk": sdk, "revision": snapshot["revision"], "head": live, "attempts": attempts})

    def rows(table: str) -> list[dict]:
        return [dict(row) for row in db.execute(f"SELECT * FROM {table} ORDER BY rowid")]

    openings, rows_budget, commits, checks, calls, publications = map(rows, (
        "openings", "budget", "commits", "checks", "publication_calls", "publications"))
    invocations = rows_budget.copy()
    for entry in openings:
        entry["proof"] = json.loads(entry["proof"])
        assert all(entry["proof"].values())
    assert [item["head"] for item in openings] == [base] + [b["head"] for b in boundaries[:-1]]
    repaired = success or case == "exhausted"
    if case == "denied":
        rejected = invocations.pop()
        assert rejected["name"] == "repair" and rejected["state"] == "released"
        assert rejected["invocation"] is None and rejected["tokens"] is None
    names = ["scan", "plan", "scan-next", "implement"] + (["repair"] if repaired else [])
    assert [item["name"] for item in invocations] == names
    assert all(item["state"] == "settled" and item["tokens"] == 12 for item in invocations)
    assert [item["name"] for item in commits] == (["implement", "repair"] if repaired else ["implement"])
    assert [item["attempt"] for item in commits] == [
        item["attempt"] for item in invocations if item["name"] in ("implement", "repair")]
    assert git(root / "repo", "rev-parse", "main") == base
    assert git(root / "repo", "rev-list", "--reverse", "main..fix").splitlines() == [item["head"] for item in commits]
    assert len(checks) == len(commits)
    for i, check in enumerate(checks):
        assert check["iteration"] == i+1 and check["head"] == commits[i]["head"]
        check["report"] = json.loads(check["report"])
        assert check["report"]["revision"] == check["head"]
        failures = check["report"]["failures"]
        if i == 1 and success:
            assert not failures
        else:
            assert [item["reason"] for item in failures] == ["exit 11", "exit 12"]
            for side, failure in zip(("left", "right"), failures, strict=True):
                assert failure["log"]["complete"]
                log = root / "commands" / (failure["log"]["id"] + ".command")
                assert (log / "stderr").read_bytes() == b"x" * 70000 + side.encode()
    terminal = snapshots[-1]
    if success:
        assert not terminal.get("failure") and not terminal["attempts"]
        assert terminal["outputs"]["implement"] == commits[0]["head"]
        assert terminal["outputs"]["publish"] == commits[-1]["head"]
        publish = boundaries[-2]["attempts"][0]
        assert calls == [{"operation": publish["operationKey"], "attempt": publish["attemptId"]}]
        assert publications == [{"operation": publish["operationKey"], "head": commits[-1]["head"]}]
        if not commit_gap:
            revision = boundaries[0]["revision"]
            invalidated = json.loads(db.execute("SELECT snapshot FROM saves WHERE revision=?", (revision+1,)).fetchone()[0])
            assert not invalidated["attempts"] and set(invalidated["outputs"]) == {"plan", "implement"}
    else:
        assert not calls and not publications and terminal["failure"]
    db.close()
    print(f"{host} {case}: settled={len(invocations)} commits={len(commits)} publications={len(publications)}")
    return {"base": base, "boundaries": boundaries, "openings": openings, "invocations": rows_budget,
            "commits": commits, "checks": checks, "publicationCalls": calls, "publications": publications, "squash": published,
            "terminal": terminal}


if __name__ == "__main__":
    for sdk in ("node", "python"):
        records = {}
        for scenario in ("success", "recorded", "commit-gap", "missing-receipt", "no-repair", "exhausted", "budget", "denied"):
            with tempfile.TemporaryDirectory() as tmp:
                records[scenario] = run(Path(tmp), sdk, scenario)
        (ROOT / f"target/factory-{sdk}.json").write_text(json.dumps(records, indent=2) + "\n")
