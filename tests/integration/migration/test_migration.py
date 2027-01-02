"""Switch SDKs at application-owned restarts using Git and the migration ledger."""
import json
import sqlite3
import subprocess
import sys
import tempfile
from itertools import permutations
from pathlib import Path

from tests.workspace import ROOT, git, setup

COMMANDS = {"node": ["node", Path(__file__).with_name("migration.ts")], "python": []}
ROLES = json.loads((ROOT / "tests/fixtures/role-schemas.json").read_text())


def exercise(root: Path, first: str, second: str, case: str) -> list[dict]:
    repo = root / "repo"
    base = setup(root)
    git(repo, "branch", "migration", base)
    (root / "source").write_text("red blue\n")
    attachment = root / "attachment"
    attachment.write_text("word list\n")
    db = sqlite3.connect(root / "migration.db", isolation_level=None)
    db.execute("CREATE TABLE receipts(name TEXT PRIMARY KEY, value TEXT NOT NULL)")
    db.execute("INSERT INTO receipts VALUES ('base', ?)", (base,))
    trace = []
    answers = {"initial": ROLES["plan-unit"]["valid"], "failure": ROLES["task"][case],
               "patches": ROLES["replan"]["byReason"], "undo": ROLES["plan-unit"]["undo"]}
    reason = answers["failure"]["replanReason"]
    fixture = root / "answers.json"
    fixture.write_text(json.dumps(answers))

    def run(host: str, grants: list[str], action: str = "resume", interrupt: str = "",
            error: str = "") -> dict[str, str]:
        result = subprocess.run([sys.executable, Path(__file__).with_name("migration.py"),
                                 root, action, interrupt, *COMMANDS[host]], cwd=ROOT,
                                capture_output=True, text=True, timeout=20)
        if error:
            assert result.returncode == 1 and error in result.stderr, (host, result.stdout, result.stderr)
        else:
            assert result.returncode == (75 if interrupt else 0), (host, result.stdout, result.stderr)
        assert json.loads(result.stdout) == grants, result.stdout
        assert git(repo, "rev-parse", "HEAD") == base and not git(repo, "status", "--porcelain")
        assert git(repo, "worktree", "list", "--porcelain").count("worktree ") == 1
        rows = dict(db.execute("SELECT name, value FROM receipts ORDER BY rowid"))
        assert list(rows).index("T-2") < list(rows).index("reason")
        assert rows["spent"] == "1" and rows["T-2"] == "drained" and rows["reason"] == reason
        # Normalize only Git identities, not grant order or semantic results.
        names = {rows[key]: key for key in ("base", "header", "verified", "T-3", "T-4", "T-5", "T-6") if key in rows}
        tip = git(repo, "rev-parse", "migration")
        trace.append({"grants": grants, "boundary": error or interrupt or action, "integration": names[tip],
                      "receipts": {k: names.get(v, v) for k, v in rows.items()}})
        print(f"{host}: {error or interrupt or action} {grants} -> {tip}")
        return rows

    stopped = run(first, ["header", "plan", "T-1", "T-2"])
    assert set(stopped) == {"base", "spent", "header", "T-2", "reason"}
    assert git(repo, "rev-parse", stopped["header"] + "^") == base
    assert git(repo, "diff", "--name-only", base, stopped["header"]) == "left"
    assert git(repo, "rev-parse", "migration") == base

    if case == "valid":
        # Schema-valid but unsafe plans must fail before any child can wait for a missing partner.
        for ids, error in [(["T-1"], "unsupported migration plan"), (["T-4", "T-6"], "overlapping writers")]:
            fixture.write_text(json.dumps({**answers, "patches": {reason: {"status": "pass", "planPatch": ids}}}))
            assert run(second, ["plan"], error=error) == stopped
        fixture.write_text(json.dumps(answers))

        # A real check fails after building both siblings. Neither may reach the integration ref.
        attachment.write_text("different header\n")
        failed = run(second, ["plan", "T-3", "T-4", "merge", "verify"], error="candidate verification failed")
        assert failed["stale"] == failed["T-4"] and "verified" not in failed
        attachment.write_text("word list\n")
        ready = run(first, ["plan", "merge", "verify"], interrupt="before-cas")
        assert failed.items() <= ready.items() and "integrated" not in ready
        assert git(repo, "reflog", "show", "--format=%H", "migration") == base
        assert git(repo, "show", "-s", "--format=%P", ready["verified"]).split() == [ready["T-3"], ready["T-4"]]
        for name in ("T-3", "T-4"):
            assert git(repo, "rev-parse", ready[name] + "^") == stopped["header"]

        # A third head is not evidence that our interrupted CAS succeeded.
        git(repo, "update-ref", "refs/heads/migration", stopped["header"], base)
        assert run(second, [], error="stale integration ref") == ready
        git(repo, "update-ref", "refs/heads/migration", base, stopped["header"])
        merged = run(second, [])
        assert ready.items() <= merged.items()
    else:
        merged = run(second, ["plan", "T-3", "T-6", "merge", "verify"])
        assert "stale" not in merged and merged["verified"] == merged["T-6"]
        assert git(repo, "rev-parse", merged["T-6"] + "^") == merged["T-3"]
        assert git(repo, "rev-parse", merged["T-3"] + "^") == stopped["header"]
    assert stopped.items() <= merged.items()
    assert json.loads(merged["patch"]) == answers["patches"][reason]["planPatch"]
    assert git(repo, "rev-parse", "migration") == merged["verified"] == merged["integrated"]
    assert git(repo, "show", "migration:right") == "2"

    pending = run(first, ["plan", "T-5", "merge", "verify"], "undo", "after-cas")
    assert merged.items() <= pending.items() and "reintegrated" not in pending
    assert git(repo, "rev-parse", "migration^") == pending["undo"] == merged["T-3"]
    assert git(repo, "rev-parse", "migration") == pending["T-5"] == pending["reverified"]
    history = git(repo, "reflog", "show", "--format=%H", "migration")
    assert history.splitlines()[:2] == [pending["reverified"], merged["verified"]]
    fixture.unlink()  # No provider or planner is needed to reconcile the CAS.
    redone = run(second, [])
    assert redone == {**pending, "reintegrated": pending["reverified"]}
    assert run(first, [], "undo") == redone
    assert git(repo, "reflog", "show", "--format=%H", "migration") == history
    assert git(repo, "diff", "--name-only", merged["verified"], "migration") == "right"
    assert git(repo, "show", "migration:right") == "tokens:2"
    assert (root / "source").read_text() == "red blue\n" and attachment.read_text() == "word list\n"
    db.close()
    return trace


if __name__ == "__main__":
    if "--rust" in sys.argv[1:]:
        COMMANDS["rust"] = [ROOT / "target/debug/examples/migration"]
    traces = {}
    for scenario in ("valid", "alternate"):
        for first, second in permutations(COMMANDS, 2):
            with tempfile.TemporaryDirectory(dir=ROOT / "target") as directory:
                trace = exercise(Path(directory), first, second, scenario)
            expected = traces.setdefault(scenario, trace)
            assert trace == expected, (scenario, first, second)
    (ROOT / "target/migration.json").write_text(json.dumps(traces, indent=2) + "\n")
