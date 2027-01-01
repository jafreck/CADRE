"""Run each half in its own process, SDK and runtime, sharing only the SQLite file."""
import json
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RUNTIME = ROOT / "target/debug/cadre-runtime"
COMMANDS = {"node": ["node", "node/review-b.ts"], "python": [sys.executable, "python/review_b.py"]}
CRASHES = ("before-commit", "lost-launch-ack", "lost-flush-ack", "after-flush", "after-effect", "lost-result-ack")


def execute(host: str, path: Path, fault: str, code: int) -> list[dict]:
    child = subprocess.run([*COMMANDS[host], RUNTIME, path, fault], cwd=ROOT,
                           timeout=15, capture_output=True, text=True)
    assert child.returncode == code, (host, fault, child.returncode, child.stdout, child.stderr)
    return [json.loads(line) for line in child.stdout.splitlines()]


def history(db: sqlite3.Connection) -> list[dict]:
    rows = db.execute("SELECT snapshot FROM saves ORDER BY revision")
    return [json.loads(row[0]) for row in rows]


def revisions(snapshots: list[dict]) -> str:
    return "[" + ",".join(f"{s['revision']}:{s['state']['status']}" for s in snapshots) + "]"


def scenario(first: str, second: str, fault: str, directory: Path) -> tuple[str, dict]:
    path = directory / f"{first}-{fault}.db"
    db = sqlite3.connect(path, isolation_level=None)
    db.executescript((ROOT / "tests/store.sql").read_text())
    failed = fault.startswith("fail-")
    output = execute(first, path, fault, 1 if failed else 75)
    before = history(db)
    if failed:
        assert len(output) == 1 and "failure" in output[0], output
        assert len(before) == int(fault[-1]) - 1
    else:
        assert not output
    initial_effects = db.execute("SELECT count(*) FROM effects").fetchone()[0]
    assert initial_effects == int(fault in ("after-effect", "lost-result-ack", "fail-3"))
    if len(before) >= 2:
        assert before[1]["metadata"] == {"head": "abc"}
    messages = execute(second, path, "resume", 0)
    assert messages.pop() == {"result": 42}
    text = f"{fault}: {revisions(before)} -> "
    if before and before[-1]["state"]["status"] == "running":
        saved = before[-1]
        attempt = saved["state"]["attempt"]
        decision = "complete" if initial_effects else "retry"
        assert messages == [{"uncertain": attempt, "metadata": saved["metadata"],
                             "revision": saved["revision"], "decision": decision}]
        text += "uncertain -> " + ("reconcile" if initial_effects else "retry") + " -> "
    else:
        assert not messages
    after = history(db)
    assert after[:len(before)] == before
    assert after[-1]["outputs"] == {"publish": 42}
    assert after[-1]["state"] == {"status": "completed"}
    launches = db.execute("SELECT * FROM launches ORDER BY rowid").fetchall()
    effects = db.execute("SELECT * FROM effects").fetchall()
    assert len(launches) == 1 + int(fault in ("after-flush", "lost-flush-ack", "fail-2")), launches
    assert len({attempt for _, attempt, _ in launches}) == len(launches)
    assert len({op for op, _, _ in launches}) == 1
    assert effects == [(launches[-1][0], launches[-1][1], 42)]
    if fault in ("after-flush", "lost-flush-ack"):
        assert launches[-1][2] == "abc"
    for op, attempt, _ in launches:
        assert any(s["state"].get("attempt") == {"operationKey": op, "task": "publish",
                                                "attemptId": attempt} for s in after)
    text += revisions(after[len(before):]) if after != before else "restored"
    # An identical write is safe, a competing write cannot replace even the head.
    row = db.execute("SELECT * FROM saves ORDER BY revision DESC LIMIT 1").fetchone()
    db.execute("INSERT INTO saves VALUES (?, ?, ?, ?)", row)
    old = db.execute("SELECT * FROM saves WHERE revision=1").fetchone()
    for stale in [(*row[:3], "{}"), old]:
        try:
            db.execute("INSERT INTO saves VALUES (?, ?, ?, ?)", stale)
        except sqlite3.IntegrityError as error:
            assert "checkpoint conflict" in str(error)
        else:
            raise AssertionError("competing write succeeded")
    assert history(db) == after
    db.close()
    return text + f" effects={len(effects)}", {
        "beforeRestart": len(before), "saves": after, "launches": launches,
        "effects": effects, "recovery": messages, "errors": output,
    }


def main() -> None:
    expected = (ROOT / "tests/review-b.txt").read_text().splitlines()
    for first, second in [("node", "python"), ("python", "node")]:
        print(f"{first} -> {second}")
        records = {}
        trace = []
        with tempfile.TemporaryDirectory() as directory:
            for fault in (*CRASHES, "fail-1", "fail-2", "fail-3"):
                line, records[fault] = scenario(first, second, fault, Path(directory))
                print(line)
                if fault in CRASHES:
                    trace.append(line)
        assert trace == expected, trace
        (ROOT / f"target/{first}-to-{second}.json").write_text(json.dumps(records, indent=2) + "\n")


if __name__ == "__main__":
    main()
