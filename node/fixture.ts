import type { DatabaseSync } from "node:sqlite";
import type { CheckpointStore } from "@cadre-dev/sdk";

export function fixtureStore(db: DatabaseSync, fault?: string): CheckpointStore {
  return {
    async load(key) {
      const row = db.prepare("SELECT snapshot FROM saves WHERE run_key=? ORDER BY revision DESC LIMIT 1").get(key);
      return row ? JSON.parse(String(row.snapshot)) : null;
    },
    async save(key, expected, snapshot) {
      const rev = snapshot.revision;
      db.exec("BEGIN IMMEDIATE");
      try {
        db.prepare("INSERT INTO saves VALUES (?, ?, ?, ?)").run(key, expected, rev, JSON.stringify(snapshot));
        if (fault === "before-commit" && rev === 1) process.exit(75);
        if (fault === `fail-${rev}`) throw new Error("injected write failure");
        db.exec("COMMIT");
      } catch (error) {
        db.exec("ROLLBACK");
        throw error;
      }
      if ((fault === "lost-launch-ack" && rev === 1) || (fault === "lost-flush-ack" && rev === 2)
          || (fault === "lost-result-ack" && rev === 3)) {
        process.exit(75);
      }
      return rev;
    },
  };
}
