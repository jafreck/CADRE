import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { RuntimeError, Session, task } from "./src/cadre.ts";

const binary = fileURLToPath(new URL("../target/debug/cadre-runtime", import.meta.url));
const peer = fileURLToPath(new URL("../tests/peer.py", import.meta.url));

test("native objects stay local; null is distinct from an absent dependency", async () => {
  await using session = await Session.open(binary);
  const native = new Map([["token", Symbol()]]);
  const a = task("__proto__", () => native);
  const b = task("iter-2/\nλ", () => null);
  const unrelated = task("elsewhere", () => "absent");
  const use = task("use", ctx => {
    assert.equal(ctx.output(a), native);
    assert.equal(ctx.output(b), null);
    assert.throws(() => ctx.output(unrelated));
    return ctx.output(a);
  }, [a, b]);
  const run = await session.start([use, unrelated, b, a]);
  assert.equal((await run.result).output(use), native);
});

test("Rust rejects invalid graphs; callback failures retain their local cause", async () => {
  await using session = await Session.open(binary);
  const cause = new Error("bad");
  const fail = task("fail", () => { throw cause; });
  const consumer = task("consumer", () => assert.fail("ran dependent"), [fail]);
  await assert.rejects(session.start([consumer]), (e: unknown) =>
    e instanceof RuntimeError && e.problem.domain === "graph" && e.problem.code === "REJECTED");
  await assert.rejects(session.start([task("λ".repeat(33000), () => 0)]), /64 KiB/);
  const run = await session.start([fail, consumer]);
  await assert.rejects(run.result, (e: unknown) => e instanceof Error && e.cause === cause);
});

test("abort holds the slot through callback cleanup and drains settlement", async () => {
  await using session = await Session.open(binary);
  const stop = new AbortController();
  const entered = Promise.withResolvers<void>();
  const cleaning = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  const order: string[] = [];
  const slow = task("slow", async ctx => {
    ctx.signal.addEventListener("abort", () => cleaning.resolve(), { once: true });
    entered.resolve();
    await release.promise;
    order.push("settled");
  });
  const run = await session.start([slow], { signal: stop.signal });
  const cancelled = assert.rejects(run.result, { name: "AbortError" });
  await entered.promise;
  stop.abort();
  await cleaning.promise;
  const next = await session.start([task("next", () => order.push("next"))]);
  release.resolve();
  await Promise.all([cancelled, next.result]);
  assert.deepEqual(order, ["settled", "next"]);
});

test("close signals running work, cancels waiters and stops admission", async () => {
  const session = await Session.open(binary);
  const entered = Promise.withResolvers<void>();
  const aborted = Promise.withResolvers<void>();
  const active = await session.start([task("active", ctx => {
    ctx.signal.addEventListener("abort", () => aborted.resolve(), { once: true });
    entered.resolve();
    return aborted.promise;
  })]);
  await entered.promise;
  const waiting = await session.start([task("waiting", () => assert.fail("ran waiter"))]);
  await Promise.all([
    assert.rejects(active.result, { name: "AbortError" }),
    assert.rejects(waiting.result, { name: "AbortError" }),
    session.close(), aborted.promise,
  ]);
  await session.close();
  await assert.rejects(session.start([]), /closing/);
});

test("an incompatible hello fails before use", async () => {
  const previous = process.env.CADRE_TEST_BAD_VERSION;
  process.env.CADRE_TEST_BAD_VERSION = "1";
  try {
    await assert.rejects(Session.open(peer), /Incompatible/);
  } finally {
    if (previous === undefined) delete process.env.CADRE_TEST_BAD_VERSION;
    else process.env.CADRE_TEST_BAD_VERSION = previous;
  }
});

test("unexpected death rejects admitted and pending work with bounded diagnostics", async () => {
  await using session = await Session.open(peer);
  const work = task("unused", () => assert.fail("no invocation"));
  const admitted = await session.start([work]);
  const diagnostic = (error: unknown) =>
    error instanceof Error && error.message.includes("peer stopped") && error.message.length < 4200;
  await Promise.all([
    assert.rejects(admitted.result, diagnostic),
    assert.rejects(session.start([work]), diagnostic),
  ]);
});

test("a close acknowledgement is not a successful exit", async () => {
  const session = await Session.open(peer);
  await assert.rejects(session.close(), /Runtime exited/);
});
