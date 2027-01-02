import assert from "node:assert/strict";
import { once } from "node:events";
import { resolve } from "node:path";
import { expand, PersistenceError, Recovery, Session, task, UncertainAttempt,
  type CheckpointStore, type Snapshot } from "./src/cadre.ts";

const binary = resolve("target/debug/cadre-runtime");
for (const width of [1, 4]) {
  await using session = await Session.open(binary, undefined, undefined, { lanes: { work: width, git: 1 } });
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
  await using session = await Session.open(binary, undefined, undefined, { lanes: { default: width } });
  for (const size of [32, 320]) await scan(session, width, size);
  if (width === 4) await scan(session, width, 32, true);
}

async function resume() {
  let discoveries = 0, interrupt = true;
  const receipts: number[] = [];
  let head: Snapshot | null = null;
  const store: CheckpointStore = {
    async load() { return head; },
    async save(_, expected, snapshot) {
      assert.equal(expected, head?.revision ?? 0);
      // At width one, the first result and second launch are already committed.
      if (interrupt && receipts.length === 2) throw new Error("lost host");
      head = snapshot;
      return snapshot.revision;
    },
  };
  async function execute(recovery?: Recovery) {
    await using session = await Session.open(binary);
    const source = task("discover", () => { discoveries++; return [1, 2, 3]; });
    const leaves = expand("scan", source, units => units.map(n => task(`unit-${n}`, () => {
      receipts.push(n);
      return n;
    })));
    const run = await session.start([source, leaves], {
      durable: { workflowId: "scan", version: "v1", runKey: "job", store, ...(recovery && { recovery }) },
    });
    return (await run.result).output(leaves);
  }
  await assert.rejects(execute(), PersistenceError);
  interrupt = false;
  assert.equal(receipts.length, 2);
  try {
    await execute();
    assert.fail("Expected an uncertain child");
  } catch (error) {
    if (!(error instanceof UncertainAttempt)) throw error;
    assert.equal(error.attempt.task, `unit-${receipts[1]}`);
    const values = await execute(Recovery.complete(error, receipts[1]));
    assert.deepEqual({ ...values }, { "unit-1": 1, "unit-2": 2, "unit-3": 3 });
  }
  assert.deepEqual(receipts.sort(), [1, 2, 3]);
  assert.equal(discoveries, 1);
  console.log(`resume discoveries=${discoveries} leaves=${receipts.length}`);
}

await resume();
