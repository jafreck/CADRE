import { Session, task, type Task } from "./src/cadre.ts";

const binary = process.argv[2];
if (!binary) throw new Error("Usage: node node/review-a.ts /path/to/cadre-runtime");
await using session = await Session.open(binary);
const entered = Promise.withResolvers<void>();
const release = Promise.withResolvers<void>();
const build = task("build", async () => {
  console.log("invoke build");
  entered.resolve();
  await release.promise;
  return 21;
});
const verify = task("verify", ctx => {
  const input = ctx.output(build);
  console.log("invoke verify", input);
  return input * 2;
}, [build]);

function single(name: string, value: number) {
  return task(name, () => {
    console.log("invoke", name);
    return value;
  });
}

async function report(name: string, tasks: Task<unknown>[], output: Task<number>, priority: number) {
  const run = await session.start(tasks, { priority });
  console.log("completed", name, (await run.result).output(output));
}

const pipeline = report("pipeline", [verify, build], verify, 0);
await entered.promise;
const background = single("background", 1);
const urgent = single("urgent", 7);
const remaining = Promise.all([
  pipeline,
  report("background", [background], background, -1),
  report("urgent", [urgent], urgent, 1),
]);
const stop = new AbortController();
const withdrawn = await session.start([single("withdrawn", 0)], { priority: 2, signal: stop.signal });
stop.abort();
try {
  await withdrawn.result;
  throw new Error("withdrawn ran");
} catch (error) {
  if (!(error instanceof DOMException && error.name === "AbortError")) throw error;
  console.log("cancelled withdrawn");
}
release.resolve();
await remaining;
