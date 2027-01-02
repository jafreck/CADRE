import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { existsSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";
import { AgentError, Session, agentTask, commandTask, task, VerificationError, type Agent, type Context, type Verification } from "@cadre-dev/sdk";

const root = await mkdtemp(`${tmpdir()}/cadre-`);
const logs = await mkdtemp(`${tmpdir()}/cadre-logs-`);
const commands = await mkdtemp(`${tmpdir()}/cadre-commands-`);
const oracle = await readFile("tests/fixtures/oracle.py", "utf8");
const compare = (mode: string) => ({ program: "/usr/bin/python3", args: ["-I", "-c", oracle, mode] });
try {
  await using session = await Session.open({ runtime: process.env.CADRE_RUNTIME, policy: {
    root, writable: true, tool: resolve("tests/fixtures/acp_peer.py"), transcriptDirectory: logs, maxResultBytes: 9 * 1024 ** 2,
    commandDirectory: commands, services: { oracle: compare("serve") },
  } });
  const { proof } = await session.verify();
  assert(proof?.networkDenied && proof.protectedWriteDenied && proof.workspaceWritable);
  const command = await session.exec({ program: "/usr/bin/python3",
    args: ["-I", "-c", "import os; os.write(1,b'x'*100000); os.write(2,b'\\0'*100000)"] });
  assert(command.report.stdoutTruncated && command.report.stderrTruncated);
  assert.deepEqual(command.stdout, Buffer.alloc(65536, "x"));
  assert.deepEqual(command.stderr, Buffer.alloc(65536));
  const checkOracle = task("oracle", async ctx => {
    const report = await ctx.check([{ ...compare("verify"), scratch: true, services: ["oracle"], log: "comparison" }]);
    assert.deepEqual(report.failures, [{ index: 0, reason: "exit 7", log: { id: "comparison", complete: true } }]);
    const broken = await ctx.exec({ ...compare("fail"), scratch: true, services: ["oracle"], timeoutMs: 5000 });
    assert.equal(broken.report.serviceError, "SERVICE_EXITED");
  });
  await (await session.start([checkOracle])).result;
  const tail = await session.exec({ program: "/usr/bin/tail", args: ["-c", "14", "/evidence/comparison/stdout"],
    evidence: ["comparison"], writable: false });
  assert.equal(tail.stdout.toString(), "REFERENCE_END\n");
  console.log("oracle offline; tail preserved; service failure detected");
  const lost = task("lost-log", async ctx => {
    const partial = resolve(commands, "lost.partial/stdout");
    const recording = ctx.check([
      { program: "/usr/bin/sh", args: ["-c", "while [ ! -f removed ]; do sleep .01; done; exit 7"], log: "lost" },
      { program: "/usr/bin/true" },
    ]);
    while (!existsSync(partial)) assert.equal(await Promise.race([recording, delay(5)]), undefined);
    await rm(partial);
    await writeFile(resolve(root, "removed"), "");
    return recording;
  });
  await assert.rejects((await session.start([lost])).result, error => {
    assert(error instanceof Error && error.cause instanceof VerificationError);
    assert.equal(error.message, "RECORDING_FAILED");
    assert.equal(error.cause.message, error.message);
    assert.deepEqual(error.cause.verification.commands.map(c => c.exitCode), [7, 0]);
    assert.deepEqual(error.cause.verification.commands[0]?.log, { id: "lost", complete: false });
    return true;
  });
  await assert.rejects(session.exec({ program: "/usr/bin/true", network: true }), /EXECUTION_FAILED/);
  const prompt = { prompt: "test" };
  const text: Agent = { ...prompt, output: { mode: "text", maxBytes: 8 } };
  const launch = (mode: string) => ({ program: "/tool", args: [mode] });
  const large = await session.agent(launch("large-text"), {
    ...prompt, output: { mode: "text", maxBytes: 8 * 1024 ** 2 + 1 },
  });
  assert(large.output === "x".repeat(8 * 1024 ** 2) + "!");
  const direct = await session.agent(launch("deltas"), text);
  assert.equal(direct.output, "beginend");
  assert.equal(direct.report.agent?.usage.inputTokens, 150);
  assert.equal(direct.invocation, null);
  const work = agentTask("work", launch("totals"), { ...text, transcript: "totals" });
  const nonzero = commandTask("nonzero", { program: "/usr/bin/false", log: "nonzero" }, [work]);
  const outputs = await (await session.start([work, nonzero])).result;
  const result = outputs.output(work);
  assert.equal(result.output, direct.output);
  assert(result.report.agent?.transcript?.complete && result.invocation);
  assert.equal(result.report.agent.usage.inputTokens, 150);
  const failed = outputs.output(nonzero);
  assert(failed.invocation && failed.report.log?.complete);
  assert.equal(failed.report.exitCode, 1);
  const invalid = agentTask("invalid", launch("invalid"), { ...prompt,
    output: { mode: "json", maxBytes: 1024, schema: { type: "object", properties: { edit: { type: "string" } } } },
  });
  let consumed = false;
  const blocked = await session.start([invalid, task("consumer", () => { consumed = true; }, [invalid])]);
  await assert.rejects(blocked.result, e => e instanceof Error && e.cause instanceof AgentError &&
    e.cause.execution.report.agent?.errorCode === "INVALID_RESULT");
  assert(!consumed);
  console.log("beginend 150; recorded 150; invalid blocked");

  const roles: Record<string, { schema?: Record<string, unknown>; schemaFrom?: string; valid: unknown; invalid: unknown }> =
    JSON.parse(await readFile("tests/fixtures/role-schemas.json", "utf8"));
  for (const [name, { schemaFrom, valid, invalid }] of Object.entries(roles)) {
    const source = roles[schemaFrom ?? name]?.schema;
    assert(source);
    const schema = { ...source };
    Object.defineProperty(schema, "~standard", { value: { validate: () => assert.fail("host validation") } });
    const output = { mode: "json" as const, schema, maxBytes: 8192 };
    const role = await session.agent(launch("role"), { prompt: JSON.stringify(valid), output });
    assert.deepEqual(role.output, valid);
    await assert.rejects(session.agent(launch("role"), { prompt: JSON.stringify(invalid), output }),
      e => e instanceof AgentError && e.execution.report.agent?.errorCode === "INVALID_RESULT");
  }
  const receipts = new Map<number, string>();
  const correct = task("correct", async ctx => {
    const correction = ctx.attempt.retry?.code === "INVALID_RESULT";
    const input = { prompt: correction ? "42" : "false", transcript: `attempt-${receipts.size}`,
      output: { mode: "json" as const, maxBytes: 1024, schema: { type: "integer" } } };
    const result = await ctx.agent(launch(ctx.attempt.retry ? "role" : "brief-limit"), input).catch(error => {
      assert(error instanceof AgentError && error.execution.report.agent?.launched);
      receipts.set(error.execution.invocation!, error.message);
      throw error;
    });
    assert(ctx.attempt.retry?.corrections === 1 && ctx.attempt.retry.infrastructure === 1);
    receipts.set(result.invocation!, result.report.status);
    return result.output;
  }, [], { retry: { infrastructure: 1, corrections: 1, delayMs: 5 } });
  const recovered = await session.start([correct]);
  assert.equal((await recovered.result).output(correct), 42);
  assert.deepEqual([...receipts.values()], ["RATE_LIMITED", "INVALID_RESULT", "completed"]);
  for (let i = 0; i < 3; i++) assert(existsSync(resolve(logs, `attempt-${i}.transcript`)));
  console.log(`roles=${Object.keys(roles).length} ${[...receipts.values()].join(" -> ")}`);

  const retryStop = new AbortController();
  const retryStarted = Promise.withResolvers<void>();
  let attempts = 0;
  const cooling = task("backoff", async ctx => {
    attempts++;
    retryStarted.resolve();
    return ctx.agent(launch("long-limit"), prompt);
  }, [], { retry: { infrastructure: 1, corrections: 0, delayMs: 5 } });
  const backingOff = await session.start([cooling], { signal: retryStop.signal });
  const stopped = assert.rejects(backingOff.result, { name: "AbortError" });
  await retryStarted.promise;
  await session.runSlot(() => retryStop.abort());
  await stopped;
  assert.equal(attempts, 1);

  const stop = new AbortController();
  const active = await session.start([task("stalled", ctx =>
    ctx.agent(launch("flood"), { ...prompt, transcript: "flood" }))], { signal: stop.signal });
  while (!existsSync(resolve(root, "ready"))) await delay(5);
  const next = task("next", ctx => ctx.exec({ program: "/usr/bin/flock", args: ["-n", "alive", "/usr/bin/true"] }));
  const waiter = await session.start([next]);
  stop.abort();
  await assert.rejects(active.result, { name: "AbortError" });
  assert(existsSync(resolve(logs, "flood.transcript")));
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
  await assert.rejects(session.agent(launch("long-limit"), quota), e =>
    e instanceof AgentError && e.execution.report.agent?.retryAfterMs === 60000);
  const launches = async () => (await readFile(resolve(root, "log"), "utf8")).split("launch\n").length - 1;
  const before = await launches();
  const cancel = new AbortController();
  const waiting = Array.from({ length: 4 }, () => session.agent(launch("deltas"), quota, { signal: cancel.signal }));
  const independent = task("independent", ctx => ctx.agent(launch("deltas"), { ...quota, quotaKey: "other" }));
  const admitted = await session.start([independent]);
  const other = (await admitted.result).output(independent);
  assert.equal(other.report.agent?.usage.inputTokens, 150);
  cancel.abort();
  await Promise.all(waiting.map(p => assert.rejects(p, e => e instanceof AgentError &&
    e.execution.report.status === "cancelled" && e.execution.report.agent?.launched === false)));
  assert.equal(await launches(), before + 1);
  console.log("four waiting; other launched; zero waiting launches");

  let repaired = false;
  const verify = task("verify", async ctx => {
    const pass = { program: "/usr/bin/true" }, fail = { program: "/usr/bin/false" };
    await ctx.check(repaired ? [pass] : [fail, pass, fail]);
    return new Map([["iteration", ctx.attempt.iteration]]);
  });
  const repair = { id: "repair", run(ctx: Context) {
    assert.deepEqual(ctx.failures.map(f => f.index), [0, 2]);
    repaired = true;
  } };
  const loop = await session.start([verify], { loops: [{ body: verify, repair, maxIterations: 2 }] });
  assert.equal((await loop.result).output(verify).get("iteration"), 2);
  console.log("three checks; repair; one check; native output");
} finally {
  await rm(root, { recursive: true });
  await rm(logs, { recursive: true });
  await rm(commands, { recursive: true });
}
