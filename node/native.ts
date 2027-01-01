import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { Session, task, type Update } from "./src/cadre.ts";

const root = await mkdtemp(`${tmpdir()}/cadre-`);
try {
  await using session = await Session.open(resolve("target/debug/cadre-runtime"), {
    root, writable: true, tool: resolve("tests/acp_peer.py"),
  });
  const { proof } = await session.verify();
  assert(proof?.networkDenied && proof.protectedWriteDenied && proof.workspaceWritable);
  const command = await session.exec({ program: "/usr/bin/python3",
    args: ["-I", "-c", "import os; os.write(1,b'x'*100000); os.write(2,b'\\0'*100000)"] });
  assert(command.report.stdoutTruncated && command.report.stderrTruncated);
  assert.deepEqual(command.stdout, Buffer.alloc(65536, "x"));
  assert.deepEqual(command.stderr, Buffer.alloc(65536));
  await assert.rejects(session.exec({ program: "/usr/bin/true", network: true }), /EXECUTION_FAILED/);
  const events: string[] = [];
  function observe(event: Update) {
    if (event.type === "message") events.push(event.text);
    if (event.type === "usage") events.push(String(event.usage.inputTokens));
  }
  const prompt = { prompt: "test" };
  const launch = (mode: string) => ({ program: "/tool", args: [mode] });
  const direct = await session.agent(launch("deltas"), prompt, { onUpdate: observe });
  assert.equal(direct.report.agent?.usage.inputTokens, 150);
  assert.equal(direct.invocation, null);
  const work = task("work", async ctx => {
    const result = await ctx.agent(launch("totals"), prompt, observe);
    assert(result.invocation);
    return result.report.agent?.usage.inputTokens;
  });
  const run = await session.start([work]);
  assert.equal((await run.result).output(work), 150);
  assert.deepEqual(events, ["begin", "100", "150", "end", "begin", "100", "150", "end"]);
  console.log(events.join(" "));

  const stop = new AbortController();
  const entered = Promise.withResolvers<void>();
  const active = await session.start([task("stalled", ctx =>
    ctx.agent(launch("flood"), prompt, () => entered.resolve()))], { signal: stop.signal });
  await entered.promise;
  const next = task("next", ctx => ctx.exec({ program: "/usr/bin/flock", args: ["-n", "alive", "/usr/bin/true"] }));
  const waiter = await session.start([next]);
  stop.abort();
  await assert.rejects(active.result, { name: "AbortError" });
  assert.equal((await waiter.result).output(next).report.exitCode, 0);
  console.log("cancelled reaped next");
  const quota = { ...prompt, quotaKey: "shared" };
  const limited = await session.agent(launch("limit"), quota);
  assert.equal(limited.report.agent?.retryAfterMs, 1500);
  const cancel = new AbortController();
  const queued = await session.agent(launch("deltas"), quota, { signal: cancel.signal });
  assert.equal(queued.report.status, "completed");
  const again = await session.agent(launch("limit"), quota);
  assert.equal(again.report.agent?.errorCode, "RATE_LIMITED");
  const waiting = session.agent(launch("deltas"), quota, { signal: cancel.signal });
  cancel.abort();
  const result = await waiting;
  assert.equal(result.report.status, "cancelled");
  assert.equal(result.report.agent?.launched, false);
} finally {
  await rm(root, { recursive: true });
}
