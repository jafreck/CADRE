import asyncio
from pathlib import Path

from cadre import Context, Durability, PersistenceError, Recovery, Session, Snapshot, Task, UncertainAttempt, expand

binary = str(Path("target/debug/cadre-runtime").resolve())


async def schedule(width: int) -> None:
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


async def scan(session: Session, width: int, size: int, cancel: bool = False) -> None:
    full = asyncio.Event()
    active = peak = started = 0
    joined = False

    async def discover(_: Context) -> list[int]:
        return list(range(1, size + 1))

    def child(n: int) -> Task[int]:
        async def work(_: Context) -> int:
            nonlocal active, peak, started
            started += 1
            active += 1
            peak = max(peak, active)
            # The last arrival releases its siblings and can finish before them.
            if active == width:
                full.set()
            try:
                if cancel:
                    await asyncio.Future()
                await full.wait()
                return n
            finally:
                active -= 1
        return Task(f"unit-{n}", work)

    source = Task("discover", discover)
    leaves = expand("scan", source, lambda units: [child(n) for n in units])

    async def summarize(ctx: Context) -> int:
        nonlocal joined
        joined = True
        values = ctx.output(leaves)
        assert values == {f"unit-{n}": n for n in range(1, size + 1)}
        return sum(values.values())

    summary = Task("summary", summarize, (leaves,))
    run = await session.start([source, leaves, summary])
    if cancel:
        await full.wait()
        await run.cancel()
        assert not joined and started == width
        print(f"cancel drained={started} joined=0")
    else:
        total = (await run.result()).output(summary)
        assert total == size * (size + 1) // 2 and started == size
        print(f"scan width={width} leaves={size} peak={peak} total={total}")
    assert active == 0 and peak == width


async def resume() -> None:
    discoveries = 0
    interrupt = True
    receipts: list[int] = []

    class Store:
        head: Snapshot | None = None

        async def load(self, run_key: str) -> Snapshot | None:
            return self.head

        async def save(self, run_key: str, expected_revision: int, snapshot: Snapshot) -> int:
            assert expected_revision == (self.head["revision"] if self.head else 0)
            # At width one, the first result and second launch are already committed.
            if interrupt and len(receipts) == 2:
                raise OSError("lost host")
            self.head = snapshot
            return snapshot["revision"]

    store = Store()

    async def discover(_: Context) -> list[int]:
        nonlocal discoveries
        discoveries += 1
        return [1, 2, 3]

    def child(n: int) -> Task[int]:
        async def work(_: Context) -> int:
            receipts.append(n)
            return n
        return Task(f"unit-{n}", work)

    async def execute(recovery: Recovery | None = None) -> dict[str, int]:
        async with Session(binary) as session:
            source = Task("discover", discover)
            leaves = expand("scan", source, lambda units: [child(n) for n in units])
            durable = Durability("scan", "v1", "job", store, recovery=recovery)
            run = await session.start([source, leaves], durable=durable)
            return (await run.result()).output(leaves)

    try:
        await execute()
    except PersistenceError:
        interrupt = False
    else:
        raise AssertionError("Expected an interrupted save")
    assert len(receipts) == 2
    try:
        await execute()
    except UncertainAttempt as error:
        assert error.attempt["task"] == f"unit-{receipts[1]}"
        values = await execute(Recovery.complete(error, receipts[1]))
        assert values == {"unit-1": 1, "unit-2": 2, "unit-3": 3}
    else:
        raise AssertionError("Expected an uncertain child")
    assert sorted(receipts) == [1, 2, 3] and discoveries == 1
    print(f"resume discoveries={discoveries} leaves={len(receipts)}")


async def main() -> None:
    for width in (1, 4):
        await schedule(width)
    for width in (1, 4):
        async with Session(binary, lanes={"default": width}) as session:
            for size in (32, 320):
                await scan(session, width, size)
            if width == 4:
                await scan(session, width, 32, cancel=True)
    await resume()


if __name__ == "__main__":
    asyncio.run(main())
