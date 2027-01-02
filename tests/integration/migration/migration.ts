import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { once } from "node:events";
import { readFileSync, writeSync } from "node:fs";
import { resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { expand, Session, task, type Context, type Task } from "@cadre-dev/sdk";

const [, , root, action, interrupt] = process.argv;
if (!root) throw new Error("Run make migration");
const directory = resolve(root);
const repo = resolve(root, "repo");
const ref = "refs/heads/migration";
type Role = "plan-unit" | "task" | "replan";
const roles: Record<Role, { schema: Record<string, unknown> }> & {
  task: { edits: Record<string, [string, string]>; verify: string[] };
} = JSON.parse(readFileSync("tests/fixtures/role-schemas.json", "utf8"));
const db = new DatabaseSync(resolve(root, "migration.db"));
const prior = Object.fromEntries(db.prepare("SELECT name, value FROM receipts").all()
  .map(row => [String(row.name), String(row.value)] as const));
const grants: string[] = [];

function record(name: string, value: string) {
  db.prepare("INSERT INTO receipts VALUES (?, ?)").run(name, value);
}
function git(...args: string[]) {
  return execFileSync("/usr/bin/git", ["-C", repo, ...args], {
    encoding: "utf8", env: { PATH: "/usr/bin:/bin", GIT_CONFIG_NOSYSTEM: "1" },
  }).trim();
}

const initial = !prior.reason;
const undo = action === "undo" || !!prior.undo;
const expected = undo ? prior.integrated : prior.base;
const verified = undo ? "reverified" : "verified";
const integrated = undo ? "reintegrated" : "integrated";
assert(expected && (!undo || expected === prior.verified));

// Only trusted fixture data supplies scripts and ownership, never an agent response.
function edit(key: string) {
  assert(Object.hasOwn(roles.task.edits, key), `Unknown migration task ${key}`);
  return roles.task.edits[key]!;
}

function validate(ids: unknown): string[] {
  assert(Array.isArray(ids) && ids.every(key => typeof key === "string"));
  const paths = ids.filter(key => key !== "T-1").map(key => edit(key)[0]);
  if (new Set(paths).size !== paths.length) throw new Error("overlapping writers");
  // Both rendezvous partners are mandatory and only run in the initial graph.
  const supported = initial ? [["T-1", "T-2"]] : undo ? [["T-5"]] : [["T-3", "T-4"], ["T-3", "T-6"]];
  assert(supported.some(plan => plan.length === ids.length && plan.every((id, i) => ids[i] === id)),
    "unsupported migration plan");
  return ids;
}

async function migrate(pin: string) {
  await using session = await Session.open({
    runtime: process.env.CADRE_RUNTIME, repository: repo, lanes: { default: 2 },
    policy: {
      root: resolve(directory, "branches"), writable: true, tool: resolve("tests/fixtures/acp_peer.py"),
      inputs: { source: resolve(directory, "source"), attachment: resolve(directory, "attachment") },
    },
  });
  const answers: { initial: unknown; failure: unknown; patches: Record<string, unknown>; undo: unknown } =
    JSON.parse(readFileSync(resolve(directory, "answers.json"), "utf8"));
  const headerDone = Promise.withResolvers<void>();
  if (prior.header) headerDone.resolve();
  const draft = Promise.withResolvers<void>();
  const replan = Promise.withResolvers<string>();
  let drained = false;

  async function role(ctx: Context, name: Role, answer: unknown) {
    const lease = await ctx.workspace.privateCheckout(pin);
    try {
      const result = await ctx.use(lease).agent({ program: "/tool", args: ["role"], writable: false }, {
        prompt: JSON.stringify(answer), output: { mode: "json", schema: roles[name].schema, maxBytes: 8192 },
      });
      assert(result.output && typeof result.output === "object");
      return result.output as Record<string, unknown>;
    } finally {
      await ctx.use(lease).release();
    }
  }

  const planner = task("plan", async ctx => {
    grants.push("plan");
    if (initial || undo) {
      const plan = await role(ctx, "plan-unit", undo ? answers.undo : answers.initial);
      assert.equal(plan.status, "pass");
      return validate(plan.tasks);
    }
    if (prior.patch) return validate(JSON.parse(prior.patch));
    // The controlled peer echoes the response selected by the recorded failure.
    assert(Object.hasOwn(answers.patches, prior.reason!));
    const plan = await role(ctx, "replan", answers.patches[prior.reason!]);
    assert.equal(plan.status, "pass");
    const ids = validate(plan.planPatch);
    record("patch", JSON.stringify(ids));
    return ids;
  }, [], { weight: 10 });

  function worker(key: string, tokenizer?: Task<string>) {
    return task(key, async ctx => {
      grants.push(key);
      if (key === "T-1") {
        const reply = await role(ctx, "task", answers.failure);
        assert(reply.status === "failed" && typeof reply.replanReason === "string" && reply.replanReason);
        ctx.signal.throwIfAborted();
        await Promise.race([Promise.all([headerDone.promise, draft.promise]), once(ctx.signal, "abort")]);
        ctx.signal.throwIfAborted();
        replan.resolve(reply.replanReason);
        return reply.replanReason;
      }

      const [path, script] = edit(key);
      const base = key === "T-6" ? (tokenizer ? ctx.output(tokenizer) : prior["T-3"]!) : pin;
      const lease = await ctx.workspace.privateCheckout(base, true);
      const target = ctx.use(lease);
      let head: string;
      try {
        if (key === "header") {
          const probe = await target.exec({ program: "/usr/bin/cmp", args: ["-s", "left", "/inputs/attachment"],
            inputs: ["attachment"] });
          assert.equal(probe.report.exitCode, 1);
          record("spent", "1"); // Never replenish the unique repair allowance on restart.
        }
        const result = await target.exec({ program: "/usr/bin/sh", args: ["-ec", script],
          inputs: ["source", "attachment"] });
        assert.equal(result.report.exitCode, 0);
        if (key === "T-2") {
          draft.resolve();
          ctx.signal.throwIfAborted();
          await once(ctx.signal, "abort");
          ctx.signal.throwIfAborted();
        }
        head = (await target.commit(key, base)).head;
        const diff = await target.diff();
        assert(diff.clean);
        assert.deepEqual(diff.changedPaths, [path]);
      } finally {
        await target.release();
        if (key === "T-2") drained = true;
      }
      record(key, head);
      if (key === "header") headerDone.resolve();
      return head;
    }, tokenizer ? [tokenizer] : [], { weight: key === "header" ? 50 : 5 });
  }

  const units = initial && !prior.header ? [worker("header")] : [];
  const children = expand("reader", planner, ids => {
    const tasks = new Map<string, Task<string>>();
    for (const key of ids) {
      if (!prior[key]) tasks.set(key, worker(key, key === "T-6" ? tasks.get("T-3") : undefined));
    }
    return [...tasks.values()];
  });
  const merged = task("merge", ctx => {
    grants.push("merge");
    const candidates = { ...prior, ...ctx.output(children) };
    let head = pin;
    for (const key of ctx.output(planner)) {
      const candidate = candidates[key]!;
      const parent = git("rev-parse", `${candidate}^`);
      if (parent === head) {
        head = candidate;
      } else {
        // Refuse a stale fast-forward; reconcile only our own disjoint siblings.
        assert(parent === pin && head === candidates["T-3"] && key === "T-4");
        if (prior.stale) assert.equal(prior.stale, candidate);
        else record("stale", candidate);
        const tree = git("merge-tree", "--write-tree", head, candidate);
        head = git("commit-tree", tree, "-p", head, "-p", candidate, "-m", "Combine reader");
      }
    }
    return head;
  }, [planner, children, ...units]);
  const verify = task("verify", async ctx => {
    grants.push("verify");
    const head = ctx.output(merged);
    const lease = await ctx.workspace.privateCheckout(head);
    try {
      const report = await ctx.use(lease).check([{ program: "/usr/bin/sh",
        args: ["-ec", roles.task.verify.join("\n"), "check", undo ? "tokens:" : ""],
        inputs: ["source", "attachment"] }]);
      assert(!report.failures.length && report.revision === head, "candidate verification failed");
      return head;
    } finally {
      await ctx.use(lease).release();
    }
  }, [merged], { weight: 100 });

  const graph = [...units, planner, children, merged, verify];
  await session.plan(graph);
  const stop = new AbortController();
  const run = await session.start(graph, { signal: stop.signal });
  if (!initial) return (await run.result).output(verify);
  const reason = await Promise.race([replan.promise, run.result]);
  assert(typeof reason === "string");
  stop.abort();
  await assert.rejects(run.result, { name: "AbortError" });
  assert(drained);
  db.exec("BEGIN");
  record("T-2", "drained");
  record("reason", reason);
  db.exec("COMMIT");
}

async function prepare(): Promise<string | undefined> {
  if (prior[verified]) return prior[verified];
  assert.equal(git("rev-parse", ref), expected, "stale integration ref");
  assert(!prior.spent || prior.header, "unsettled header repair");
  if (!initial) assert(prior.header && prior["T-2"] === "drained" && prior.spent === "1");
  // Selective undo changes the private base, never the public ref.
  const pin = undo ? prior["T-3"] : prior.header ?? expected;
  assert(pin);
  if (undo && !prior.undo) record("undo", pin);
  const head = await migrate(pin);
  if (head) {
    git("update-ref", `refs/migration/${verified}`, head);
    record(verified, head);
  }
  return head;
}
const head = await prepare().finally(() => writeSync(1, JSON.stringify(grants) + "\n"));
if (head) {
  // The verified receipt is also the durable CAS intent. Never replay a completed CAS.
  if (interrupt === "before-cas") process.exit(75);
  const current = git("rev-parse", ref);
  if (current !== head) {
    assert(!prior[integrated] && current === expected, "stale integration ref");
    git("update-ref", ref, head, expected);
  }
  if (interrupt === "after-cas") process.exit(75);
  if (!prior[integrated]) record(integrated, head);
}
db.close();
