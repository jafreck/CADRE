import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fixtureStore } from "./fixture.ts";
import { AgentError, expand, Recovery, Session, task, UncertainAttempt, RuntimeError,
  type Agent, type Context, type Durability, type Execution } from "@cadre-dev/sdk";

const [, , root, base, scenario, phase] = process.argv;
if (!root || !base || !scenario || !phase) throw new Error("Run make review-c");
const db = new DatabaseSync(resolve(root, "ledger.db"));
const store = fixtureStore(db);
const saved = await store.load("fix");
const recording = scenario === "recorded" && !saved;
const policy = { root: resolve(root, "branches"), writable: true, tool: resolve("tests/acp_peer.py"),
  commandDirectory: resolve(root, "commands"),
  transcriptDirectory: recording ? resolve(root, "logs") : null };
await using session = await Session.open({ runtime: process.env.CADRE_RUNTIME, policy, repository: resolve(root, "repo") });
const expected = saved?.metadata.lastGoodCommitSha;
if (saved && typeof expected !== "string") throw new Error("Missing last good commit");
const lease = await session.workspace.checkout("fix", { base: "main",
  baseSha: base, expectedHead: typeof expected === "string" ? expected : null });
assert(lease.clean);
const { proof } = await session.use(lease).verify();
assert(proof?.networkDenied && proof.protectedWriteDenied && proof.workspaceWritable);
db.prepare("INSERT INTO openings VALUES (?, ?, ?)").run(phase, lease.head, JSON.stringify(proof));

async function agent(ctx: Context, name: string, mode: string, options: Agent = { prompt: name }, checkout = lease) {
  const attempt = ctx.checkpoint?.attempt.attemptId ?? name;
  const reservation = db.prepare("INSERT INTO budget(attempt,name) SELECT ?,? WHERE (SELECT count(*) FROM budget WHERE state!='released') < ?")
    .run(attempt, name, scenario === "budget" ? 4 : 5);
  if (!reservation.changes) throw new Error("Budget exhausted");
  function settle(execution?: Execution, rejected = false) {
    const outcome = execution?.report.agent;
    const state = outcome?.launched ? "settled" : outcome || rejected ? "released" : "unknown";
    const row = db.prepare("UPDATE budget SET state=?,invocation=?,tokens=? WHERE attempt=? AND state='reserved'")
      .run(state, execution?.invocation ?? null, outcome?.usage.totalTokens ?? null, attempt);
    assert.equal(row.changes, 1);
  }
  const evidence = ctx.failures.flatMap(f => f.log?.complete ? [f.log.id] : []);
  const result = await ctx.use(checkout).agent({ program: "/tool", args: [mode], evidence, writable: !["scan", "plan"].includes(mode),
    network: scenario === "denied" && name === "repair" }, options).catch(error => {
    settle(error instanceof AgentError ? error.execution : undefined,
      error instanceof RuntimeError && error.problem.code === "LAUNCH_REJECTED");
    throw error;
  });
  settle(result);
  assert.equal(result.report.agent?.stopReason, "end_turn");
  return result;
}

async function edit(ctx: Context, name: string, mode: string) {
  const cp = ctx.checkpoint;
  assert(cp);
  const head = cp.getMetadata("lastGoodCommitSha") ?? lease.head;
  assert.equal(typeof head, "string");
  await agent(ctx, name, mode);
  const commit = await ctx.use(lease).commit(name, String(head));
  assert(commit.clean);
  db.prepare("INSERT INTO commits VALUES (?, ?, ?)").run(name, commit.head, cp.attempt.attemptId);
  cp.setMetadata("lastGoodCommitSha", commit.head);
  await cp.flush();
  return commit.head;
}

