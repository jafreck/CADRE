import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { expand, Session, task, type Context } from "@cadre-dev/sdk";

const [, , root, action] = process.argv;
if (!root) throw new Error("Run tests/migration.py");
const repo = resolve(root, "repo");
const ref = "refs/heads/migration";
const roles: Record<"plan-unit" | "task" | "replan", { schema: Record<string, unknown>; valid: unknown }> =
  JSON.parse(readFileSync("tests/role-schemas.json", "utf8"));
const db = new DatabaseSync(resolve(root, "migration.db"));
const prior = Object.fromEntries(db.prepare("SELECT name, value FROM receipts").all()
  .map(row => [String(row.name), String(row.value)] as const));
const grants: string[] = [];

function record(name: string, value: string) {
  db.prepare("INSERT INTO receipts VALUES (?, ?)").run(name, value);
  return value;
}
function git(...args: string[]) {
  return execFileSync("/usr/bin/git", ["-C", repo, ...args], {
    encoding: "utf8", env: { PATH: "/usr/bin:/bin", GIT_CONFIG_NOSYSTEM: "1" },
  }).trim();
}
function advance(head: string, expected: string) {
  git("update-ref", ref, head, expected);
}

// The planner can select work, not shell commands or arbitrary target paths.
const edits: Record<string, [string, string]> = {
  header: ["left", "cp /inputs/attachment left"],
  "T-2": ["right", "echo draft > right"],
  "T-3": ["value", "tr ' ' '\\n' < /inputs/source > value"],
  "T-4": ["right", "wc -w < /inputs/source > right"],
  "T-5": ["right", 'echo "tokens:$(wc -l < value)" > right'],
};

