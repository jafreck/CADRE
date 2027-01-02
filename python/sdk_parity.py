import asyncio
import sys

from cadre import Context, Run, Session, Task


async def main(binary: str | None = None) -> None:
    entered = asyncio.Event()
    release = asyncio.Event()

    async def build(_: Context) -> int:
        print("invoke build")
        entered.set()
        await release.wait()
        return 21

    built = Task("build", build)

    async def verify(ctx: Context) -> int:
        value = ctx.output(built)
        print("invoke verify", value)
        return value * 2

    verified = Task("verify", verify, (built,))

    def single(name: str, value: int) -> Task[int]:
        async def work(_: Context) -> int:
            print("invoke", name)
            return value

        return Task(name, work)

    async def report(name: str, run: Run, output: Task[int]) -> None:
        print("completed", name, (await run.result()).output(output))

    async with Session(runtime=binary) as session:
        pipeline = await session.start([verified, built])
        await entered.wait()
        background = single("background", 1)
        urgent = single("urgent", 7)
        low = await session.start([background], priority=-1)
        high = await session.start([urgent], priority=1)
        withdrawn = await session.start([single("withdrawn", 0)], priority=2)
        await withdrawn.cancel()
        try:
            await withdrawn.result()
        except asyncio.CancelledError:
            print("cancelled withdrawn")
        else:
            raise AssertionError("withdrawn ran")
        release.set()
        await asyncio.gather(
            report("pipeline", pipeline, verified),
            report("background", low, background),
            report("urgent", high, urgent),
        )


if __name__ == "__main__":
    asyncio.run(main(sys.argv[1] if len(sys.argv) > 1 else None))
