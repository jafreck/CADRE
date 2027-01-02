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


def ledger(path: Path) -> sqlite3.Connection:
    db = sqlite3.connect(path, isolation_level=None)
    db.executescript((ROOT / "tests/store.sql").read_text())
    # A later save containing the attempt does not establish intent-before-launch.
    db.executescript("""
        CREATE TRIGGER require_intent BEFORE INSERT ON launches BEGIN
            SELECT RAISE(ABORT, 'launch before committed intent') WHERE NOT EXISTS (
                SELECT 1 FROM json_each((SELECT snapshot FROM saves ORDER BY revision DESC LIMIT 1), '$.attempts')
                WHERE value ->> 'attemptId' = NEW.attempt AND value ->> 'operationKey' = NEW.operation
            );
        END;
    """)
    return db


def execute(host: str, path: Path, fault: str, code: int) -> list[dict]:
    child = subprocess.run([*COMMANDS[host], RUNTIME, path, fault], cwd=ROOT,
                           timeout=15, capture_output=True, text=True)
    assert child.returncode == code, (host, fault, child.returncode, child.stdout, child.stderr)
    return [json.loads(line) for line in child.stdout.splitlines()]


def history(db: sqlite3.Connection) -> list[dict]:
    rows = db.execute("SELECT snapshot FROM saves ORDER BY revision")
    return [json.loads(row[0]) for row in rows]


def revisions(snapshots: list[dict]) -> str:
    return "[" + ",".join(f"{s['revision']}:{'running' if s['attempts'] else 'completed'}" for s in snapshots) + "]"


def scenario(first: str, second: str, fault: str, directory: Path) -> tuple[str, dict]:
    path = directory / f"{first}-{fault}.db"
    db = ledger(path)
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
    if before and before[-1]["attempts"]:
        saved = before[-1]
        attempt, = saved["attempts"]
        decision = "complete" if initial_effects else "retry"
        assert messages == [{"uncertain": attempt, "metadata": saved["metadata"],
                             "revision": saved["revision"], "decision": decision}]
        text += "uncertain -> " + ("reconcile" if initial_effects else "retry") + " -> "
    else:
        assert not messages
    after = history(db)
    assert after[:len(before)] == before
    assert after[-1]["outputs"] == {"publish": 42}
    assert not after[-1]["attempts"] and not after[-1].get("failure")
    launches = db.execute("SELECT * FROM launches ORDER BY rowid").fetchall()
    effects = db.execute("SELECT * FROM effects").fetchall()
    assert len(launches) == 1 + int(fault in ("after-flush", "lost-flush-ack", "fail-2")), launches
    assert len({attempt for _, attempt, _ in launches}) == len(launches)
    assert len({op for op, _, _ in launches}) == 1
    assert effects == [(launches[-1][0], launches[-1][1], 42)]
    if fault in ("after-flush", "lost-flush-ack"):
        assert launches[-1][2] == "abc"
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


def concurrent(first: str, second: str, directory: Path) -> dict:
    path = directory / "concurrent.db"
    db = ledger(path)
    assert not execute(first, path, "four-crash", 75)
    initial = history(db)[-1]
    attempts = initial["attempts"]
    assert len({a["attemptId"] for a in attempts}) == len(attempts) == 4
    expected = {f"job-{n}": n for n in range(1, 5)}
    assert initial["metadata"] == expected and not initial["outputs"]
    receipts = dict(db.execute("SELECT operation, receipt FROM effects"))
    assert sorted(receipts.values()) == [2, 4]
    messages = execute(second, path, "four-resume", 0)
    assert messages.pop() == {"result": [1, 2, 3, 4]}
    assert len(messages) == 4 and {m["uncertain"]["attemptId"] for m in messages} == {a["attemptId"] for a in attempts}
    revisions = [m["revision"] for m in messages]
    assert revisions[0] == initial["revision"] and revisions == sorted(set(revisions))
    for message in messages:
        assert message["uncertain"] in attempts
        assert message["decision"] == ("complete" if message["uncertain"]["operationKey"] in receipts else "retry")
    effects = db.execute("SELECT operation, attempt, receipt FROM effects ORDER BY receipt").fetchall()
    assert [row[2] for row in effects] == [1, 2, 3, 4]
    assert len(set(row[0] for row in effects)) == 4
    launches = db.execute("SELECT operation, attempt FROM launches").fetchall()
    assert len(launches) == len({row[1] for row in launches}) == 6
    for op, attempt, _ in effects:
        assert (op, attempt) in launches
        assert sum(key == op for key, _ in launches) == (1 if op in receipts else 2)
    final = history(db)[-1]
    assert not final["attempts"] and not final.get("failure") and final["outputs"] == expected
    db.close()
    print("four-crash: 4 outstanding -> 2 reconciled + 2 retried -> 4 effects")
    return {"initial": initial, "recovery": messages, "effects": effects, "final": final}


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
            records["four-crash"] = concurrent(first, second, Path(directory))
        assert trace == expected, trace
        (ROOT / f"target/{first}-to-{second}.json").write_text(json.dumps(records, indent=2) + "\n")


if __name__ == "__main__":
    main()
