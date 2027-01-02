import asyncio
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

from cadre import Attempt, CompletedAttempt, Context, Session, Task


async def main(directory: Path) -> None:
    files = {"red": "Red apples\n", "green": "Green pears\n"}
    with closing(sqlite3.connect(directory / "ledger.db", autocommit=True)) as db:
        db.execute("CREATE TABLE IF NOT EXISTS exports (name TEXT PRIMARY KEY, body TEXT NOT NULL, done INTEGER DEFAULT 0)")

        async def before(event: Attempt) -> None:
            db.execute("INSERT INTO exports(name, body) VALUES (?, ?) ON CONFLICT(name) DO NOTHING",
                       (event.task, files[event.task]))

        async def completed(event: CompletedAttempt) -> None:
            db.execute("UPDATE exports SET done = 1 WHERE name = ?", (event.task,))

        async def export(ctx: Context) -> None:
            name = ctx.attempt.task
            with (directory / f"{name}.txt").open("x", encoding="utf-8", newline="") as output:
                output.write(files[name])

        remaining = []
        for name, body in files.items():
            path = directory / f"{name}.txt"
            row = db.execute("SELECT body, done FROM exports WHERE name = ?", (name,)).fetchone()
            if row and row[0] != body:
                raise RuntimeError(f"Changed intent for {name}")
            if path.exists():
                if not row or path.read_bytes() != body.encode():
                    raise RuntimeError(f"Unexpected file: {path}")
                if not row[1]:  # The write succeeded before the hook could record it.
                    db.execute("UPDATE exports SET done = 1 WHERE name = ?", (name,))
                continue
            if row and row[1]:
                raise RuntimeError(f"Missing export: {path}")
            remaining.append(Task(name, export))

        if remaining:
            async with Session(on_before_attempt=before, on_attempt_completed=completed) as session:
                run = await session.start(remaining)
                await run.result()
        print(f"Exported {len(remaining)} files")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("Usage: python ledger.py DIRECTORY")
    asyncio.run(main(Path(sys.argv[1])))
