import asyncio
import json
import os
import sqlite3
import sys

from cadre import Context, Durability, PersistenceError, Recovery, Session, Task, UncertainAttempt
from fixture import Store

binary, path, fault = sys.argv[1:]
db = sqlite3.connect(path, isolation_level=None)


async def concurrent() -> None:
    arrivals = 0

    async def work(ctx: Context, n: int) -> int:
        nonlocal arrivals
        cp = ctx.checkpoint
        assert cp
        operation, attempt = cp.attempt["operationKey"], cp.attempt["attemptId"]
        db.execute("INSERT INTO launches VALUES (?, ?, '')", (operation, attempt))
        cp.set_metadata(f"job-{n}", n)
        await cp.flush()
        if n % 2 == 0 or fault == "four-resume":
            db.execute("INSERT INTO effects VALUES (?, ?, ?)", (operation, attempt, n))
        if fault == "four-crash":
            arrivals += 1
            if arrivals == 4:
                os._exit(75)
            await asyncio.Future()
        return n

    def job(n: int) -> Task[int]:
        return Task(f"job-{n}", lambda ctx: work(ctx, n))

    tasks = [job(i) for i in range(1, 5)]
    recovery = None
    async with Session(runtime=binary, lanes={"default": 4}) as session:
        for _ in range(len(tasks) + 1):
            config = Durability("parallel", "v1", "job", Store(db), recovery=recovery)
            run = await session.start(tasks, durable=config)
            try:
                values = await run.result()
                print(json.dumps({"result": [values.output(t) for t in tasks]}))
                return
            except UncertainAttempt as error:
                receipt = db.execute("SELECT receipt FROM effects WHERE operation=?",
                                     (error.attempt["operationKey"],)).fetchone()
                print(json.dumps({"uncertain": error.attempt, "revision": error.revision,
                                  "decision": "complete" if receipt else "retry"}))
                recovery = Recovery.complete(error, receipt[0]) if receipt else Recovery.retry(error)
    raise AssertionError("outstanding attempts did not settle")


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
    async with Session(runtime=binary) as session:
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
    asyncio.run(concurrent() if fault.startswith("four-") else main())
finally:
    db.close()