const workPlan: Record<string, unknown> = JSON.parse(readFileSync("tests/work-plan.json", "utf8"));
function decodePlan(value: unknown) {
  assert(value && typeof value === "object" && "edit" in value && typeof value.edit === "string" &&
    "details" in value && typeof value.details === "string");
  return { edit: value.edit, details: value.details };
}
const plan = task("plan", async ctx => {
  assert(!saved, "planner unavailable after restart");
  const result = await agent(ctx, "plan", "plan", {
    prompt: "Return a WorkPlan", output: { mode: "json", schema: workPlan, maxBytes: 150000 },
    transcript: recording ? "planner" : null,
  });
  return result.decode(decodePlan);
}, [], { outputSchema: workPlan });
const implement = task("implement", ctx => edit(ctx, "implement", ctx.output(plan).edit), [plan]);
const verify = task("verify", async ctx => {
  const cp = ctx.checkpoint;
  assert(cp);
  const workspace = ctx.use(lease);
  const info = await workspace.diff();
  assert(info.clean && info.head === cp.getMetadata("lastGoodCommitSha"));
  cp.setMetadata("checkedHead", info.head);
  if (phase === "interrupt") {
    await cp.flush();
    process.exit(75);
  }
  const command = (side: string) => ({ program: "/usr/bin/python3", args: ["-I", "check.py", side], log: `${side}-${ctx.iteration}` });
  const allowed = info.changedPaths?.length === 1 && info.changedPaths[0] === "value";
  const checks = await workspace.check([command("left"), command("right")], {
    policies: [{ name: "diff-guard", failure: allowed ? null : "unexpected change" }],
  });
  assert.equal(checks.revision, info.head);
  db.prepare("INSERT INTO checks VALUES (?, ?, ?)").run(ctx.iteration, info.head, JSON.stringify(checks));
  return info.head;
}, [implement], { outputSchema: { type: "string" } });
const repair = { id: "repair", run(ctx: Context) {
  assert.equal(ctx.failures.length, 2);
  return edit(ctx, "repair", scenario === "exhausted" ? "bad-repair" : "repair");
} };
const publish = task("publish", async ctx => {
  const cp = ctx.checkpoint;
  assert(cp);
  db.prepare("INSERT INTO publication_calls VALUES (?, ?)").run(cp.attempt.operationKey, cp.attempt.attemptId);
  const info = await ctx.use(lease).inspect();
  assert(info.clean && info.baseSha === base && info.head === ctx.output(verify));
  db.prepare("INSERT INTO publications VALUES (?, ?) ON CONFLICT DO NOTHING").run(cp.attempt.operationKey, info.head);
  assert.equal(db.prepare("SELECT head FROM publications WHERE operation=?").get(cp.attempt.operationKey)?.head, info.head);
  if (phase === "publish") process.exit(75);
  return info.head;
}, [verify]);

const durable: Durability = {
  workflowId: "factory", runKey: "fix", version: "1", store, replaySafe: [verify],
};
if (phase === "publish" && saved) {
  durable.recovery = Recovery.invalidate(verify, saved.revision);
}
const loops = [{ body: verify, repair, maxIterations: scenario === "no-repair" ? 1 : 2 }];
const start = () => session.start([plan, implement, verify, publish], { priority: 10, durable, loops });
const entered = Promise.withResolvers<void>();
const release = Promise.withResolvers<void>();
let scan;
if (!saved) {
  const snapshot = await session.workspace.privateCheckout(base);
  const first = task("scan", async ctx => {
    await agent(ctx, "scan", "scan", undefined, snapshot);
    entered.resolve();
    await release.promise;
    return ["scan-next"];
  });
  const next = expand("units", first, ids => ids.map(id =>
    task(id, ctx => agent(ctx, id, "scan", undefined, snapshot))));
  const run = await session.start([first, next], { priority: -1 });
  scan = run.result.then(outputs => {
    assert(outputs.output(next)["scan-next"]);
  }).finally(() => session.use(snapshot).release());
  await Promise.race([entered.promise, scan]);
}
try {
  const fix = await start();
  release.resolve();
  const [outputs] = await Promise.all([fix.result, scan]);
  console.log(outputs.output(publish));
} catch (error) {
  if (error instanceof UncertainAttempt && error.attempt.task === "publish") {
    const row = db.prepare("SELECT head FROM publications WHERE operation=?").get(error.attempt.operationKey);
    assert(row && row.head === lease.head);
    durable.recovery = Recovery.complete(error, row.head);
    const restored = await (await start()).result;
    assert.equal(restored.output(plan).details, "x".repeat(100000));
    console.log(restored.output(publish));
  } else if (error instanceof Error && (error.message === "verification exhausted" ||
      (error.cause instanceof RuntimeError && error.cause.problem.code === "LAUNCH_REJECTED") ||
      (error.cause instanceof Error && error.cause.message === "Budget exhausted"))) {
    console.log(error.message);
    process.exitCode = 2;
  } else throw error;
} finally {
  const free = task("free", () => true);
  assert.equal((await (await session.start([free])).result).output(free), true);
  await session.use(lease).release();
  db.close();
}
