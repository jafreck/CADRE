import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { AgentError, expand, Session, task, RuntimeError,
  type Agent, type Attempt, type Context, type Execution } from "@cadre-dev/sdk";

const [, , root, base, scenario, phase] = process.argv;
if (!root || !base || !scenario || !phase) throw new Error("Run make factory");
const db = new DatabaseSync(resolve(root, "ledger.db"));
const reopened = db.prepare("SELECT 1 FROM openings LIMIT 1").get();
const saved = db.prepare("SELECT result FROM work WHERE name='plan' AND result IS NOT NULL").get();
const pending = db.prepare("SELECT * FROM pending").get();
if (pending && !pending.tree) throw new Error(`Factory ${pending.name} requires reconciliation (${pending.state})`);
const checked = Number(db.prepare("SELECT count(*) AS n FROM checks").get()!.n);
const verified = db.prepare("SELECT * FROM verified").get();
const attemptId = (event: Attempt) => `${phase}:${event.invocation}`;
const tracked = new Set(["plan", "implement", "verify", "repair", "publish"]);
const repository = resolve(root, "repo");
const recording = scenario === "recorded" && !saved;
const policy = { root: resolve(root, "branches"), writable: true, tool: resolve("tests/fixtures/acp_peer.py"),
  commandDirectory: resolve(root, "commands", phase),
  transcriptDirectory: recording ? resolve(root, "logs") : null };
await using session = await Session.open({
  runtime: process.env.CADRE_RUNTIME, policy, repository,
  onBeforeAttempt(event) {
    if (tracked.has(event.callback)) {
      db.prepare("INSERT INTO work(attempt, name) VALUES (?, ?)").run(attemptId(event), event.callback);
      if (phase === `${event.callback}-start`) process.exit(75);
    }
  },
  onAttemptCompleted(event) {
    if (tracked.has(event.callback)) {
      record(attemptId(event), event.callback === "repair" ? lastHead() : event.output);
      if (phase === "verified" && event.callback === "verify") process.exit(75);
    }
  },
});

function git(...args: string[]) {
  return execFileSync("/usr/bin/git", ["--no-replace-objects", ...args], {
    cwd: repository, encoding: "utf8", env: { PATH: "/usr/bin:/bin", GIT_CONFIG_NOSYSTEM: "1" },
  }).trimEnd();
}

function lastHead() {
  return String(db.prepare("SELECT head FROM commits ORDER BY rowid DESC LIMIT 1").get()?.head ?? base);
}

function record(attempt: string, result: unknown) {
  const row = db.prepare("UPDATE work SET result=? WHERE attempt=? AND result IS NULL").run(JSON.stringify(result), attempt);
  assert.equal(row.changes, 1);
}

function message(name: string, attempt: string) {
  return `Factory ${name} ${attempt} fix/${name}`;
}

function expectedHead() {
  if (!pending) return lastHead();
  const head = git("rev-parse", "refs/heads/fix");
  if (git("show", "-s", "--format=%P%n%B", head) !== `${pending.parent}\n${message(String(pending.name), String(pending.attempt))}` ||
      git("diff-tree", "--no-commit-id", "--name-only", "-r", head) !== "value" ||
      git("rev-parse", `${head}^{tree}`) !== pending.tree) {
    throw new Error("Unrecognized Factory commit");
  }
  const row = db.prepare("SELECT head FROM commits WHERE attempt=?").get(pending.attempt!);
  if (row && row.head !== head) throw new Error("Conflicting Factory receipt");
  return head;
}

function receipt(name: string, attempt: string, head: string) {
  db.prepare("INSERT INTO commits VALUES (?, ?, ?, ?) ON CONFLICT(attempt) DO NOTHING")
    .run(name, head, attempt, `fix/${name}`);
  const row = db.prepare("SELECT * FROM commits WHERE attempt=?").get(attempt);
  if (!row || row.head !== head || row.name !== name || row.operation !== `fix/${name}`) {
    throw new Error("Conflicting Factory receipt");
  }
}

const lease = await session.workspace.checkout("fix", { base: "main",
  baseSha: base, expectedHead: reopened ? expectedHead() : null });
assert(lease.clean);
if (pending) {
  receipt(String(pending.name), String(pending.attempt), lease.head);
  record(String(pending.attempt), lease.head);
}
if (verified) {
  assert.equal(verified.head, lease.head);
  if (verified.result == null) record(String(verified.attempt), lease.head);
  else assert.equal(verified.result, JSON.stringify(lease.head));
}
const { proof } = await session.use(lease).verify();
assert(proof?.networkDenied && proof.protectedWriteDenied && proof.workspaceWritable);
db.prepare("INSERT INTO openings VALUES (?, ?, ?)").run(phase, lease.head, JSON.stringify(proof));

async function agent(ctx: Context, name: string, mode: string, options: Agent = { prompt: name }, checkout = lease) {
  const attempt = attemptId(ctx.attempt);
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
  if (phase === `${name}-unsettled`) process.exit(75);
  settle(result);
  if (phase === `${name}-settled`) process.exit(75);
  assert.equal(result.report.agent?.stopReason, "end_turn");
  return result;
}

