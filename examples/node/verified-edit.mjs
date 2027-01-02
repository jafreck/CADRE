import { realpathSync } from "node:fs";
import { Session, task } from "@cadre-dev/sdk";

const [, , repo, directory] = process.argv;
if (!repo || !directory) throw new Error("Usage: node verified-edit.mjs REPO CHECKOUT_PARENT");

await using session = await Session.open({
  repository: realpathSync(repo),
  policy: { root: realpathSync(directory), writable: true },
});
const lease = await session.workspace.privateCheckout("HEAD", true);
try {
  const verify = task("verify", async ctx => {
    const report = await ctx.use(lease).check([
      { program: "/usr/bin/grep", args: ["-Fxq", "# Changelog", "CHANGELOG.md"] },
    ]);
    if (!report.revision) throw new Error("Check did not identify a Git revision");
    return report.revision;
  });
  async function addChangelog(ctx) {
    const work = ctx.use(lease);
    const edit = await work.exec({
      program: "/usr/bin/python3",
      args: ["-I", "-c", "with open('CHANGELOG.md', 'x') as f: f.write('# Changelog\\n')"],
    });
    if (edit.report.status !== "completed" || edit.report.exitCode !== 0) {
      throw new Error(`Could not create changelog: ${edit.stderr.toString()}`);
    }
    await work.commit("Add changelog", lease.head);
  }
  const repair = { id: "add-changelog", run: addChangelog };
  const run = await session.start([verify], { loops: [{ body: verify, repair, maxIterations: 2 }] });
  console.log((await run.result).output(verify));
} finally {
  await session.use(lease).release();
}
