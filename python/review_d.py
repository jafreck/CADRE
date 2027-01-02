import asyncio
from pathlib import Path

from cadre import Context, Session, Task


async def schedule(width: int) -> None:
    binary = str(Path("target/debug/cadre-runtime").resolve())
    async with Session(binary, lanes={"work": width, "git": 1}) as session:
        entered, release = asyncio.Event(), asyncio.Event()
        active = 0

        async def hold(_: Context) -> None:
            nonlocal active
            active += 1
            if active == width:
                entered.set()
            await release.wait()

        async def setup(_: Context) -> str:
            return "setup"

        holds = [asyncio.create_task(session.run_slot(hold, lane="work")) for _ in range(width)]
        await entered.wait()
        assert await session.run_slot(setup, lane="git") == "setup"
        order: list[str] = []

        def leaf(name: str, weight: int, dependencies: tuple[Task[object], ...] = ()) -> Task[None]:
            async def work(_: Context) -> None:
                order.append(name)
            return Task(name, work, dependencies, lane="work", weight=weight)

        first = leaf("a1", 10)
        second = leaf("a2", 5, (first,))
        chain = [leaf("app", 100, (second,)), second, first]
        tails = (await session.plan(chain))["tails"]
        assert tails == {"a1": 115, "a2": 105, "app": 100}
        background = await session.start([leaf("b1", 50)])
        migration = await session.start(chain)
        urgent = await session.start([leaf("fix", 1)], priority=10)
        assert not order
        release.set()
        await asyncio.gather(*holds)
        await asyncio.gather(urgent.result(), migration.result(), background.result())
        assert order[0] == "fix"
        if width == 1:
            assert order == ["fix", "a1", "a2", "app", "b1"]
        print(f"width={width} tails={tails['a1']},{tails['a2']} first={order[0]} leaves={len(order)}")


if __name__ == "__main__":
    for capacity in (1, 4):
        asyncio.run(schedule(capacity))
