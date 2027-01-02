import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { Session, task, type Update, type Verification } from "./src/cadre.ts";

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
  let child: Promise<Verification> | undefined;
  const unfinished = await session.start([task("unfinished", ctx => {
    child = ctx.check([{ program: "/usr/bin/sleep", args: ["20"] }]);
    return "too early";
  })]);
  await assert.rejects(unfinished.result, /unfinished runtime operations/);
  assert.deepEqual((await child)?.failures, [{ index: 0, reason: "Cancelled" }]);
  const again = task("again", () => 2);
  assert.equal((await (await session.start([again])).result).output(again), 2);
  console.log("unfinished failed; session reusable");

  const quota = { ...prompt, quotaKey: "shared" };
  const limited = await session.agent(launch("long-limit"), quota);
  assert.equal(limited.report.agent?.retryAfterMs, 60000);
  const launches = async () => (await readFile(resolve(root, "log"), "utf8")).split("launch\n").length - 1;
  const before = await launches();
  const cancel = new AbortController();
  const waiting = Array.from({ length: 4 }, () => session.agent(launch("deltas"), quota, { signal: cancel.signal }));
  const independent = task("independent", ctx => ctx.agent(launch("deltas"), { ...quota, quotaKey: "other" }));
  const admitted = await session.start([independent]);
  const other = (await admitted.result).output(independent);
  assert.equal(other.report.agent?.usage.inputTokens, 150);
  cancel.abort();
  for (const result of await Promise.all(waiting)) {
    assert.equal(result.report.status, "cancelled");
    assert.equal(result.report.agent?.launched, false);
  }
  assert.equal(await launches(), before + 1);
  console.log("four waiting; other launched; zero waiting launches");

  let repaired = false;
  const verify = task("verify", async ctx => {
    const pass = { program: "/usr/bin/true" }, fail = { program: "/usr/bin/false" };
    await ctx.check(repaired ? [pass] : [fail, pass, fail]);
    return new Map([["iteration", ctx.iteration]]);
  });
  const repair = task("repair", ctx => {
    assert.deepEqual(ctx.failures.map(f => f.index), [0, 2]);
    repaired = true;
  });
  const loop = await session.start([verify], { loops: [{ body: verify, repair, maxIterations: 2 }] });
  assert.equal((await loop.result).output(verify).get("iteration"), 2);
  console.log("three checks; repair; one check; native output");
} finally {
  await rm(root, { recursive: true });
}
