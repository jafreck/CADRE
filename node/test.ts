import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { branch, chain, expand, loop, map, RuntimeError, Session, task, type Context, type Task } from "./src/cadre.ts";

const runtime = fileURLToPath(new URL("../target/debug/cadre-runtime", import.meta.url));
const peer = fileURLToPath(new URL("../tests/fixtures/peer.py", import.meta.url));
const root = fileURLToPath(new URL("../tests", import.meta.url));

test("plan checks verification lanes without running callbacks", async () => {
  await using session = await Session.open({ runtime });
  const body = task("check", () => assert.fail());
  const loops = [{ body, repair: { id: "fix", lane: "missing", run: () => assert.fail() }, maxIterations: 2 }];
  await assert.rejects(session.plan([body], { loops }), /unknown repair lane/);
});

test("session limits apply to plans and generated tasks, not other sessions", async () => {
  const seed = task("seed", () => [1, 2]);
  const both = Promise.withResolvers<void>();
  const items = map("items", seed, async n => {
    if (n === 2) both.resolve();
    await both.promise;
    return n;
  }, { lane: "work" });
  await using small = await Session.open({ runtime, lanes: { work: 2 }, limits: { maxTasks: 3 } });
  await assert.rejects(small.plan([seed, items, task("a", () => 1), task("b", () => 2)]), RuntimeError);
  await assert.rejects((await small.start([seed, items])).result, /expansion limit/);
  await using larger = await Session.open({ runtime, lanes: { work: 300 }, limits: { maxCallbacks: 300 } });
  assert.deepEqual((await (await larger.start([seed, items])).result).output(items), [1, 2]);
  await assert.rejects(Session.open({ runtime, limits: { maxProcesses: 0 } }), RuntimeError);
});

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

test("chain preserves other dependencies, original references and reusable definitions", async () => {
  await using session = await Session.open({ runtime });
  const other = task("other", () => 2);
  const first = task("first", () => "a");
  const second = task("second", ctx => ctx.output(first).repeat(ctx.output(other)), [other]);
  const third = task("third", ctx => ctx.output(second).length, [second]);
  const steps = chain(first, second, third);
  const outputs = await (await session.start([other, ...steps])).result;
  const text: string = outputs.output(steps[1]);
  assert.equal(text, "aa");
  assert.equal(outputs.output(second), text);
  assert.equal(outputs.output(third), 2);
  assert.deepEqual(second.dependencies, [other]);
  assert.throws(() => outputs.output(task("second", () => "impostor")));
});

test("branch selects exactly once, hides child references and distinguishes skip from empty or null", async () => {
  const invoked: string[] = [];
  await using session = await Session.open({ runtime, onBeforeAttempt(e) { invoked.push(e.task); } });
  const source = task("source", () => true);
  const child = task("local", ctx => ctx.output(source) ? null : "bad", [source]);
  const unused = task("unused", () => assert.fail("unselected"));
  let calls = 0;
  const choice = branch("choose", outputs => {
    calls++;
    return outputs.output(source);
  }, { then: [child], else: [unused] }, [source]);
  const consume = task("consume", ctx => ctx.output(choice), [choice]);
  const skipped = branch("skip", () => null, { then: [unused] });
  const empty = branch("empty", () => false, { else: [] });
  const tasks = [source, choice, consume, skipped, empty];
  await session.plan(tasks);
  assert.equal(calls, 0);
  const outputs = await (await session.start(tasks)).result;
  assert.equal(calls, 1);
  assert.deepEqual(invoked, ["source", "local", "consume"]);
  assert.deepEqual(outputs.output(consume), { selected: "then", outputs: { local: null } });
  assert.deepEqual(outputs.output(skipped), { selected: null, outputs: {} });
  assert.deepEqual(outputs.output(empty), { selected: "else", outputs: {} });
  assert.throws(() => outputs.output(child));
});

