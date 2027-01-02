import { realpathSync } from "node:fs";
import { join } from "node:path";
import { Session, task } from "@cadre-dev/sdk";

const [, , repo, directory] = process.argv;
if (!repo || !directory) throw new Error("Usage: node verified-edit.mjs REPO CHECKOUT_PARENT");

const system = process.platform === "win32" ? join(process.env.SystemRoot, "System32") : undefined;
const check = system
  ? { program: join(system, "findstr.exe"), args: ["/X", "/L", "/C:# Changelog", "CHANGELOG.md"] }
  : { program: "/usr/bin/grep", args: ["-Fxq", "# Changelog", "CHANGELOG.md"] };
const create = system
  ? { program: join(system, "WindowsPowerShell/v1.0/powershell.exe"), args: ["-NoProfile", "-NonInteractive", "-Command",
      "$ErrorActionPreference='Stop'; $f=[IO.File]::Open('CHANGELOG.md','CreateNew','Write'); " +
      "$s=[IO.StreamWriter]::new($f); $s.WriteLine('# Changelog'); $s.Dispose()"] }
  : { program: process.platform === "darwin" ? "/bin/sh" : "/usr/bin/sh",
      args: ["-ec", "set -C; printf '%s\\n' '# Changelog' > CHANGELOG.md"] };

await using session = await Session.open({
  repository: realpathSync(repo),
  policy: { root: realpathSync(directory), writable: true },
});
const lease = await session.workspace.privateCheckout("HEAD", true);
try {
  const verify = task("verify", async ctx => {
    const report = await ctx.use(lease).check([check]);
    if (!report.revision) throw new Error("Check did not identify a Git revision");
    return report.revision;
  });
  async function addChangelog(ctx) {
    const work = ctx.use(lease);
    const edit = await work.exec(create);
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
