import assert from "node:assert/strict";
import { resolve } from "node:path";
import { Session, task } from "./src/cadre.ts";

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
