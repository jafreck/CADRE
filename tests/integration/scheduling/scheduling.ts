import assert from "node:assert/strict";
import { once } from "node:events";
import { expand, Session, task } from "@cadre-dev/sdk";

const runtime = process.env.CADRE_RUNTIME;
for (const width of [1, 4]) {
  await using session = await Session.open({ runtime, lanes: { work: width, git: 1 } });
  const entered = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  let active = 0;
  const holds = Array.from({ length: width }, () => session.runSlot(async () => {
    if (++active === width) entered.resolve();
    await release.promise;
  }, { lane: "work" }));
  await entered.promise;
  assert.equal(await session.runSlot(() => "setup", { lane: "git" }), "setup");

  const order: string[] = [];
  const leaf = (id: string, weight: number) => task(id, () => order.push(id), [], { lane: "work", weight });
  const first = leaf("a1", 10);
  const second = task("a2", () => order.push("a2"), [first], { lane: "work", weight: 5 });
  const downstream = task("app", () => order.push("app"), [second], { lane: "work", weight: 100 });
  const chain = [downstream, second, first];
  const { tails } = await session.plan(chain);
  assert.deepEqual(tails, { a1: 115, a2: 105, app: 100 });
  const background = await session.start([leaf("b1", 50)]);
  const migration = await session.start(chain);
  const urgent = await session.start([leaf("fix", 1)], { priority: 10 });
  assert.deepEqual(order, []);
  release.resolve();
  await Promise.all([...holds, urgent.result, migration.result, background.result]);
  assert.equal(order[0], "fix");
  if (width === 1) assert.deepEqual(order, ["fix", "a1", "a2", "app", "b1"]);
  console.log(`width=${width} tails=${tails.a1},${tails.a2} first=${order[0]} leaves=${order.length}`);
}

async function scan(session: Session, width: number, size: number, cancel = false) {
  const full = Promise.withResolvers<void>();
  const stop = new AbortController();
  let active = 0, peak = 0, started = 0, joined = false;
  const source = task("discover", () => Array.from({ length: size }, (_, i) => i + 1));
  const leaves = expand("scan", source, units => units.map(n => task(`unit-${n}`, async ({ signal }) => {
    started++;
    peak = Math.max(peak, ++active);
    // The last arrival releases its siblings and can finish before them.
    if (active === width) full.resolve();
    if (cancel) await once(signal, "abort");
    else if (active < width) await full.promise;
    active--;
    return n;
  })));
  const summary = task("summary", ctx => {
    joined = true;
    const values = ctx.output(leaves);
    assert.equal(Object.keys(values).length, size);
    for (let n = 1; n <= size; n++) assert.equal(values[`unit-${n}`], n);
    return Object.values(values).reduce((a, b) => a + b, 0);
  }, [leaves]);
  const run = await session.start([source, leaves, summary], { signal: stop.signal });
  if (cancel) {
    await full.promise;
    stop.abort();
    await assert.rejects(run.result, { name: "AbortError" });
    assert.equal(joined, false);
    assert.equal(started, width);
    console.log(`cancel drained=${started} joined=0`);
  } else {
    const total = (await run.result).output(summary);
    assert.equal(total, size * (size + 1) / 2);
    assert.equal(started, size);
    console.log(`scan width=${width} leaves=${size} peak=${peak} total=${total}`);
  }
  assert.equal(active, 0);
  assert.equal(peak, width);
}

for (const width of [1, 4]) {
  await using session = await Session.open({ runtime, lanes: { default: width } });
  for (const size of [32, 320]) await scan(session, width, size);
  if (width === 4) await scan(session, width, 32, true);
}
