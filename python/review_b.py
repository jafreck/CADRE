import asyncio
import json
import os
import sqlite3
import sys

import wire
from cadre import Context, Durability, PersistenceError, Session, Task, UncertainAttempt

binary, path, fault = sys.argv[1:]
db = sqlite3.connect(path, isolation_level=None)


class Store:
    async def load(self, run_key: str) -> wire.Snapshot | None:
        row = db.execute("SELECT snapshot FROM saves WHERE run_key=? ORDER BY revision DESC LIMIT 1",
                         (run_key,)).fetchone()
        return json.loads(row[0]) if row else None

    async def save(self, run_key: str, expected_revision: int, snapshot: wire.Snapshot) -> int:
        rev = snapshot["revision"]
        with db:
            db.execute("BEGIN IMMEDIATE")
            db.execute("INSERT INTO saves VALUES (?, ?, ?, ?)",
                       (run_key, expected_revision, rev, json.dumps(snapshot, separators=(",", ":"))))
            if fault == "before-commit" and rev == 1:
                os._exit(75)
            if fault == f"fail-{rev}":
                raise OSError("injected write failure")
        if ((fault == "lost-launch-ack" and rev == 1) or (fault == "lost-flush-ack" and rev == 2)
                or (fault == "lost-result-ack" and rev == 3)):
            os._exit(75)
        return rev


async def publish(ctx: Context) -> int:
    cp = ctx.checkpoint
    assert cp
    operation, attempt = cp.attempt["operationKey"], cp.attempt["attemptId"]
    previous = cp.get_metadata("head", "")
    db.execute("INSERT INTO launches VALUES (?, ?, ?)", (operation, attempt, previous))
    cp.set_metadata("head", "abc")
    await cp.flush()
    if fault == "after-flush":
        os._exit(75)
    db.execute("INSERT INTO effects VALUES (?, ?, 42)", (operation, attempt))
    if fault == "after-effect":
        os._exit(75)
    return 42


async def execute(recovery: wire.Recovery | None = None) -> int:
    task = Task("publish", publish)
    async with Session(binary) as session:
        durable = Durability("demo", "v1", "job", Store(), recovery=recovery)
        run = await session.start([task], durable=durable)
        return (await run.result()).output(task)


async def main() -> None:
    try:
        result = await execute()
    except UncertainAttempt as error:
        attempt, revision = error.attempt, error.revision
        record = db.execute("SELECT receipt FROM effects WHERE operation=?",
                            (attempt["operationKey"],)).fetchone()
        decision: wire.Recovery
        if record:
            decision = {"action": "complete", "attemptId": attempt["attemptId"],
                        "revision": revision, "value": record[0]}
        else:
            decision = {"action": "retry", "attemptId": attempt["attemptId"], "revision": revision}
        print(json.dumps({"uncertain": attempt, "revision": revision, "metadata": error.metadata,
                          "decision": decision["action"]}))
        result = await execute(decision)
    except PersistenceError as error:
        print(json.dumps({"failure": str(error)}))
        sys.exit(1)
    print(json.dumps({"result": result}))


try:
    asyncio.run(main())
finally:
    db.close()
