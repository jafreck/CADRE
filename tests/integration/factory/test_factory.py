"""Factory: real commits, synthetic ACP calls and an idempotent local publication."""
import json
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

from tests.workspace import ROOT, git, setup

RECOVERY = {
    "success": ("interrupt",),
    "recorded": ("interrupt",),
    "commit-gap": ("implement", "repair"),
    "missing-receipt": ("implement", "repair"),
    "callback-gap": ("plan-start", "implement-start", "verified"),
    "command-gap": ("logs", "checked", "publish-start"),
}
UNCERTAIN = ("plan-settled", "implement-unsettled", "repair-settled")

LEDGER = """
CREATE TABLE openings(phase TEXT PRIMARY KEY, head TEXT, proof TEXT);
CREATE TABLE work(attempt TEXT PRIMARY KEY, name TEXT NOT NULL, parent TEXT, tree TEXT, result TEXT);
CREATE UNIQUE INDEX single_effect ON work(name) WHERE name != 'verify' AND result IS NOT NULL;
CREATE TABLE budget(attempt TEXT PRIMARY KEY, name TEXT, state TEXT DEFAULT 'reserved',
                    invocation INTEGER, tokens INTEGER);
-- Only an absent reservation or a confirmed non-launch permits another agent call.
CREATE VIEW pending AS SELECT work.*, budget.state FROM work JOIN budget USING(attempt)
    WHERE work.result IS NULL AND budget.state != 'released';
CREATE TABLE commits(name TEXT, head TEXT, attempt TEXT PRIMARY KEY, operation TEXT UNIQUE);
CREATE TABLE checks(iteration INTEGER PRIMARY KEY, head TEXT, report TEXT, attempt TEXT UNIQUE);
CREATE VIEW verified AS SELECT checks.head, work.attempt, work.result FROM checks JOIN work USING(attempt)
    WHERE work.name='verify' AND json_extract(report, '$.revision')=head
    AND json_extract(report, '$.errorCode') IS NULL AND json_extract(report, '$.failures')='[]';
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
    db.executescript(LEDGER)
    commands = {"node": ["node", str(Path(__file__).with_name("factory.ts"))],
                "python": [sys.executable, str(Path(__file__).with_name("factory.py"))],
                "rust": [str(ROOT / "target/debug/examples/factory")]}
    (root / "commands/refuse").mkdir(mode=0o700, parents=True)
    success = case in RECOVERY
    if success:
        steps = [(phase, 75) for phase in RECOVERY[case]] + [("publish", 75), ("resume", 0)]
    elif case in UNCERTAIN:
        steps = [(case, 75)]
    else:
        steps = [("normal", 2)]
        if case == "no-repair":
            steps.append(("retry", 2))
    if case == "recorded":
        (root / "logs").mkdir(mode=0o700)
    boundaries = []
    outputs: dict[str, object] = {}
    published = None
    other = "python" if host == "node" else "node"
    for index, (phase, code) in enumerate(steps):
        sdk = other if case != "success" and index % 2 else host
        (root / "commands" / phase).mkdir(mode=0o700)
        result = subprocess.run([*commands[sdk], root, base, case, phase], cwd=ROOT, text=True,
                                capture_output=True, timeout=40)
        assert result.returncode == code, (host, case, phase, result.stdout, result.stderr)
        work = [dict(row) for row in db.execute("SELECT * FROM work ORDER BY rowid")]
        outputs = {row["name"]: json.loads(row["result"]) for row in work if row["result"] is not None}
        live = git(root / "branches/fix", "rev-parse", "HEAD")
        latest = work[-1]
        if case in UNCERTAIN:
            name, state = phase.split("-")
            if state == "unsettled":
                state = "reserved"
            assert latest["name"] == name and latest["result"] is None and latest["tree"] is None
            charges = [dict(row) for row in db.execute("SELECT * FROM budget ORDER BY rowid")]
            assert charges[-1]["attempt"] == latest["attempt"] and charges[-1]["state"] == state
            before = list(db.iterdump())
            dirty = git(root / "branches/fix", "diff")
            assert bool(dirty) == (name != "plan")
            refused = subprocess.run([*commands[other], root, base, case, "refuse"], cwd=ROOT,
                                     text=True, capture_output=True, timeout=40)
            reason = f"Factory {name} requires reconciliation ({state})"
            assert refused.returncode != 0 and reason in refused.stderr, refused
            assert list(db.iterdump()) == before and git(root / "branches/fix", "diff") == dirty
            assert git(root / "branches/fix", "rev-parse", "HEAD") == live
            db.close()
            print(f"{host} {case}: {reason}")
            return {"base": base, "head": live, "invocations": charges, "refusal": reason}
        assert not git(root / "branches/fix", "status", "--porcelain")
        if phase != "plan-start":
            assert outputs["plan"] == {"edit": "implement", "details": "x" * 100000}
        if phase in ("plan-start", "implement-start"):
            assert live == base and latest["name"] == phase.removesuffix("-start") and latest["result"] is None
            assert not db.execute("SELECT 1 FROM budget WHERE attempt=?", (latest["attempt"],)).fetchone()
        elif phase in ("implement", "repair"):
            assert latest["name"] == phase and latest["result"] is None
            assert git(root / "repo", "rev-parse", f"{live}^") == latest["parent"]
            assert git(root / "repo", "rev-parse", f"{live}^{{tree}}") == latest["tree"]
            message = f"Factory {phase} {latest['attempt']} fix/{phase}"
            assert git(root / "repo", "show", "-s", "--format=%B", live) == message
            if phase == "implement":
                check_guards(root, commands[other], base, case, live, message)
                assert [dict(row) for row in db.execute("SELECT * FROM work ORDER BY rowid")] == work
            receipt = db.execute("SELECT head FROM commits WHERE attempt=?", (latest["attempt"],)).fetchone()
            if case == "missing-receipt":
                assert receipt is None
            else:
                assert receipt and receipt[0] == live
        else:
            assert live == db.execute("SELECT head FROM commits ORDER BY rowid DESC LIMIT 1").fetchone()[0]
        if phase == "logs":
            assert not db.execute("SELECT 1 FROM checks").fetchone()
            for side in ("left", "right"):
                assert (root / f"commands/logs/{side}-1.command/stderr").read_bytes().endswith(side.encode())
        if phase in ("checked", "verified"):
            assert latest["name"] == "verify" and ("verify" in outputs) == (phase == "verified")
            assert db.execute("SELECT head FROM verified").fetchone()[0] == live
            assert not db.execute("SELECT 1 FROM work WHERE name='publish'").fetchone()
        if phase == "publish-start":
            assert latest["name"] == "publish" and latest["result"] is None and outputs["verify"] == live
            assert not db.execute("SELECT 1 FROM publications").fetchone()
        if phase == "retry":
            assert result.stdout.strip() == "verification exhausted"
        if phase == "interrupt":
            assert latest["name"] == "verify" and "verify" not in outputs
            if case == "recorded":
                log = root / "logs/planner.transcript"
                assert log.stat().st_size > 100000
                log.unlink()
                log.parent.rmdir()
        if phase == "publish":
            assert latest["name"] == "publish" and "publish" not in outputs and outputs["verify"] == live
            assert db.execute("SELECT head FROM publications").fetchone()[0] == live
            if case == "recorded":
                # The local sink squashes the accepted change, not the live checkout.
                repo = root / "repo"
                tree = git(repo, "merge-tree", "--write-tree", base, live)
                verified = outputs["verify"]
                assert tree == git(repo, "rev-parse", f"{verified}^{{tree}}")
                published = git(repo, "commit-tree", tree, "-p", base, "-m", "Squashed fix")
                git(repo, "update-ref", "refs/heads/published", published, "")
        if phase == "resume":
            assert result.stdout.strip() == live
            if published:
                assert git(root / "repo", "rev-list", "main..published") == published
                assert git(root / "repo", "rev-parse", "published^{tree}") == git(
                    root / "repo", "rev-parse", f"{live}^{{tree}}")
        boundaries.append({"phase": phase, "sdk": sdk, "head": live, "attempt": latest["attempt"]})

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
    names = ["scan", "plan"] + ([] if case == "callback-gap" else ["scan-next"]) + ["implement"]
    if repaired:
        names.append("repair")
    assert [item["name"] for item in invocations] == names, invocations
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
                log = root / "commands" / check["attempt"].split(":")[0] / (failure["log"]["id"] + ".command")
                assert (log / "stderr").read_bytes() == b"x" * 70000 + side.encode()
    if success:
        assert outputs["implement"] == commits[0]["head"]
        assert outputs["publish"] == outputs["verify"] == outputs["repair"] == commits[-1]["head"]
        assert calls == [{"operation": "fix/publish", "attempt": boundaries[-2]["attempt"]}]
        assert publications == [{"operation": "fix/publish", "head": commits[-1]["head"]}]
    else:
        assert not calls and not publications and "publish" not in outputs
    db.close()
    print(f"{host} {case}: settled={len(invocations)} commits={len(commits)} publications={len(publications)}")
    return {"base": base, "boundaries": boundaries, "openings": openings, "invocations": rows_budget,
            "commits": commits, "checks": checks, "publicationCalls": calls, "publications": publications, "squash": published,
            "outputs": outputs}


if __name__ == "__main__":
    scenarios = (*RECOVERY, *UNCERTAIN, "no-repair", "exhausted", "budget", "denied")
    hosts = ("node", "python", "rust") if "--rust" in sys.argv[1:] else ("node", "python")
    for sdk in hosts:
        records = {}
        for scenario in (("success", "recorded") if sdk == "rust" else scenarios):
            with tempfile.TemporaryDirectory() as tmp:
                records[scenario] = run(Path(tmp), sdk, scenario)
        (ROOT / f"target/factory-{sdk}.json").write_text(json.dumps(records, indent=2) + "\n")