test("nested control graphs keep state, IDs, parent references and native values local to each scope", async () => {
  const scopes = new Set<number>();
  const context = Symbol("application");
  await using session = await Session.open({ runtime, lanes: { default: 1 } });
  const token = Symbol("token");
  const source = task("source", () => token);
  const root = task("same", () => "root");
  const seed = task("same", ctx => {
    assert.equal(ctx.attempt.context, context);
    assert.notEqual(ctx.attempt.scope, 0);
    assert.throws(() => ctx.output(root));
    scopes.add(ctx.attempt.scope);
    return ctx.output(source);
  }, [source]);
  const nested = expand("expand", seed, value => [task("nested", ctx => {
    assert.equal(ctx.attempt.parentExpansion, "expand");
    assert(scopes.has(ctx.attempt.scope));
    assert.equal(ctx.output(seed), value);
    return value;
  }, [seed])]);
  const inner = branch("choose", () => "named", { named: [seed, nested] }, [source]);
  const repeated = loop("repeat", [inner], { maxIterations: 2, dependencies: [source] });
  const outer = branch("choose", () => "named", { named: [repeated] }, [source]);
  const run = await session.start([source, root, outer], { context });
  const outputs = await run.result;
  const expected = { choose: { selected: "named", outputs: { same: token, expand: { nested: token } } } };
  assert.deepEqual(outputs.output(outer).outputs.repeat, { iterations: [expected, expected], reason: "exhausted" });
  assert.equal(outputs.output(root), "root");
  assert.equal(scopes.size, 2);
});

test("loop checks until before exhaustion and while; preconditions can skip even the first body", async () => {
  await using session = await Session.open({ runtime });
  const calls: string[] = [];
  const limit = task("limit", () => 2);
  const work = loop("work", state => {
    calls.push(`body:${state.iteration}`);
    return [task("step", ctx => ctx.attempt.iteration)];
  }, {
    maxIterations: 2, dependencies: [limit], requireConvergence: true,
    while(state) {
      calls.push(`while:${state.iteration}:${state.previous?.step}`);
      return true;
    },
    until(state) {
      calls.push(`until:${state.iteration}:${state.previous?.step}`);
      return state.previous?.step === state.output(limit);
    },
  });
  const skip = loop("skip", () => assert.fail("skipped body"), { maxIterations: 1, while: () => false });
  await session.plan([limit, work, skip]);
  assert.deepEqual(calls, []);
  const outputs = await (await session.start([limit, work, skip])).result;
  assert.deepEqual(outputs.output(skip), { iterations: [], reason: "while" });
  assert.deepEqual(outputs.output(work), { iterations: [{ step: 1 }, { step: 2 }], reason: "until" });
  assert.deepEqual(calls, ["while:1:undefined", "body:1", "until:1:1", "while:2:1", "body:2", "until:2:2"]);
  const strict = loop("strict", [], { maxIterations: 1, requireConvergence: true });
  await assert.rejects((await session.start([strict])).result, /exhausted/);
  await assert.rejects(session.start([loop("invalid", [], { maxIterations: 0 })]), RuntimeError);
});

test("recovery runs as a separate attempt and retains only successful iterations", async () => {
  await using session = await Session.open({ runtime });
  const cause = new Error("body failed");
  const dependency = task("recover", () => Symbol("base"));
  const previous: unknown[] = [];
  const work = loop("work", state => {
    previous.push(state.previous?.step);
    return [task("step", () => {
      if (state.iteration === 2) throw cause;
      return state.iteration;
    })];
  }, {
    maxIterations: 3, dependencies: [dependency],
    async recover(ctx, error) {
      assert.equal(error, cause);
      assert.equal(ctx.attempt.task, "recover1");
      assert.equal(typeof ctx.output(dependency), "symbol");
    },
  });
  const outputs = await (await session.start([dependency, work])).result;
  assert.deepEqual(outputs.output(work), { iterations: [{ step: 1 }, { step: 3 }], reason: "exhausted" });
  assert.deepEqual(previous, [undefined, 1, 1]);
  const broken = task("step", () => { throw cause; });
  const repairFailure = new Error("repair failed");
  for (const maxIterations of [1, 2]) {
    const failed = loop("work", [broken], { maxIterations, async recover() { throw repairFailure; } });
    await assert.rejects((await session.start([failed])).result,
      e => e instanceof Error && e.cause === (maxIterations === 1 ? cause : repairFailure));
  }
});

test("invalid control decisions fail locally without exposing private exceptions or breaking the session", async () => {
  await using session = await Session.open({ runtime });
  const cause = new Error("private");
  const throws = branch("choose", () => { throw cause; }, {});
  await assert.rejects((await session.start([throws])).result,
    e => e instanceof Error && e.cause === cause && !e.message.includes("private"));
  for (const bad of [
    branch("unknown", () => "__proto__", {}),
    // @ts-expect-error Async predicates are invalid for JavaScript callers too.
    loop("async", [], { maxIterations: 1, while: async () => { throw cause; } }),
    branch("malformed", () => true, { then: [{ ...task("x", () => 1), callback: null }] }),
    branch("duplicate", () => true, { then: [task("x", () => 1), task("x", () => 2)] }),
  ]) await assert.rejects((await session.start([bad])).result);
  assert.equal(await session.runSlot(() => "ok"), "ok");
});

