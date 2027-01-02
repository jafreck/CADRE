import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { expand, PersistenceError, RuntimeError, Session, task, UncertainAttempt,
  type CheckpointStore, type Context, type Snapshot, type Task } from "./src/cadre.ts";

const runtime = fileURLToPath(new URL("../target/debug/cadre-runtime", import.meta.url));
const peer = fileURLToPath(new URL("../tests/peer.py", import.meta.url));
const root = fileURLToPath(new URL("../tests", import.meta.url));

test("native objects stay local; null is distinct from an absent dependency", async () => {
  await using session = await Session.open({ runtime });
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

test("nested and empty expansions preserve native values by opaque key in either completion order", async () => {
  await using session = await Session.open({ runtime });
  const native = new Map([["__proto__", Symbol()], ["a/λ", Symbol()]]);
  const source = task("source", () => native);
  for (const first of native.keys()) {
    const order: string[] = [];
    const outer = expand("outer", source, manifest => {
      const seed = task("seed", ctx => {
        assert.equal(ctx.output(source), manifest);
        return Object.fromEntries(manifest);
      }, [source]);
      const inner = expand("inner", seed, entries => Object.entries(entries).map(([id, value]) =>
        task(id, () => { order.push(id); return value; }, [], { weight: id === first ? 2 : 1 })));
      const empty = expand("empty", seed, (): Task<symbol>[] => []);
      return [inner, empty, seed];
    });
    const use = task("use", ctx => ctx.output(outer), [outer]);
    const run = await session.start([source, outer, use]);
    const result = (await run.result).output(use);
    assert.equal(order[0], first);
    assert.deepEqual(result, { seed: Object.fromEntries(native), inner: Object.fromEntries(native), empty: {} });
  }
});

test("a throwing expansion builder fails only its run and preserves the local cause", async () => {
  await using session = await Session.open({ runtime });
  const source = task("source", () => null);
  const cause = new Error("private detail");
  const broken = expand("broken", source, () => { throw cause; });
  const run = await session.start([source, broken]);
  await assert.rejects(run.result, (error: unknown) =>
    error instanceof Error && error.cause === cause && !error.message.includes("private detail"));
  assert.equal(await session.runSlot(() => "ok"), "ok");
});

test("unencodable and over-budget expansions fail locally without closing the session", async () => {
  await using session = await Session.open({
    runtime, policy: { root, maxResultBytes: 4096 }, snapshotBytes: 4096, lanes: { default: 2 },
  });
  const release = Promise.withResolvers<string>();
  const survivor = session.runSlot(() => release.promise);
  const source = task("source", () => null);
  for (const value of [1n, "x".repeat(400_000)]) {
    const group = expand("group", source, () => [
      { ...task("child", () => null), outputSchema: { const: value } },
    ]);
    const run = await session.start([source, group]);
    await assert.rejects(run.result, error => error instanceof Error &&
      (typeof value === "bigint" ? error.cause instanceof TypeError
        : error.cause instanceof Error && /logical budget/.test(error.cause.message)));
  }
  release.resolve("unaffected");
  assert.equal(await survivor, "unaffected");
});

test("pausing an expansion lets siblings settle but withholds new grants until resume", async () => {
  await using session = await Session.open({ runtime, lanes: { default: 2 } });
  const entered = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  const resumed = Promise.withResolvers<void>();
  const order: string[] = [];
  const source = task("source", () => null);
  const group = expand("group", source, () => {
    const a = task("a", async () => { await release.promise; order.push("a"); });
    const b = task("b", async ({ signal }) => {
      entered.resolve();
      await resumed.promise;
      assert.equal(signal.aborted, false);
      order.push("b");
    });
    const next = task("next", () => { order.push("next"); resumed.resolve(); }, [a]);
    return [a, b, next];
  });
  const run = await session.start([source, group]);
  await entered.promise;
  await run.pause();
  release.resolve();
  await session.runSlot(() => order.push("other"), { priority: -1 });
  assert.deepEqual(order, ["a", "other"]);
  await run.resume();
  await run.result;
  assert.deepEqual(order, ["a", "other", "next", "b"]);
});

test("cancelled expansion drains late child results without dispatching the join consumer", async () => {
  await using session = await Session.open({ runtime, lanes: { default: 2 } });
  const stop = new AbortController();
  const entered = Promise.withResolvers<void>();
  let active = 0, settled = 0, consumed = false;
  const source = task("source", () => ["a", "b"]);
  const group = expand("group", source, ids => ids.map(id => task(id, async ({ signal }) => {
    if (++active === 2) entered.resolve();
    await new Promise<void>(resolve => signal.addEventListener("abort", () => resolve(), { once: true }));
    return ++settled;
  })));
  const use = task("use", () => { consumed = true; }, [group]);
  const run = await session.start([source, group, use], { signal: stop.signal });
  const cancelled = assert.rejects(run.result, { name: "AbortError" });
  await entered.promise;
  stop.abort();
  await cancelled;
  assert.equal(settled, 2);
  assert.equal(consumed, false);
});

test("Rust rejects invalid graphs; callback failures retain their local cause", async () => {
  await using session = await Session.open({ runtime });
  const cause = new Error("bad");
  const fail = task("fail", () => { throw cause; });
  const consumer = task("consumer", () => assert.fail("ran dependent"), [fail]);
  await assert.rejects(session.start([consumer]), (e: unknown) =>
    e instanceof RuntimeError && e.problem.domain === "graph" && e.problem.code === "REJECTED");
  await assert.rejects(session.start([task("λ".repeat(33000), () => 0)]), /task IDs/);
  const run = await session.start([fail, consumer]);
  await assert.rejects(run.result, (e: unknown) => e instanceof Error && e.cause === cause);
});

test("abort holds the slot through callback cleanup and drains settlement", async () => {
  await using session = await Session.open({ runtime });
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

test("direct leaves share priority, weight and cancellation with graphs but not other lanes", async () => {
  await using session = await Session.open({ runtime, lanes: { work: 1, git: 1 } });
  const release = Promise.withResolvers<void>();
  const held = await session.start([task("hold", () => release.promise, [], { lane: "work" })]);
  const order: string[] = [];
  const start = task("start", () => order.push("start"), [], { lane: "work", weight: 2 });
  const end = task("end", () => order.push("end"), [start], { lane: "work" });
  assert.deepEqual(await session.plan([end, start]), { order: ["start", "end"], tails: { start: 3, end: 1 } });
  const graph = await session.start([end, start]);
  const direct = session.runSlot(() => order.push("heavy"), { lane: "work", weight: 4 });
  const urgent = session.runSlot(() => order.push("urgent"), { lane: "work", priority: 1 });
  const stop = new AbortController();
  const dropped = assert.rejects(session.runSlot(() => order.push("cancelled"),
    { lane: "work", signal: stop.signal }), { name: "AbortError" });
  const native = new Map();
  assert.equal(await session.runSlot(() => native, { lane: "git" }), native);
  stop.abort();
  await dropped;
  assert.deepEqual(order, []);
  release.resolve();
  await Promise.all([held.result, graph.result, direct, urgent]);
  assert.deepEqual(order, ["urgent", "heavy", "start", "end"]);
});

test("cancellation drains both siblings without aborting a competing handle", async () => {
  await using session = await Session.open({ runtime, lanes: { default: 3 } });
  const stop = new AbortController();
  const release = Promise.withResolvers<void>();
  const entered = Promise.withResolvers<void>();
  const cleaning = Promise.withResolvers<void>();
  let active = 0, aborted = 0, settled = 0;
  const siblings = ["a", "b"].map(id => task(id, async ({ signal }) => {
    signal.addEventListener("abort", () => { if (++aborted === 2) cleaning.resolve(); }, { once: true });
    if (++active === 2) entered.resolve();
    await release.promise;
    settled++;
  }));
  const run = await session.start(siblings, { signal: stop.signal });
  const cancelled = assert.rejects(run.result, { name: "AbortError" }).then(() => assert.equal(settled, 2));
  await entered.promise;
  const survivor = session.runSlot(async ({ signal }) => {
    await cleaning.promise;
    assert.equal(signal.aborted, false);
    return "unaffected";
  });
  stop.abort();
  assert.equal(await survivor, "unaffected");
  release.resolve();
  await cancelled;
});

test("close signals running work, cancels waiters and stops admission", async () => {
  const session = await Session.open({ runtime });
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
    await assert.rejects(Session.open({ runtime: peer }), /Incompatible/);
  } finally {
    if (previous === undefined) delete process.env.CADRE_TEST_BAD_VERSION;
    else process.env.CADRE_TEST_BAD_VERSION = previous;
  }
});

test("unexpected death rejects admitted and pending work with bounded diagnostics", async () => {
  await using session = await Session.open({ runtime: peer });
  const work = task("unused", () => assert.fail("no invocation"));
  const admitted = await session.start([work]);
  const diagnostic = (error: unknown) =>
    error instanceof Error && error.message.includes("peer stopped") && error.message.length < 4200;
  await Promise.all([
    assert.rejects(admitted.result, diagnostic),
    assert.rejects(session.start([work]), diagnostic),
  ]);
});

test("the negotiated byte limits allow fragmented output but reject oversized chunks", async () => {
  await using session = await Session.open({ runtime: peer });
  assert.equal((await session.exec({ program: "fragmented" })).stdout.toString(), "abc");
  await using invalid = await Session.open({ runtime: peer });
  await assert.rejects(invalid.exec({ program: "oversized" }), /Invalid runtime stream/);
});

test("a slow reader bounds admissions and drains one contiguous transfer before close", async () => {
  await using session = await Session.open({ runtime: peer });
  const bulk = session.plan([task("λ".repeat(500000), () => null)]);
  const rejected = assert.rejects(session.plan([task("x".repeat(600000), () => null)]), /request queue full/);
  const [plan] = await Promise.all([bulk, rejected, session.close()]);
  assert.deepEqual(plan.order, ["received"]);
});

test("a stalled request writer fails pending work without requiring close", { timeout: 10000 }, async () => {
  const previous = process.env.CADRE_TEST_STALL;
  process.env.CADRE_TEST_STALL = "1";
  try {
    await using session = await Session.open({ runtime: peer });
    await assert.rejects(session.plan([task("x".repeat(1000000), () => null)]), /writer stalled/);
  } finally {
    if (previous === undefined) delete process.env.CADRE_TEST_STALL;
    else process.env.CADRE_TEST_STALL = previous;
  }
});

test("a cancelled checkout releases the allocated lease before settling the callback", async () => {
  await using session = await Session.open({ runtime: peer });
  let delivered = false;
  const run = await session.start([task("acquire", async ctx => {
    await ctx.workspace.checkout("fix", { base: "main", baseSha: "abc" });
    delivered = true;
  })]);
  await assert.rejects(run.result, { name: "AbortError" });
  assert(!delivered);
});

test("a close acknowledgement is not a successful exit", async () => {
  const session = await Session.open({ runtime: peer });
  await assert.rejects(session.close(), /Runtime exited/);
});

function memoryStore(): CheckpointStore {
  let current: Snapshot | null = null;
  return {
    async load() { return current; },
    async save(_, expected, snapshot) {
      assert.equal(current?.revision ?? 0, expected);
      current = snapshot;
      return snapshot.revision;
    },
  };
}

const identity = { workflowId: "example", version: "1", runKey: "key" };

test("verification exposes only the converged typed value and ignores repair returns", async () => {
  await using session = await Session.open({ runtime, policy: { root } });
  const calls: string[] = [];
  const body = task("verify", async ctx => {
    calls.push(`verify:${ctx.iteration}`);
    await ctx.check([], { policies: [{ name: "guard", failure: ctx.iteration === 1 ? "missing" : null }] });
    return `head-${ctx.iteration}`;
  }, [], { outputSchema: { type: "string" } });
  const publish = task("publish", ctx => ctx.output(body), [body]);
  const repair = { id: "repair", async run(ctx: Context) {
    calls.push(`repair:${ctx.iteration}`);
    assert.equal(ctx.failures[0]?.reason, "missing");
    if (ctx.checkpoint) {
      const cp = ctx.checkpoint;
      assert.equal(cp.attempt.task, body.id);
      assert.equal(cp.attempt.callback, "repair");
      assert.equal(cp.attempt.iteration, ctx.iteration);
      cp.setMetadata("started", true);
      await cp.flush();
      cp.setMetadata("repaired", true);
    }
    return Symbol("not portable");
  } };
  const legacy = task("repair", () => "fix", [], { outputSchema: { type: "string" } });
  // @ts-expect-error A full task is not a repair callback, including for untyped callers.
  await assert.rejects(session.start([body], { loops: [{ body, repair: legacy, maxIterations: 2 }] }), TypeError);
  assert.deepEqual(calls, []);
  const loops = [{ body, repair, maxIterations: 2 }];
  const store = memoryStore();
  for (const options of [{ loops }, { loops, durable: { ...identity, store } }]) {
    calls.length = 0;
    const run = await session.start([body, publish], options);
    assert.equal((await run.result).output(publish), "head-2");
    assert.deepEqual(calls, ["verify:1", "repair:1", "verify:2"]);
  }
  const saved = await store.load("key");
  assert.deepEqual(saved?.metadata, { started: true, repaired: true });
  assert.deepEqual(saved?.outputs, { verify: "head-2", publish: "head-2" });
  const cause = new Error("cannot repair");
  const failed = await session.start([body], { loops: [{
    body, repair: { id: "broken", run() { throw cause; } }, maxIterations: 2,
  }] });
  await assert.rejects(failed.result, e => e instanceof Error && e.cause === cause);
  assert.equal(await session.runSlot(() => "ok"), "ok");
});

test("durable expansion joins restore from leaf outputs without replay", async () => {
  await using session = await Session.open({ runtime, snapshotBytes: 4096 });
  const payload = "x".repeat(2048);
  const store = memoryStore();
  const durable = { ...identity, store };
  let calls = 0;
  const source = task("source", () => ["child"]);
  const group = expand("group", source, keys => keys.map(key => task(key, () => {
    calls++;
    return payload;
  })));
  for (let pass = 0; pass < 2; pass++) {
    const run = await session.start([source, group], { durable });
    assert.deepEqual((await run.result).output(group), { child: payload });
    assert.deepEqual((await store.load("key"))?.outputs, { source: ["child"], child: payload });
  }
  assert.equal(calls, 1);
});

test("a cancelled sibling's cleanup cannot replace the failing durable callback's cause", async () => {
  await using session = await Session.open({ runtime, lanes: { default: 2 } });
  const entered = Promise.withResolvers<void>();
  const cause = new Error("original failure");
  const fail = task("fail", async () => { await entered.promise; throw cause; });
  const sibling = task("sibling", async ({ signal }) => {
    const aborted = Promise.withResolvers<void>();
    signal.addEventListener("abort", () => aborted.resolve(), { once: true });
    entered.resolve();
    await aborted.promise;
    throw new Error("cleanup failed");
  });
  const durable = { ...identity, store: memoryStore() };
  const run = await session.start([fail, sibling], { durable });
  await assert.rejects(run.result, (error: unknown) => error instanceof Error && error.cause === cause);
  const resumed = await session.start([fail, sibling], { durable });
  await assert.rejects(resumed.result, error => error instanceof UncertainAttempt && error.attempt.task === sibling.id);
});

test("overlapping sibling flushes observe their own serialized commits and never replay old writes", async () => {
  await using session = await Session.open({ runtime, lanes: { default: 2 } });
  const entered = Promise.withResolvers<void>();
  const saving = Promise.withResolvers<void>();
  const requested = Promise.withResolvers<void>();
  const committed = Promise.withResolvers<void>();
  const store = memoryStore();
  const save = store.save;
  let writing = false;
  store.save = async (key, expected, snapshot) => {
    assert(!writing);
    writing = true;
    if (snapshot.metadata.shared === "a") {
      assert(!snapshot.failure && snapshot.attempts.length === 2);
      saving.resolve();
      await requested.promise;
    }
    const revision = await save(key, expected, snapshot);
    writing = false;
    return revision;
  };
  const a = task("a", async ({ checkpoint }) => {
    assert(checkpoint);
    await entered.promise;
    checkpoint.setMetadata("shared", "a");
    await checkpoint.flush();
    await committed.promise;
    assert.equal(checkpoint.getMetadata("shared"), "a");
    return checkpoint.revision;
  });
  const b = task("b", async ({ checkpoint }) => {
    assert(checkpoint);
    entered.resolve();
    await saving.promise;
    assert.equal(checkpoint.getMetadata("shared"), undefined);
    checkpoint.setMetadata("shared", "b");
    requested.resolve();
    await checkpoint.flush();
    assert.equal((await store.load("key"))?.metadata.shared, "b");
    committed.resolve();
    return checkpoint.revision;
  });
  const run = await session.start([a, b], { durable: { ...identity, store } });
  const outputs = await run.result;
  assert(outputs.output(a) < outputs.output(b));
  assert.equal((await store.load("key"))?.metadata.shared, "b");
});

test("a durable flush waits for commit, including inside an unfinished callback", async () => {
  await using session = await Session.open({ runtime });
  const blocked = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  let returned = false;
  const store = memoryStore();
  const save = store.save;
  store.save = async (key, expected, snapshot) => {
    if (snapshot.revision === 2) {
      blocked.resolve();
      await release.promise;
    }
    return save(key, expected, snapshot);
  };
  const work = task("work", async ({ checkpoint }) => {
    assert(checkpoint);
    checkpoint.setMetadata("value", 1);
    assert.equal(checkpoint.getMetadata("value"), 1);
    await checkpoint.flush();
    returned = true;
    checkpoint.setMetadata("value", 2);
    await checkpoint.flush();
    return checkpoint.revision;
  });
  const run = await session.start([work], { durable: { ...identity, store } });
  await blocked.promise;
  assert.equal(returned, false);
  assert.equal((await store.load("key"))?.revision, 1);
  release.resolve();
  assert.equal((await run.result).output(work), 3);
  assert.equal((await store.load("key"))?.metadata.value, 2);
});

test("durable mode rejects lossy values and never dispatches their consumers", async () => {
  await using session = await Session.open({ runtime });
  const cycle: unknown[] = [];
  cycle.push(cycle);
  let consumed = false;
  for (const value of [undefined, { omitted: undefined }, new Map(), NaN, Infinity, 2 ** 53,
      BigInt(1), new Array(2), cycle, new Date(), { [Symbol()]: 1 }]) {
    const store = memoryStore();
    const produce = task("produce", () => value);
    const use = task("use", () => { consumed = true; }, [produce]);
    const run = await session.start([produce, use], { durable: { ...identity, store } });
    await assert.rejects(run.result, /Callback produce failed/);
    assert.deepEqual((await store.load("key"))?.failure, { task: "produce", message: "Callback produce failed" });
  }
  assert.equal(consumed, false);
});

test("a competing write cannot dispatch or report success", async () => {
  await using session = await Session.open({ runtime });
  const store = memoryStore();
  const conflict = new Error("conflict");
  store.save = async () => { throw conflict; };
  let launched = false;
  const run = await session.start([task("work", () => { launched = true; })], { durable: { ...identity, store } });
  await assert.rejects(run.result, (e: unknown) => e instanceof PersistenceError && e.cause === conflict);
  assert.equal(launched, false);
});

test("portable values and metadata duplicate shared subobjects both live and after restore", async () => {
  await using session = await Session.open({ runtime });
  const durable = { ...identity, store: memoryStore() };
  const shared = { count: 1 };
  const pair = { left: shared, right: shared };
  const produce = task("produce", ({ checkpoint }) => {
    assert(checkpoint);
    checkpoint.setMetadata("pair", pair);
    const metadata = checkpoint.getMetadata("pair") as typeof pair;
    assert.notEqual(metadata.left, metadata.right);
    return pair;
  });
  const consume = task("consume", ctx => {
    const { left, right } = ctx.output(produce);
    left.count++;
    return right.count;
  }, [produce]);
  for (let pass = 0; pass < 2; pass++) {
    const result = await (await session.start([produce, consume], { durable })).result;
    const { left, right } = result.output(produce);
    assert.notEqual(left, right);
    assert.equal(result.output(consume), 1);
  }
  assert.equal(await session.runSlot(() => pair), pair);
});

test("reloading preserves full-depth portable outputs and schemas in static and expanded tasks", async () => {
  const durable = { ...identity, store: memoryStore() };
  let value: unknown = 1.8248425710452698e-127;
  for (let depth = 0; depth < 48; depth++) value = [value];
  let outputSchema: Record<string, unknown> = { type: "array" };
  for (let depth = 1; depth < 48; depth++) outputSchema = { type: "array", items: outputSchema };
  let calls = 0;
  const nested = task("nested", () => { calls++; return value; }, [], { outputSchema });
  const group = expand("group", nested, () => [task("child", () => { calls++; return value; }, [], { outputSchema })]);
  for (let pass = 0; pass < 2; pass++) {
    await using session = await Session.open({ runtime });
    const run = await session.start([nested, group], { durable });
    assert.deepEqual((await run.result).output(group), { child: value });
  }
  assert.equal(calls, 2);
});

test("loading rejects excessive payload depth and never invokes snapshot accessors", async () => {
  await using session = await Session.open({ runtime });
  const durable = { ...identity, store: memoryStore() };
  const work = task("work", () => null);
  await (await session.start([work], { durable })).result;
  const snapshot = await durable.store.load(identity.runKey);
  assert(snapshot);
  let value: unknown = null;
  for (let depth = 0; depth < 49; depth++) value = [value];
  snapshot.metadata.deep = value;
  await assert.rejects(session.start([work], { durable }), TypeError);
  Object.defineProperty(snapshot, "metadata", { get() { assert.fail("invoked getter"); } });
  await assert.rejects(session.start([work], { durable }), TypeError);
});
