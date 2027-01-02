"""Switch SDKs at each application-owned restart; no Cadre checkpoint store."""
import json
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

from workspace import ROOT, git, setup

COMMANDS = {"node": ["node", "node/migration.ts"], "python": [sys.executable, "python/migration.py"]}


def exercise(root: Path, first: str, second: str) -> list[dict]:
    repo = root / "repo"
    base = setup(root)
    git(repo, "branch", "migration", base)
    (root / "source").write_text("red blue\n")
    (root / "attachment").write_text("word list\n")
    db = sqlite3.connect(root / "migration.db", isolation_level=None)
    db.execute("CREATE TABLE receipts(name TEXT PRIMARY KEY, value TEXT NOT NULL)")
    trace = []

    def run(host: str, expected: list[str], *args: str) -> dict[str, str]:
        result = subprocess.run([*COMMANDS[host], root, *args], cwd=ROOT, capture_output=True, text=True, timeout=20)
        assert result.returncode == 0, (host, result.stdout, result.stderr)
        grants = json.loads(result.stdout)
        assert grants == expected, grants
        assert git(repo, "rev-parse", "HEAD") == base and not git(repo, "status", "--porcelain")
        assert git(repo, "worktree", "list", "--porcelain").count("worktree ") == 1
        rows = dict(db.execute("SELECT name, value FROM receipts ORDER BY rowid"))
        assert list(rows).index("T-2") < list(rows).index("reason")
        assert rows["spent"] == "1" and rows["T-2"] == "drained"
        assert rows["reason"] == "Reader needs a tokenizer first"
        # Normalize only Git identities, not grant order or semantic results.
        names = {rows[key]: key for key in ("header", "T-3", "T-4", "verified", "T-5") if key in rows}
        trace.append({"grants": grants, "receipts": {k: names.get(v, v) for k, v in rows.items()}})
        print(f"{host}: {' '.join(grants)} -> {git(repo, 'rev-parse', 'migration')}")
        return rows

    stopped = run(first, ["header", "plan", "T-1", "T-2"])
    assert set(stopped) == {"spent", "header", "T-2", "reason"}
    assert git(repo, "rev-parse", "migration") == stopped["header"]
    assert git(repo, "rev-parse", "migration^") == base
    assert git(repo, "diff", "--name-only", base, "migration") == "left"

    merged = run(second, ["plan", "T-3", "T-4", "merge", "verify"])
    assert stopped.items() <= merged.items() and merged["stale"] == merged["T-4"]
    for name in ("T-3", "T-4"):
        assert git(repo, "rev-parse", merged[name] + "^") == stopped["header"]
    assert git(repo, "show", "-s", "--format=%P", "migration").split() == [merged["T-3"], merged["T-4"]]
    assert git(repo, "rev-parse", "migration") == merged["verified"]
    assert git(repo, "show", "migration:right") == "2"

    redone = run(first, ["plan", "T-5", "merge", "verify"], "undo")
    assert merged.items() <= redone.items()
    assert git(repo, "rev-parse", "migration^") == redone["undo"] == merged["T-3"]
    assert git(repo, "rev-parse", "migration") == redone["T-5"] == redone["reverified"]
    assert git(repo, "diff", "--name-only", merged["verified"], "migration") == "right"
    assert git(repo, "show", "migration:right") == "tokens:2"
    assert (root / "source").read_text() == "red blue\n" and (root / "attachment").read_text() == "word list\n"
    db.close()
    return trace


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir=ROOT / "target") as directory:
        forward = exercise(Path(directory), "node", "python")
    with tempfile.TemporaryDirectory(dir=ROOT / "target") as directory:
        reverse = exercise(Path(directory), "python", "node")
    assert forward == reverse
    (ROOT / "target/migration.json").write_text(json.dumps(forward, indent=2) + "\n")
