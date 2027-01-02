import asyncio
import json
import sys
from pathlib import Path

from cadre import Context, Session, Task


async def main(directory: str, executable: str, *args: str) -> None:
    def review(name: str, question: str) -> Task[object]:
        async def ask(ctx: Context) -> object:
            result = await ctx.agent({"program": "/tool", "args": list(args)}, {
                "prompt": f"{question} Proposal: Cache search results for ten minutes.",
                "output": {"mode": "text", "maxBytes": 2048},
            })
            return result.output

        return Task(name, ask)

    speed = review("speed", "What might improve latency?")
    freshness = review("freshness", "When might a user see stale data?")

    async def collect(ctx: Context) -> dict[str, object]:
        return {"speed": ctx.output(speed), "freshness": ctx.output(freshness)}

    report = Task("report", collect, (speed, freshness))
    async with Session(lanes={"default": 2}, policy={
        "root": str(Path(directory).resolve(strict=True)),
        "tool": str(Path(executable).resolve(strict=True)),
    }) as session:
        run = await session.start([speed, freshness, report])
        print(json.dumps((await run.result()).output(report)))


if __name__ == "__main__":
    if len(sys.argv) < 3:
        sys.exit("Usage: python parallel_agents.py ROOT ACP_TOOL [ARG...]")
    asyncio.run(main(*sys.argv[1:]))