async function edit(ctx: Context, name: string, mode: string) {
  const attempt = attemptId(ctx.attempt);
  const head = lastHead();
  await agent(ctx, name, mode);
  const workspace = ctx.use(lease);
  const { stagedTree } = await workspace.stage(head);
  assert(stagedTree);
  assert.equal(db.prepare("UPDATE work SET parent=?, tree=? WHERE attempt=?")
    .run(head, stagedTree, attempt).changes, 1);
  const commit = await workspace.commit(message(name, attempt), head, stagedTree);
  assert(commit.clean);
  if (phase === name && scenario === "missing-receipt") process.exit(75);
  receipt(name, attempt, commit.head);
  if (phase === name) process.exit(75);
  return commit.head;
}

const workPlan: Record<string, unknown> = JSON.parse(readFileSync("tests/fixtures/work-plan.json", "utf8"));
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
const entered = Promise.withResolvers<void>();
const release = Promise.withResolvers<void>();

async function discover(revision: string) {
  if (saved) return decodePlan(JSON.parse(String(saved.result)));
  if (reopened) return (await (await session.start([plan])).result).output(plan);
  const checkout = await session.workspace.privateCheckout(revision);
  const first = task("scan", async ctx => {
    await agent(ctx, "scan", "scan", undefined, checkout);
    entered.resolve();
    await release.promise;
    return ["scan-next"];
  });
  const next = expand("units", first, ids => ids.map(id =>
    task(id, ctx => agent(ctx, id, "scan", undefined, checkout))));
  const run = await session.start([first, next], { priority: -1 });
  const scan = run.result.then(outputs => {
    assert(outputs.output(next)["scan-next"]);
  }).finally(() => session.use(checkout).release());
  await Promise.race([entered.promise, scan]);
  const planning = await session.start([plan], { priority: 10 });
  release.resolve();
  const [outputs] = await Promise.all([planning.result, scan]);
  return outputs.output(plan);
}

const work = await discover(base);
const implement = task("implement", ctx => edit(ctx, "implement", work.edit));
const remaining = lastHead() === base ? [implement] : [];
const verify = task("verify", async ctx => {
  const workspace = ctx.use(lease);
  const info = await workspace.diff();
  assert(info.clean && info.head === lastHead());
  if (phase === "interrupt") process.exit(75);
  const iteration = checked + ctx.attempt.iteration;
  const command = (side: string) => ({ program: "/usr/bin/python3", args: ["-I", "check.py", side], log: `${side}-${iteration}` });
  const allowed = info.changedPaths?.length === 1 && info.changedPaths[0] === "value";
  const checks = await workspace.check([command("left"), command("right")], {
    policies: [{ name: "diff-guard", failure: allowed ? null : "unexpected change" }],
  });
  assert.equal(checks.revision, info.head);
  if (phase === "logs") process.exit(75);
  db.prepare("INSERT INTO checks VALUES (?, ?, ?, ?)").run(iteration, info.head, JSON.stringify(checks), attemptId(ctx.attempt));
  if (phase === "checked" && !checks.failures.length) process.exit(75);
  return info.head;
}, remaining, { outputSchema: { type: "string" } });
const repair = { id: "repair", run(ctx: Context) {
  assert.equal(ctx.failures.length, 2);
  return edit(ctx, "repair", scenario === "exhausted" ? "bad-repair" : "repair");
} };
const publish = task("publish", async ctx => {
  db.prepare("INSERT INTO publication_calls VALUES ('fix/publish', ?)").run(attemptId(ctx.attempt));
  const info = await ctx.use(lease).inspect();
  assert(info.clean && info.baseSha === base && info.head === (verified?.head ?? ctx.output(verify)));
  db.prepare("INSERT INTO publications VALUES ('fix/publish', ?) ON CONFLICT DO NOTHING").run(info.head);
  assert.equal(db.prepare("SELECT head FROM publications WHERE operation='fix/publish'").get()?.head, info.head);
  if (phase === "publish") process.exit(75);
  return info.head;
}, verified ? [] : [verify]);

try {
  const prior = db.prepare("SELECT attempt, result FROM work WHERE name='publish' ORDER BY rowid DESC LIMIT 1").get();
  const published = db.prepare("SELECT head FROM publications WHERE operation='fix/publish'").get();
  if (published || prior?.result != null) {
    assert(prior && verified && published?.head === lease.head, "Unconfirmed Factory publication");
    if (prior.result == null) record(String(prior.attempt), lease.head);
    else assert.equal(prior.result, JSON.stringify(lease.head));
    console.log(lease.head);
  } else if (verified) {
    const fix = await session.start([publish], { priority: 10 });
    console.log((await fix.result).output(publish));
  } else {
    assert(!prior, "Unverified Factory publication");
    const maxIterations = (scenario === "no-repair" ? 1 : 2) - checked;
    if (maxIterations <= 0) throw new Error("verification exhausted");
    const tasks = [...remaining, verify, publish];
    const fix = await session.start(tasks, { priority: 10, loops: [{ body: verify, repair, maxIterations }] });
    console.log((await fix.result).output(publish));
  }
} catch (error) {
  if (error instanceof Error && (error.message === "verification exhausted" ||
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
