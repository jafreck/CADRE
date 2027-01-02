import asyncio
import sys
from pathlib import Path

from cadre import Context, Session, Task, VerificationLoop


async def main(repo: str, directory: str) -> None:
    async with Session(repository=str(Path(repo).resolve(strict=True)), policy={
        "root": str(Path(directory).resolve(strict=True)), "writable": True,
    }) as session:
        lease = await session.workspace.private_checkout("HEAD", writable=True)
        try:
            async def check(ctx: Context) -> str:
                report = await ctx.use(lease).check([
                    {"program": "/usr/bin/grep", "args": ["-Fxq", "# Changelog", "CHANGELOG.md"]},
                ])
                revision = report.get("revision")
                if not revision:
                    raise RuntimeError("Check did not identify a Git revision")
                return revision

            async def repair(ctx: Context) -> None:
                work = ctx.use(lease)
                edit = await work.exec({
                    "program": "/usr/bin/python3",
                    "args": ["-I", "-c", "with open('CHANGELOG.md', 'x') as f: f.write('# Changelog\\n')"],
                })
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
