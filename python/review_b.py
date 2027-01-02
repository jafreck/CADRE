import asyncio
import json
import os
import sqlite3
import sys

from cadre import Context, Durability, PersistenceError, Recovery, Session, Task, UncertainAttempt
from fixture import Store

binary, path, fault = sys.argv[1:]
db = sqlite3.connect(path, isolation_level=None)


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


async def execute(recovery: Recovery | None = None) -> int:
    task = Task("publish", publish)
    async with Session(binary) as session:
        durable = Durability("demo", "v1", "job", Store(db, fault), recovery=recovery)
        run = await session.start([task], durable=durable)
        return (await run.result()).output(task)


async def main() -> None:
    try:
        result = await execute()
    except UncertainAttempt as error:
        attempt, revision = error.attempt, error.revision
        record = db.execute("SELECT receipt FROM effects WHERE operation=?",
                            (attempt["operationKey"],)).fetchone()
        decision = Recovery.complete(error, record[0]) if record else Recovery.retry(error)
        print(json.dumps({"uncertain": attempt, "revision": revision, "metadata": error.metadata,
                          "decision": "complete" if record else "retry"}))
        result = await execute(decision)
    except PersistenceError as error:
        print(json.dumps({"failure": str(error)}))
        sys.exit(1)
    print(json.dumps({"result": result}))


try:
    asyncio.run(main())
finally:
    db.close()