test("aborting inside a selector prevents child grants", async () => {
  const stop = new AbortController();
  const calls: string[] = [];
  await using session = await Session.open({ runtime, onBeforeAttempt(e) { calls.push(e.task); } });
  const choice = branch("choose", () => { stop.abort(); return true; }, { then: [task("child", () => 1)] });
  const run = await session.start([choice], { signal: stop.signal });
  await assert.rejects(run.result, { name: "AbortError" });
  assert.deepEqual(calls, []);
});

test("map joins duplicate values in index order, including empty input and reverse completion", async () => {
  await using session = await Session.open({ runtime, lanes: { default: 2 } });
  const release = Promise.withResolvers<void>();
  const source = task("0", () => [4, 4] as const);
  const order: number[] = [];
  const consume = map("consume", source, async (item, index, ctx) => {
    assert.equal(ctx.output(source)[index], item);
    assert.equal(ctx.attempt.parentExpansion, "consume");
    if (index === 0) await release.promise;
    else release.resolve();
    order.push(index);
    return item + index;
  });
  const empty = task("empty", () => []);
  const skipped = map("skip", empty, () => assert.fail("empty map"));
  const gated = chain(task("1", () => 0), consume);
  const outputs = await (await session.start([...gated, source, empty, skipped])).result;
  const results: number[] = outputs.output(consume);
  assert.deepEqual(results, [4, 5]);
  assert.deepEqual(order, [1, 0]);
  assert.deepEqual(outputs.output(skipped), []);
  const cause = new Error("bad item");
  const failed = map("failed", source, () => { throw cause; });
  await assert.rejects((await session.start([source, failed])).result, e => e instanceof Error && e.cause === cause);
});

