import assert from "node:assert/strict";
import { once } from "node:events";
import { resolve } from "node:path";
import { Session, task } from "./src/cadre.ts";

const [, , root, base] = process.argv;
if (!root || !base) throw new Error("Run make native-check");
const runtime = resolve("target/debug/cadre-runtime");
const policy = { root: resolve(root, "branches"), writable: true,
  inputs: { source: resolve(root, "input") }, toolchains: { build: resolve(root, "toolchain") } };
await using session = await Session.open({ runtime, policy, repository: resolve(root, "repo"), lanes: { default: 3 } });
const branches = await Promise.all([1, 2, 3].map(n =>
  session.workspace.checkout(`cadre/issue-${n}`, { base: "main", baseSha: base })));
const edits = branches.map((lease, i) => task(`edit-${i}`, async ctx => {
  const checkout = ctx.use(lease);
  const result = await checkout.exec({ program: "/usr/bin/sh", args: ["-c", `echo ${i} > value`] });
  assert.equal(result.report.exitCode, 0);
  return (await checkout.commit("edit", base)).head;
}));
const outcome = await (await session.start(edits)).result;
assert.equal(new Set(edits.map(t => outcome.output(t))).size, 3);
await Promise.all(branches.map(b => session.use(b).release()));
await assert.rejects(session.use(branches[0]!).inspect());

const leases = await Promise.all([true, true, false].map(write => session.workspace.privateCheckout(base, write)));
const [left, right, reader] = leases.map(w => session.use(w));
assert(left && right && reader);
const build = task("build", async ctx => {
  const report = await ctx.use(leases[2]!).check([{
    program: "/usr/bin/sh", args: ["-ec", "compile -I /inputs/source && test -s artifact"],
    scratch: true, inputs: ["source"], toolchains: ["build"],
  }], { policies: [{ name: "lint", failure: "advisory only" }], advisory: [1] });
  assert.equal(report.revision, base);
  assert.deepEqual(report.failures, []);
  assert.equal(report.advisories?.[0]?.policy, "lint");
});
const guard = task("guard", async ctx => {
  const report = await ctx.use(leases[2]!).check([], { policies: [{ name: "diff" }] });
  assert.deepEqual(report.failures, []);
  assert.equal(report.revision, base);
});
await (await session.start([build, guard])).result;
assert.equal((await reader.exec({ program: "/usr/bin/test", args: ["!", "-e", "artifact"] })).report.exitCode, 0);
const edit = { program: "/usr/bin/sh", args: ["-c", "echo changed > value"] };
assert.equal((await left.exec(edit)).report.exitCode, 0);
assert.notEqual((await reader.exec(edit)).report.exitCode, 0);
assert.equal((await right.exec({ program: "/usr/bin/cat", args: ["value"] })).stdout.toString(), "initial");
const candidate = await left.commit("candidate", base);
await left.publish("candidate", base);
await assert.rejects(right.publish("candidate", base));
await left.release();
await right.release();
assert.equal((await reader.inspect()).head, base);
const stop = new AbortController();
let released = false;
const cleanup = session.runSlot(async ctx => {
  const aborted = once(ctx.signal, "abort");
  stop.abort();
  await aborted;
  await ctx.use(leases[2]!).release();
  released = true;
}, { signal: stop.signal });
await assert.rejects(cleanup, { name: "AbortError" });
assert(released);
await assert.rejects(reader.inspect());
console.log(candidate.head);
