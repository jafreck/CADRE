import { Session, task } from "@cadre-dev/sdk";

const documents = task("documents", () => ["red blue", "green yellow orange"]);
const count = task("count", ctx =>
  ctx.output(documents).reduce((n, doc) => n + doc.split(" ").length, 0),
  [documents]);

await using session = await Session.open();
const run = await session.start([documents, count]);
console.log((await run.result).output(count));
