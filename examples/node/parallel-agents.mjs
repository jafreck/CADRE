import { realpathSync } from "node:fs";
import { Session, task } from "@cadre-dev/sdk";

const [, , directory, executable, ...args] = process.argv;
if (!directory || !executable) throw new Error("Usage: node parallel-agents.mjs ROOT ACP_TOOL [ARG...]");

function review(id, question) {
  return task(id, async ctx => {
    const result = await ctx.agent({ program: "/tool", args }, {
      prompt: `${question} Proposal: Cache search results for ten minutes.`,
      output: { mode: "text", maxBytes: 2048 },
    });
    return result.output;
  });
}

const speed = review("speed", "What might improve latency?");
const freshness = review("freshness", "When might a user see stale data?");
const report = task("report", ctx => ({
  speed: ctx.output(speed), freshness: ctx.output(freshness),
}), [speed, freshness]);

await using session = await Session.open({
  lanes: { default: 2 },
  policy: { root: realpathSync(directory), tool: realpathSync(executable) },
});
const run = await session.start([speed, freshness, report]);
console.log(JSON.stringify((await run.result).output(report)));
