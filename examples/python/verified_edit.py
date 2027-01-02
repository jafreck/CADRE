import asyncio
import os
import sys
from pathlib import Path

from cadre import Context, Session, Task, VerificationLoop


async def main(repo: str, directory: str) -> None:
    if os.name == "nt":
        system = Path(os.environ["SystemRoot"]) / "System32"
        check_program = str(system / "findstr.exe")
        check_args = ["/X", "/L", "/C:# Changelog", "CHANGELOG.md"]
        edit_program = str(system / "WindowsPowerShell/v1.0/powershell.exe")
        edit_args = ["-NoProfile", "-NonInteractive", "-Command",
                     "$ErrorActionPreference='Stop'; $f=[IO.File]::Open('CHANGELOG.md','CreateNew','Write'); "
                     "$s=[IO.StreamWriter]::new($f); $s.WriteLine('# Changelog'); $s.Dispose()"]
    else:
        check_program, check_args = "/usr/bin/grep", ["-Fxq", "# Changelog", "CHANGELOG.md"]
        edit_program = "/bin/sh" if sys.platform == "darwin" else "/usr/bin/sh"
        edit_args = ["-ec", "set -C; printf '%s\\n' '# Changelog' > CHANGELOG.md"]
    async with Session(repository=str(Path(repo).resolve(strict=True)), policy={
        "root": str(Path(directory).resolve(strict=True)), "writable": True,
    }) as session:
        lease = await session.workspace.private_checkout("HEAD", writable=True)
        try:
            async def check(ctx: Context) -> str:
                report = await ctx.use(lease).check([
                    {"program": check_program, "args": check_args},
                ])
                revision = report.get("revision")
                if not revision:
                    raise RuntimeError("Check did not identify a Git revision")
                return revision

            async def repair(ctx: Context) -> None:
                work = ctx.use(lease)
                edit = await work.exec({"program": edit_program, "args": edit_args})
                if edit.report["status"] != "completed" or edit.report.get("exitCode") != 0:
                    raise RuntimeError(f"Could not create changelog: {edit.stderr.decode(errors='replace')}")
                await work.commit("Add changelog", expected_head=lease.head)

            verify = Task("verify", check)
            loop = VerificationLoop(verify, "add-changelog", repair, 2)
            run = await session.start([verify], loops=[loop])
            print((await run.result()).output(verify))
        finally:
            await session.use(lease).release()


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("Usage: python verified_edit.py REPO CHECKOUT_PARENT")
    asyncio.run(main(*sys.argv[1:]))
