import assert from "node:assert/strict";
import { Session, branch, chain, loop, map, task, type LoopResult } from "@cadre-dev/sdk";

for (const width of [1, 3]) {
  const events: string[] = [];
  await using session = await Session.open({
    runtime: process.env.CADRE_RUNTIME, lanes: { default: width },
    onBeforeAttempt({ task, iteration }) { events.push(`${task}:${iteration}`); },
  });
  const discover = task("discover", ctx => ctx.attempt.context === "dirty" ? ["a", "b", "a"] : []);
  const analysis = map("analysis", discover, (file, index) => `${file}${index}`);
  const edit = task("edit", ctx => ctx.attempt.iteration);
  const check = task("check", ctx => ctx.output(edit) === 2);
  const fix = loop("fix", chain(edit, check), {
    maxIterations: 100_000, requireConvergence: true, until: state => state.previous?.check === true,
  });
  const select = branch("select", outputs => outputs.output(analysis).length ? "edit" : null,
    { edit: [fix], unused: [task("unused", () => assert.fail())] }, [analysis]);
  const consume = task("consume", ctx => {
    const { selected, outputs } = ctx.output(select);
    if (selected === null) {
      assert.deepEqual(outputs, {});
      return "skip";
    }
    assert.equal(selected, "edit");
    const result = outputs.fix as LoopResult;
    assert.deepEqual(result.iterations, [{ edit: 1, check: false }, { edit: 2, check: true }]);
    return result.reason;
  }, [select]);
  const graph = [discover, analysis, select, consume];
  await session.plan(graph);
  assert.deepEqual(events, []);
  for (const context of ["dirty", "clean"]) {
    const run = await session.start(graph, { context });
    const result = await run.result;
    const dirty = context === "dirty";
    assert.deepEqual(result.output(analysis), dirty ? ["a0", "b1", "a2"] : []);
    assert.equal(result.output(consume), dirty ? "until" : "skip");
    assert.deepEqual(events, dirty
      ? ["discover:1", "0:1", "1:1", "2:1", "edit:1", "check:1", "edit:2", "check:2", "consume:1"]
      : ["discover:1", "consume:1"]);
    console.log(`width=${width} ${context} ${events.join(",")} -> ${result.output(consume)}`);
    events.length = 0;
  }
}
