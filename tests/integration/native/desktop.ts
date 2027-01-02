import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { Session, task, type Policy } from "@cadre-dev/sdk";

const { policy, repository, base }: { policy: Policy; repository: string; base: string } =
  JSON.parse(readFileSync(0, "utf8"));
await using session = await Session.open({ runtime: process.env.CADRE_RUNTIME, policy, repository });
const lease = await session.workspace.privateCheckout(base, true);
const checkout = session.use(lease);
const { proof } = await checkout.verify();
assert(proof?.networkDenied && proof.protectedWriteDenied && proof.workspaceWritable);
const edit = task("edit", async ctx => {
  const current = ctx.use(lease);
  const agent = await current.agent({ program: "/tool", args: ["agent"] }, {
    prompt: "run", transcript: "node", output: { mode: "text", maxBytes: 100 },
  });
  assert.equal(agent.output, "complete");
  assert.equal(agent.report.agent?.usage.totalTokens, 7);
  const result = await current.exec({ program: "/tool", args: ["edit"], log: "node" });
  assert.equal(result.report.status, "completed");
  assert.equal(result.report.log?.complete, true);
  return (await current.commit("node", base)).head;
});
const outcome = await (await session.start([edit])).result;
assert.notEqual(outcome.output(edit), base);
assert.deepEqual((await checkout.diff()).changedPaths, ["value"]);
await checkout.release();
