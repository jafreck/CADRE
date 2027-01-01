import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { Session, task, UncertainAttempt, PersistenceError, type CheckpointStore } from "./src/cadre.ts";
import type { Recovery } from "./src/wire.ts";

const [, , binary, path, fault] = process.argv;
if (!binary || !path) throw new Error("Expected runtime and test database paths");
const db = new DatabaseSync(path);
const store: CheckpointStore = {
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

const publish = task("publish", async ({ checkpoint }) => {
  assert(checkpoint);
  const { operationKey, attemptId } = checkpoint.attempt;
  db.prepare("INSERT INTO launches VALUES (?, ?, ?)").run(
    operationKey, attemptId, String(checkpoint.getMetadata("head") ?? ""));
  checkpoint.setMetadata("head", "abc");
  await checkpoint.flush();
  if (fault === "after-flush") process.exit(75);
  db.prepare("INSERT INTO effects VALUES (?, ?, 42)").run(operationKey, attemptId);
  if (fault === "after-effect") process.exit(75);
  return 42;
});

async function execute(runtime: string, recovery?: Recovery) {
  await using session = await Session.open(runtime);
  const run = await session.start([publish], {
    durable: { workflowId: "demo", version: "v1", runKey: "job", store, ...(recovery && { recovery }) },
  });
  return (await run.result).output(publish);
}

try {
  console.log(JSON.stringify({ result: await execute(binary) }));
} catch (error) {
  if (error instanceof PersistenceError) {
    console.log(JSON.stringify({ failure: error.message }));
    process.exitCode = 1;
  } else if (error instanceof UncertainAttempt) {
    const { attempt, revision, metadata } = error;
    const record = db.prepare("SELECT receipt FROM effects WHERE operation=?").get(attempt.operationKey);
    const attemptId = attempt.attemptId;
    const decision: Recovery = record ? { action: "complete", attemptId, revision, value: record.receipt }
      : { action: "retry", attemptId, revision };
    console.log(JSON.stringify({ uncertain: attempt, revision, metadata, decision: decision.action }));
    console.log(JSON.stringify({ result: await execute(binary, decision) }));
  } else throw error;
} finally {
  db.close();
}
