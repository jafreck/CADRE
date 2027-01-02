"""Transactional adapter for the two demonstrations, not part of the SDK."""
import json
import os
import sqlite3

from cadre import Snapshot


class Store:
    def __init__(self, db: sqlite3.Connection, fault: str = ""):
        self.db = db
        self.fault = fault

    async def load(self, run_key: str) -> Snapshot | None:
        row = self.db.execute("SELECT snapshot FROM saves WHERE run_key=? ORDER BY revision DESC LIMIT 1",
                              (run_key,)).fetchone()
        return json.loads(row[0]) if row else None

    async def save(self, run_key: str, expected_revision: int, snapshot: Snapshot) -> int:
        rev = snapshot["revision"]
        fault, db = self.fault, self.db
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
