import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { Recovery, Session, task, UncertainAttempt, PersistenceError } from "./src/cadre.ts";
import { fixtureStore } from "./fixture.ts";

const [, , binary, path, fault] = process.argv;
if (!binary || !path) throw new Error("Expected runtime and test database paths");
const db = new DatabaseSync(path);
const store = fixtureStore(db, fault);

async function concurrent(runtime: string) {
  await using session = await Session.open(runtime, undefined, undefined, { lanes: { default: 4 } });
  let arrivals = 0;
  const jobs = [1, 2, 3, 4].map(n => task(`job-${n}`, async ({ checkpoint }) => {
    assert(checkpoint);
    const { operationKey, attemptId } = checkpoint.attempt;
    db.prepare("INSERT INTO launches VALUES (?, ?, '')").run(operationKey, attemptId);
    checkpoint.setMetadata(`job-${n}`, n);
    await checkpoint.flush();
    if (n % 2 === 0 || fault === "four-resume") {
      db.prepare("INSERT INTO effects VALUES (?, ?, ?)").run(operationKey, attemptId, n);
    }
    if (fault === "four-crash") {
      if (++arrivals === 4) process.exit(75);
      await new Promise<never>(() => {});
    }
    return n;
  }));
  let recovery: Recovery | undefined;
  for (let i = 0; i <= jobs.length; i++) {
    const run = await session.start(jobs, {
      durable: { workflowId: "parallel", version: "v1", runKey: "job", store, ...(recovery && { recovery }) },
    });
    try {
      const values = await run.result;
      console.log(JSON.stringify({ result: jobs.map(t => values.output(t)) }));
      return;
    } catch (error) {
      if (!(error instanceof UncertainAttempt)) throw error;
      const receipt = db.prepare("SELECT receipt FROM effects WHERE operation=?").get(error.attempt.operationKey);
      console.log(JSON.stringify({ uncertain: error.attempt, revision: error.revision, decision: receipt ? "complete" : "retry" }));
      recovery = receipt ? Recovery.complete(error, receipt.receipt) : Recovery.retry(error);
    }
  }
  throw new Error("Outstanding attempts did not settle");
}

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
  if (fault?.startsWith("four-")) await concurrent(binary);
  else console.log(JSON.stringify({ result: await execute(binary) }));
} catch (error) {
  if (error instanceof PersistenceError) {
    console.log(JSON.stringify({ failure: error.message }));
    process.exitCode = 1;
  } else if (error instanceof UncertainAttempt) {
    const { attempt, revision, metadata } = error;
    const record = db.prepare("SELECT receipt FROM effects WHERE operation=?").get(attempt.operationKey);
    const decision = record ? Recovery.complete(error, record.receipt) : Recovery.retry(error);
    console.log(JSON.stringify({ uncertain: attempt, revision, metadata, decision: record ? "complete" : "retry" }));
    console.log(JSON.stringify({ result: await execute(binary, decision) }));
  } else throw error;
} finally {
  db.close();
}
