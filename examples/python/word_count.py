import asyncio

from cadre import Context, Session, Task


async def read(ctx: Context) -> list[str]:
    return ["red blue", "green yellow orange"]


documents = Task("documents", read)


async def words(ctx: Context) -> int:
    return sum(len(doc.split()) for doc in ctx.output(documents))


async def main() -> None:
    count = Task("count", words, (documents,))
    async with Session() as session:
        run = await session.start([documents, count])
        print((await run.result()).output(count))


if __name__ == "__main__":
    asyncio.run(main())
