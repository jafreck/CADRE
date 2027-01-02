import asyncio
import os

import cadre


async def scenario(width: int) -> None:
    events: list[str] = []

    async def before(attempt: cadre.Attempt) -> None:
        events.append(f"{attempt.task}:{attempt.iteration}")

    async def files(ctx: cadre.Context) -> list[str]:
        return ["a", "b", "a"] if ctx.attempt.context == "dirty" else []

    async def analyze(file: str, index: int, _: cadre.Context) -> str:
        return f"{file}{index}"

    async def change(ctx: cadre.Context) -> int:
        return ctx.attempt.iteration

    async def check_edit(ctx: cadre.Context) -> bool:
        return ctx.output(edit) == 2

    async def unused(_: cadre.Context) -> None:
        raise AssertionError("unselected case ran")

    async def consume_result(ctx: cadre.Context) -> str:
        choice = ctx.output(select)
        if choice.selected is None:
            assert not choice.outputs
            return "skip"
        assert choice.selected == "edit"
        result = choice.outputs["fix"]
        assert isinstance(result, cadre.LoopResult)
        assert list(result.iterations) == [{"edit": 1, "check": False}, {"edit": 2, "check": True}]
        return result.reason

    discover = cadre.task("discover", files)
    analysis = cadre.map("analysis", discover, analyze)
    edit = cadre.task("edit", change)
    check = cadre.task("check", check_edit)
    fix = cadre.loop("fix", cadre.chain(edit, check), max_iterations=100_000, require_convergence=True,
                     until=lambda state: state.previous is not None and state.previous["check"] is True)
    select = cadre.branch("select", lambda outputs: "edit" if outputs.output(analysis) else None,
                          {"edit": [fix], "unused": [cadre.task("unused", unused)]}, [analysis])
    consume = cadre.task("consume", consume_result, [select])
    graph = [discover, analysis, select, consume]
    async with cadre.Session(runtime=os.environ.get("CADRE_RUNTIME"), lanes={"default": width},
                             on_before_attempt=before) as session:
        await session.plan(graph)
        assert not events
        for context in ("dirty", "clean"):
            run = await session.start(graph, context=context)
            result = await run.result()
            dirty = context == "dirty"
            assert result.output(analysis) == (["a0", "b1", "a2"] if dirty else [])
            assert result.output(consume) == ("until" if dirty else "skip")
            assert events == (["discover:1", "0:1", "1:1", "2:1", "edit:1", "check:1", "edit:2", "check:2", "consume:1"]
                              if dirty else ["discover:1", "consume:1"])
            print(f"width={width} {context} {','.join(events)} -> {result.output(consume)}")
            events.clear()


async def main() -> None:
    for width in (1, 3):
        await scenario(width)


asyncio.run(main())