function editFor(key: string) {
  const edit = Object.hasOwn(edits, key) ? edits[key] : undefined;
  assert(edit, `Unknown migration task ${key}`);
  return edit;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

await using session = await Session.open({ runtime: process.env.CADRE_RUNTIME, policy: {
  root: resolve(root, "branches"), writable: true, tool: resolve("tests/acp_peer.py"),
  inputs: { source: resolve(root, "source"), attachment: resolve(root, "attachment") },
}, repository: repo, lanes: { default: 2 } });
const undo = action === "undo";
const initial = !prior.reason;
let pin = prior.header ?? git("rev-parse", "main");
if (undo) {
  // Drop only the count merge. The tokenizer and header are still valid.
  assert(prior["T-3"] && prior.verified);
  pin = prior["T-3"];
  advance(pin, prior.verified);
  record("undo", pin);
} else if (!initial) {
  assert(prior["T-2"] === "drained" && prior.spent === "1");
}
assert.equal(git("rev-parse", ref), pin);
const headerDone = Promise.withResolvers<void>();
const draft = Promise.withResolvers<void>();
const replan = Promise.withResolvers<string>();

async function role(ctx: Context, name: keyof typeof roles, answer: unknown) {
  const lease = await session.workspace.privateCheckout(pin);
  try {
    const result = await ctx.use(lease).agent({ program: "/tool", args: ["role"], writable: false }, {
      prompt: JSON.stringify(answer), output: { mode: "json", schema: roles[name].schema, maxBytes: 8192 },
    });
    assert(isRecord(result.output));
    return result.output;
  } finally {
    await session.use(lease).release();
  }
}

const planner = task("plan", async ctx => {
  grants.push("plan");
  const plan = initial || undo
    ? await role(ctx, "plan-unit", undo ? { status: "pass", tasks: ["T-5"] } : roles["plan-unit"].valid)
    : await role(ctx, "replan", { status: "pass", planPatch: ["T-3", "T-4"] });
  const ids = plan.tasks ?? plan.planPatch;
  assert(plan.status === "pass" && Array.isArray(ids) && ids.every(key => typeof key === "string"));
  const paths = ids.filter(key => key !== "T-1").map(key => editFor(key)[0]);
  if (new Set(paths).size !== paths.length) throw new Error("overlapping writers");
  return ids;
}, [], { weight: 10 });

function worker(key: string) {
  return task(key, async ctx => {
    grants.push(key);
    if (key === "T-1") {
      // A schema-valid semantic failure is not an infrastructure retry.
      const reply = await role(ctx, "task", roles.task.valid);
      assert(reply.status === "failed" && typeof reply.replanReason === "string" && reply.replanReason);
      await Promise.all([headerDone.promise, draft.promise]);
      replan.resolve(reply.replanReason);
      return reply.replanReason;
    }

    const [path, script] = editFor(key);
    const lease = await session.workspace.privateCheckout(pin, true);
    const target = ctx.use(lease);
    let head: string;
    try {
      if (key === "header") {
        const probe = await target.exec({ program: "/usr/bin/cmp", args: ["-s", "left", "/inputs/attachment"],
          inputs: ["attachment"] });
        assert.equal(probe.report.exitCode, 1);
        record("spent", "1"); // One repair allowed; the receipt is unique.
      }
      const result = await target.exec({ program: "/usr/bin/sh", args: ["-ec", script],
        inputs: ["source", "attachment"] });
      assert.equal(result.report.exitCode, 0);
      if (key === "T-2") {
        draft.resolve();
        await once(ctx.signal, "abort");
        ctx.signal.throwIfAborted();
      }
      head = (await target.commit(key, pin)).head;
      const diff = await target.diff();
      assert(diff.clean);
      assert.deepEqual(diff.changedPaths, [path]);
    } finally {
      await session.use(lease).release();
      if (key === "T-2") record(key, "drained");
    }
    if (key === "header") advance(head, pin);
    record(key, head);
    if (key === "header") headerDone.resolve();
    return head;
  }, [], { weight: key === "header" ? 50 : 5 });
}

const units = initial ? [worker("header")] : [];
const children = expand("reader", planner, ids => ids.map(worker));
const merged = task("merge", ctx => {
  grants.push("merge");
  const candidates = ctx.output(children);
  let head = pin;
  for (const key of ctx.output(planner)) {
    let candidate = candidates[key]!;
    if (git("rev-parse", ref) !== pin) {
      // Refuse the stale fast-forward. Only merge our own disjoint edits.
      assert(git("rev-parse", ref) === head && head === candidates["T-3"]);
      record("stale", candidate);
      const tree = git("merge-tree", "--write-tree", head, candidate);
      candidate = git("commit-tree", tree, "-p", head, "-p", candidate, "-m", "Combine reader");
    }
    advance(candidate, head);
    head = candidate;
  }
  return head;
}, [planner, children, ...units]);
const verified = task("verify", async ctx => {
  grants.push("verify");
  const head = ctx.output(merged);
  const lease = await session.workspace.privateCheckout(head);
  try {
    const expected = undo ? "tokens:2" : "2";
    const script = 'cmp left /inputs/attachment; test "$(paste -sd " " value)" = "$(cat /inputs/source)"; ' +
      'test "$(wc -l < value)" = 2; test "$(cat right)" = "$1"';
    const report = await ctx.use(lease).check([{ program: "/usr/bin/sh", args: ["-ec", script, "check", expected],
      inputs: ["source", "attachment"] }]);
    assert(!report.failures.length && report.revision === head && git("rev-parse", ref) === head);
    return record(undo ? "reverified" : "verified", head);
  } finally {
    await session.use(lease).release();
  }
}, [merged], { weight: 100 });

const graph = [...units, planner, children, merged, verified];
await session.plan(graph);
const stop = new AbortController();
const run = await session.start(graph, { signal: stop.signal });
if (initial) {
  const reason = await Promise.race([replan.promise, run.result]);
  assert(typeof reason === "string");
  stop.abort();
  await assert.rejects(run.result, { name: "AbortError" });
  record("reason", reason);
} else {
  await run.result;
}
db.close();
console.log(JSON.stringify(grants));