test("nested and empty expansions preserve native values by opaque key in either completion order", async () => {
  const before = new Map<string, string | undefined>();
  const completed = new Map<string, string | undefined>();
  await using session = await Session.open({ runtime,
    onBeforeAttempt(event) { before.set(event.task, event.parentExpansion); },
    onAttemptCompleted(event) { completed.set(event.task, event.parentExpansion); },
  });
  const native = new Map([["__proto__", Symbol()], ["a/λ", Symbol()]]);
  const source = task("source", () => native);
  for (const first of native.keys()) {
    before.clear();
    completed.clear();
    const order: string[] = [];
    const outer = expand("outer", source, manifest => {
      const seed = task("seed", ctx => {
        assert.equal(ctx.attempt.parentExpansion, "outer");
        assert.equal(ctx.output(source), manifest);
        return Object.fromEntries(manifest);
      }, [source]);
      const inner = expand("inner", seed, entries => Object.entries(entries).map(([id, value]) =>
        task(id, ctx => {
          assert.equal(ctx.attempt.parentExpansion, "inner");
          order.push(id);
          return value;
        }, [], { weight: id === first ? 2 : 1 })));
      const empty = expand("empty", seed, (): Task<symbol>[] => []);
      return [inner, empty, seed];
    });
    const use = task("use", ctx => ctx.output(outer), [outer]);
    const run = await session.start([source, outer, use]);
    const result = (await run.result).output(use);
    const parents = new Map([["source", undefined], ["seed", "outer"], ["__proto__", "inner"],
      ["a/λ", "inner"], ["use", undefined]]);
    assert.deepEqual(before, parents);
    assert.deepEqual(completed, parents);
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
    runtime, policy: { root, maxResultBytes: 4096 }, lanes: { default: 2 },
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

test("close drains an in-progress completion before settling cancellation", async () => {
  const entered = Promise.withResolvers<void>(), release = Promise.withResolvers<void>();
  const calls: string[] = [];
  const session = await Session.open({ runtime, async onAttemptCompleted() {
    entered.resolve();
    await release.promise;
    calls.push("saved");
  } });
  const run = await session.start([task("work", () => 1)]);
  await entered.promise;
  const cancelled = assert.rejects(run.result, { name: "AbortError" }).then(() => assert.deepEqual(calls, ["saved"]));
  const close = session.close().then(() => assert.deepEqual(calls, ["saved"]));
  await assert.rejects(session.runSlot(() => 2), /closing/);
  setTimeout(release.resolve, 50);
  await Promise.all([close, cancelled]);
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

test("a slow reader backpressures admissions without interleaving transfers", async () => {
  await using session = await Session.open({ runtime: peer });
  const bulk = session.plan([task("λ".repeat(500000), () => null)]);
  const later = session.plan([task("x".repeat(600000), () => null)]);
  await assert.rejects(session.exec({ program: "never", timeoutMs: 5 }),
    (e: unknown) => e instanceof RuntimeError && e.problem.code === "TIMED_OUT");
  const cancel = new AbortController();
  const cancelled = session.exec({ program: "never" }, cancel.signal);
  cancel.abort();
  await assert.rejects(cancelled, { name: "AbortError" });
  for (const plan of await Promise.all([bulk, later])) assert.deepEqual(plan.order, ["received"]);
});

test("bursts above the negotiated window wait without losing run handles", async () => {
  await using session = await Session.open({ runtime, limits: { maxCallbacks: 2, maxProcesses: 1 } });
  const results = await Promise.all(Array.from({ length: 200 }, (_, i) => session.runSlot(() => i)));
  assert.deepEqual(results, Array.from({ length: 200 }, (_, i) => i));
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

test("verification exposes only the converged typed value and ignores repair returns", async () => {
  const completed: string[] = [];
  const settled: string[] = [];
  await using session = await Session.open({ runtime, policy: { root },
    onAttemptSettled(e) { settled.push(`${e.callback}:${e.status}`); },
    onAttemptCompleted(event) {
    completed.push(`${event.task}:${event.callback}:${event.iteration}:${String(event.output)}`);
  } });
  const calls: string[] = [];
  const body = task("verify", async ctx => {
    calls.push(`verify:${ctx.attempt.iteration}`);
    await ctx.check([], { policies: [{ name: "guard", failure: ctx.attempt.iteration === 1 ? "missing" : null }] });
    return `head-${ctx.attempt.iteration}`;
  }, [], { outputSchema: { type: "string" } });
  const publish = task("publish", ctx => ctx.output(body), [body]);
  const repair = { id: "repair", async run(ctx: Context) {
    calls.push(`repair:${ctx.attempt.iteration}`);
    assert.equal(ctx.failures[0]?.reason, "missing");
    return Symbol("not portable");
  } };
  const legacy = task("repair", () => "fix", [], { outputSchema: { type: "string" } });
  // @ts-expect-error A full task is not a repair callback, including for untyped callers.
  await assert.rejects(session.start([body], { loops: [{ body, repair: legacy, maxIterations: 2 }] }), TypeError);
  assert.deepEqual(calls, []);
  const loops = [{ body, repair, maxIterations: 2 }];
  const run = await session.start([body, publish], { loops });
  assert.equal((await run.result).output(publish), "head-2");
  assert.deepEqual(calls, ["verify:1", "repair:1", "verify:2"]);
  assert.deepEqual(completed, ["verify:repair:1:undefined", "verify:verify:2:head-2", "publish:publish:1:head-2"]);
  assert.deepEqual(settled, ["verify:repairing", "repair:success", "verify:success", "publish:success"]);
  const cause = new Error("cannot repair");
  const failed = await session.start([body], { loops: [{
    body, repair: { id: "broken", run() { throw cause; } }, maxIterations: 2,
  }] });
  await assert.rejects(failed.result, e => e instanceof Error && e.cause === cause);
  assert.equal(settled.at(-1), "broken:failed");
  assert.equal(await session.runSlot(() => "ok"), "ok");
});

test("a cancelled sibling's cleanup cannot replace the failing callback's cause", async () => {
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
  const run = await session.start([fail, sibling]);
  await assert.rejects(run.result, (error: unknown) => error instanceof Error && error.cause === cause);
});

test("schema-constrained tasks reject lossy values before dispatching consumers", async () => {
  await using session = await Session.open({ runtime });
  const cycle: unknown[] = [];
  cycle.push(cycle);
  let consumed = false;
  for (const value of [undefined, { omitted: undefined }, new Map(), NaN, Infinity, 2 ** 53,
      BigInt(1), new Array(2), cycle, new Date(), { [Symbol()]: 1 }]) {
    const produce = task("produce", () => value, [], { outputSchema: {} });
    const use = task("use", () => { consumed = true; }, [produce]);
    const run = await session.start([produce, use]);
    await assert.rejects(run.result, /Callback produce failed/);
  }
  assert.equal(consumed, false);
});

test("hooks gate callbacks and consumers without serializing unrelated work or native results", async () => {
  const before = Promise.withResolvers<void>(), completed = Promise.withResolvers<void>();
  const enter = Promise.withResolvers<void>(), publish = Promise.withResolvers<void>();
  const value = Symbol("native");
  const calls: string[] = [];
  await using session = await Session.open({ runtime, lanes: { default: 2 },
    async onBeforeAttempt(event) {
      if (event.task !== "a") return;
      before.resolve();
      await enter.promise;
    },
    async onAttemptCompleted(event) {
      if (event.task !== "a") return;
      assert.equal(event.output, value);
      completed.resolve();
      await publish.promise;
    },
  });
  const a = task("a", () => { calls.push("a"); return value; });
  const b = task("b", ctx => { calls.push("b"); return ctx.output(a); }, [a]);
  const run = await session.start([a, b]);
  await before.promise;
  assert.deepEqual(calls, []);
  enter.resolve();
  await completed.promise;
  assert.equal(await session.runSlot(() => 42), 42);
  assert.deepEqual(calls, ["a"]);
  publish.resolve();
  assert.equal((await run.result).output(b), value);
  assert.deepEqual(calls, ["a", "b"]);
});

test("concurrent copies of a graph keep their native application identity", async () => {
  const started = new Map<number, unknown>(), completed = new Map<number, unknown>();
  await using session = await Session.open({ runtime, lanes: { default: 2 },
    onBeforeAttempt(e) { started.set(e.invocation, e.context); },
    onAttemptCompleted(e) { completed.set(e.invocation, e.context); },
  });
  const work = task("publish", ctx => ctx.attempt);
  await Promise.all([Symbol("A"), Symbol("B")].map(async context => {
    const run = await session.start([work], { context });
    const attempt = (await run.result).output(work);
    assert.equal(attempt.context, context);
    assert.equal(started.get(attempt.invocation), context);
    assert.equal(completed.get(attempt.invocation), context);
  }));
});

test("hook failures are local and invalid outputs never trigger completion", async () => {
  const cause = new Error("storage unavailable");
  const calls: string[] = [];
  await using session = await Session.open({ runtime,
    onBeforeAttempt({ task }) { if (task === "before") throw cause; },
    async onAttemptCompleted({ task }) { calls.push(task); if (task === "after") throw cause; },
  });
  for (const name of ["before", "after", "invalid"]) {
    const a = task(name, () => { calls.push(`callback:${name}`); return 42; }, [],
      { outputSchema: { type: name === "invalid" ? "string" : "number" } });
    const b = task("consumer", () => calls.push("unexpected"), [a]);
    const run = await session.start([a, b]);
    await assert.rejects(run.result, e => e instanceof Error &&
      (name === "invalid" ? e.message === "INVALID_RESULT" : e.cause === cause));
  }
  const blocked = loop("blocked", [task("before", () => calls.push("unexpected"))], {
    maxIterations: 2, async recover() { calls.push("recovered rejected approval"); },
  });
  await assert.rejects((await session.start([blocked])).result, e => e instanceof Error && e.cause === cause);
  assert.deepEqual(calls, ["callback:after", "after", "callback:invalid"]);
  assert.equal(await session.runSlot(() => "ok"), "ok");
});

test("cancellation retains a completion write failure", async () => {
  const entered = Promise.withResolvers<void>(), release = Promise.withResolvers<void>();
  const stop = new AbortController(), cause = new Error("write failed");
  await using session = await Session.open({ runtime, async onAttemptCompleted() {
    entered.resolve();
    await release.promise;
    throw cause;
  } });
  const run = await session.start([task("work", () => 1)], { signal: stop.signal });
  await entered.promise;
  stop.abort();
  release.resolve();
  await assert.rejects(run.result, e => e instanceof DOMException && e.name === "AbortError" && e.cause === cause);
  assert.deepEqual(run.hookErrors, [cause]);
});

test("legacy durable options cannot silently start fresh work", async () => {
  await using session = await Session.open({ runtime });
  const work = task("publish", () => assert.fail("unexpected replay"));
  // @ts-expect-error JavaScript callers can still pass removed options.
  await assert.rejects(session.start([work], { durable: {} }), TypeError);
});

test("cancellation while a before hook is pending prevents callback entry", async () => {
  const entered = Promise.withResolvers<void>(), release = Promise.withResolvers<void>();
  const stop = new AbortController();
  let called = false;
  await using session = await Session.open({ runtime, async onBeforeAttempt() {
    entered.resolve();
    await release.promise;
  } });
  const run = await session.start([task("work", () => { called = true; })], { signal: stop.signal });
  await entered.promise;
  stop.abort();
  release.resolve();
  await assert.rejects(run.result, { name: "AbortError" });
  assert.equal(called, false);
});
