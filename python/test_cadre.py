import asyncio
import os
import unittest
import weakref
from pathlib import Path
from unittest.mock import patch

from cadre import (Attempt, BranchResult, Checkout, CompletedAttempt, Context, LoopResult, LoopState,
                   Outputs, RuntimeFailure, Session, Task, VerificationLoop, WorkspaceCancelled,
                   agent_task, branch, chain, command_task, expand, loop, map, task)

ROOT = Path(__file__).resolve().parents[1]
BINARY = str(ROOT / "target/debug/cadre-runtime")
PEER = str(ROOT / "tests/fixtures/peer.py")


class SessionTests(unittest.IsolatedAsyncioTestCase):
    async def test_plan_checks_verification_lanes(self) -> None:
        async def unused(_: Context) -> None:
            self.fail("planning ran a callback")

        body = task("check", unused)
        async with Session(runtime=BINARY) as session:
            with self.assertRaisesRegex(RuntimeError, "unknown repair lane"):
                await session.plan([body], loops=[VerificationLoop(body, "fix", unused, 2, "missing")])

    async def test_session_limits_cover_dynamic_children(self) -> None:
        async def seed(_: Context) -> list[int]:
            return [1, 2]

        both = asyncio.Barrier(2)

        async def item(n: int, index: int, ctx: Context) -> int:
            await asyncio.wait_for(both.wait(), timeout=5)
            return n

        source = task("seed", seed)
        items = map("items", source, item, lane="work")
        async with Session(runtime=BINARY, lanes={"work": 2}, limits={"maxTasks": 3}) as session:
            with self.assertRaisesRegex(RuntimeError, "expansion limit"):
                await (await session.start([source, items])).result()
        async with Session(runtime=BINARY, lanes={"work": 300}, limits={"maxCallbacks": 300}) as session:
            self.assertEqual((await (await session.start([source, items])).result()).output(items), [1, 2])
        with self.assertRaises(RuntimeFailure):
            async with Session(runtime=BINARY, limits={"maxProcesses": 0}):
                self.fail("zero process capacity")

    async def test_chain_preserves_dependencies_and_original_typed_references(self) -> None:
        async def seed(_: Context) -> int:
            return 4

        a, b = task("a", seed), task("b", seed)

        async def add(ctx: Context) -> int:
            return ctx.output(a) + ctx.output(b)

        total = task("total", add, [a])

        async def describe(ctx: Context) -> str:
            return str(ctx.output(total))

        end = task("end", describe, [total])
        tasks = chain(a, b, total, end)
        async with Session(runtime=BINARY) as session:
            run = await session.start(tasks)
            outputs = await run.result()
            self.assertEqual(outputs.output(total), 8)
            chained_total: int = outputs.output(tasks[2])
            self.assertEqual(chained_total, 8)
            self.assertEqual(outputs.output(end), "8")
            self.assertEqual(total.dependencies, (a,))
            with self.assertRaises(KeyError):
                outputs.output(task("total", seed))

    async def test_branch_planning_selection_skip_and_empty_case(self) -> None:
        selections: list[object] = []
        attempts: list[Attempt] = []

        async def before(attempt: Attempt) -> None:
            attempts.append(attempt)

        async def nothing(_: Context) -> None:
            pass

        async with Session(runtime=BINARY, on_before_attempt=before) as session:
            for choice, expected in [(True, BranchResult("then", {"local": None})),
                                     (False, BranchResult("else", {})), (None, BranchResult(None, {}))]:
                def select(_: Outputs) -> bool | None:
                    selections.append(choice)
                    return choice

                local = task("local", nothing)
                group = branch("group", select, {"then": [local], "else": []})
                await session.plan([group])
                run = await session.start([group])
                outputs = await run.result()
                self.assertEqual(outputs.output(group), expected)
                with self.assertRaises(KeyError):
                    outputs.output(local)
        self.assertEqual(selections, [True, False, None])
        self.assertEqual([a.task for a in attempts], ["local"])
        self.assertGreater(attempts[0].scope, 0)

    async def test_nested_controls_and_expansions_reuse_local_ids_at_width_one(self) -> None:
        value = object()
        calls: list[tuple[str, int]] = []
        scopes: set[int] = set()

        async def seed(_: Context) -> object:
            return value

        source = task("source", seed)

        def body(state: LoopState) -> list[Task[BranchResult]]:
            self.assertIs(state.output(source), value)
            self.assertEqual(state.previous is None, state.iteration == 1)

            async def local(ctx: Context) -> object:
                scopes.add(ctx.attempt.scope)
                self.assertIs(ctx.attempt.context, value)
                self.assertEqual(ctx.attempt.iteration, state.iteration)
                return ctx.output(source)

            manifest = task("local", local, [source])
            nested = expand("nested", manifest, lambda _: [task("leaf", seed)])
            return [branch("choose", lambda out: out.output(source) is value,
                           {"then": [manifest, nested]}, [source])]

        def before(state: LoopState) -> bool:
            calls.append(("while", state.iteration))
            return True

        def after(state: LoopState) -> bool:
            calls.append(("until", state.iteration))
            self.assertEqual(state.previous, {"choose": BranchResult("then", {"local": value,
                                                                              "nested": {"leaf": value}})})
            return state.iteration == 2

        rounds = loop("rounds", body, dependencies=[source], max_iterations=2,
                      while_=before, until=after, require_convergence=True)
        selected = branch("choose", lambda _: "go", {"go": [rounds]}, [source])

        async def consume(ctx: Context) -> object:
            return ctx.output(selected).outputs["rounds"]

        result = task("local", consume, [selected])
        async with asyncio.timeout(5), Session(runtime=BINARY) as session:
            run = await session.start([source, selected, result], context=value)
            outcome = (await run.result()).output(result)
            self.assertIsInstance(outcome, LoopResult)
            assert isinstance(outcome, LoopResult)
            self.assertEqual(outcome.reason, "until")
            self.assertEqual(len(outcome.iterations), 2)
        self.assertEqual(len(scopes), 2)
        self.assertEqual(calls, [("while", 1), ("until", 1), ("while", 2), ("until", 2)])

    async def test_loop_zero_iterations_exhaustion_and_required_convergence(self) -> None:
        stopped = loop("stopped", [], max_iterations=2, while_=lambda _: False)
        exhausted = loop("exhausted", [], max_iterations=2)
        required = loop("required", [], max_iterations=1, require_convergence=True)
        async with asyncio.timeout(5), Session(runtime=BINARY) as session:
            run = await session.start([stopped, exhausted])
            outputs = await run.result()
            self.assertEqual(outputs.output(stopped), LoopResult([], "while"))
            self.assertEqual(outputs.output(exhausted), LoopResult([{}, {}], "exhausted"))
            failed = await session.start([required])
            with self.assertRaises(RuntimeError):
                await failed.result()

    async def test_loop_recovers_only_with_another_round_and_preserves_causes(self) -> None:
        cause = ValueError("body failed")
        repair_error = ValueError("repair failed")
        repairs: list[BaseException] = []

        async def seed(_: Context) -> int:
            return 3

        source = task("recover", seed)

        async def work(ctx: Context) -> int:
            if ctx.attempt.iteration == 1:
                raise cause
            return ctx.attempt.iteration

        async def recover(ctx: Context, error: BaseException) -> None:
            self.assertEqual(ctx.attempt.task, "recover1")
            self.assertEqual(ctx.output(source), 3)
            repairs.append(error)
            if len(repairs) == 2:
                raise repair_error

        body = [task("work", work)]
        group = loop("try", body, dependencies=[source], max_iterations=2, recover=recover, until=lambda _: True)
        last = loop("last", body, max_iterations=1, recover=recover)
        async with asyncio.timeout(5), Session(runtime=BINARY) as session:
            run = await session.start([source, group])
            self.assertEqual((await run.result()).output(group), LoopResult([{"work": 2}], "until"))
            for control, expected in [(last, cause), (group, repair_error)]:
                run = await session.start([source, control])
                with self.assertRaises(RuntimeError) as failure:
                    await run.result()
                self.assertIs(failure.exception.__cause__, expected)
        self.assertEqual(repairs, [cause, cause])

    async def test_loop_never_recovers_from_approval_failure(self) -> None:
        denied = ValueError("denied")
        calls: list[str] = []

        async def before(attempt: Attempt) -> None:
            calls.append(attempt.task)
            raise denied

        async def work(_: Context) -> None:
            self.fail("unapproved callback")

        group = loop("try", [task("work", work)], max_iterations=2, recover=lambda ctx, _: work(ctx))
        async with Session(runtime=BINARY, on_before_attempt=before) as session:
            run = await session.start([group])
            with self.assertRaises(RuntimeError) as failed:
                await run.result()
            self.assertIs(failed.exception.__cause__, denied)
        self.assertEqual(calls, ["work"])

    async def test_control_builder_errors_fail_only_the_affected_run(self) -> None:
        cause = ValueError("private detail")

        def fail(_: Outputs) -> str:
            raise cause

        async with Session(runtime=BINARY) as session:
            for control in [branch("bad", fail, {}), loop("bad", [], max_iterations=1, until=lambda s: bool(fail(s)))]:
                run = await session.start([control])
                with self.assertRaises(RuntimeError) as failed:
                    await run.result()
                self.assertIs(failed.exception.__cause__, cause)
                self.assertNotIn("private detail", str(failed.exception))
            unknown = await session.start([branch("bad", lambda _: "missing", {})])
            with self.assertRaises(RuntimeError) as failed:
                await unknown.result()
            self.assertIsInstance(failed.exception.__cause__, ValueError)
            await (await session.start([branch("ok", lambda _: None, {})])).result()

    async def test_map_scopes_order_duplicate_items_empty_and_failure(self) -> None:
        items = ["same"] * 12
        release = [asyncio.Event() for _ in items]
        release[-1].set()
        order: list[int] = []
        cause = ValueError("item")

        async def discover(_: Context) -> list[str]:
            return items

        source = task("0", discover)

        async def work(item: str, index: int, ctx: Context) -> int:
            self.assertIs(ctx.output(source), items)
            self.assertEqual(item, "same")
            await release[index].wait()
            order.append(index)
            if index:
                release[index - 1].set()
            return index

        async def broken(item: str, index: int, ctx: Context) -> int:
            raise cause

        mapped = map("1", source, work)
        async with asyncio.timeout(5), Session(runtime=BINARY, lanes={"default": len(items)}) as session:
            run = await session.start([source, mapped])
            self.assertEqual((await run.result()).output(mapped), list(range(len(items))))
            self.assertEqual(order, list(reversed(range(len(items)))))
            run = await session.start([source, map("failed", source, broken)])
            with self.assertRaises(RuntimeError) as failed:
                await run.result()
            self.assertIs(failed.exception.__cause__, cause)
            items.clear()
            run = await session.start([source, mapped])
            self.assertEqual((await run.result()).output(mapped), [])

    async def test_launch_helpers_preserve_local_runtime_failure(self) -> None:
        command = command_task("command", {"program": "not-authorized"})
        agent = agent_task("agent", {"program": "not-authorized"}, {"prompt": "hello"})
        async with Session(runtime=BINARY) as session:
            for child in (command, agent):
                run = await session.start([branch("scoped", lambda _: True, {"then": [child]})])
                with self.assertRaises(RuntimeError) as failed:
                    await run.result()
                self.assertIsInstance(failed.exception.__cause__, RuntimeFailure)

    async def test_native_identity_none_and_absent_output(self) -> None:
        native = object()

        async def produce(_: Context) -> object:
            return native

        async def nothing(_: Context) -> None:
            return None

        a = Task("__proto__", produce)
        b = Task("iter-2/\nλ", nothing)
        unrelated = Task("elsewhere", produce)

        async def consume(ctx: Context) -> object:
            self.assertIs(ctx.output(a), native)
            self.assertIsNone(ctx.output(b))
            with self.assertRaises(KeyError):
                ctx.output(unrelated)
            return ctx.output(a)

        use = Task("use", consume, (a, b))
        async with Session(runtime=BINARY) as session:
            run = await session.start([use, unrelated, b, a])
            self.assertIs((await run.result()).output(use), native)

    async def test_nested_and_empty_expansions_preserve_native_values_in_either_completion_order(self) -> None:
        native = {"__proto__": object(), "a/λ": object()}
        before: dict[str, str | None] = {}
        completed: dict[str, str | None] = {}

        async def on_before(event: Attempt) -> None:
            before[event.task] = event.parent_expansion

        async def on_completed(event: CompletedAttempt) -> None:
            completed[event.task] = event.parent_expansion

        async def discover(_: Context) -> dict[str, object]:
            return native

        source = Task("source", discover)

        async with asyncio.timeout(5), Session(runtime=BINARY, on_before_attempt=on_before,
                                               on_attempt_completed=on_completed) as session:
            for first in native:
                before.clear()
                completed.clear()
                order: list[str] = []

                def build(manifest: dict[str, object]) -> list[Task[dict[str, object]]]:
                    async def prepare(ctx: Context) -> dict[str, object]:
                        self.assertEqual(ctx.attempt.parent_expansion, "outer")
                        self.assertIs(ctx.output(source), manifest)
                        return manifest

                    def leaf(key: str, value: object) -> Task[object]:
                        async def work(ctx: Context) -> object:
                            self.assertEqual(ctx.attempt.parent_expansion, "inner")
                            order.append(key)
                            return value

                        return Task(key, work, weight=2 if key == first else 1)

                    seed = Task("seed", prepare, (source,))
                    inner = expand("inner", seed, lambda entries: [leaf(k, v) for k, v in entries.items()])
                    empty = expand("empty", seed, lambda _: [])
                    return [inner, empty, seed]

                outer = expand("outer", source, build)

                async def consume(ctx: Context) -> dict[str, dict[str, object]]:
                    return ctx.output(outer)

                use = Task("use", consume, (outer,))
                run = await session.start([source, outer, use])
                result = (await run.result()).output(use)
                parents = {"source": None, "seed": "outer", "__proto__": "inner", "a/λ": "inner", "use": None}
                self.assertEqual(before, parents)
                self.assertEqual(completed, parents)
                self.assertEqual(order[0], first)
                self.assertEqual(result, {"seed": native, "inner": native, "empty": {}})

    async def test_throwing_expansion_builder_fails_only_its_run_and_preserves_local_cause(self) -> None:
        cause = ValueError("private detail")

        async def discover(_: Context) -> str:
            return "ok"

        def broken(_: str) -> list[Task[str]]:
            raise cause

        async with asyncio.timeout(5), Session(runtime=BINARY) as session:
            source = Task("source", discover)
            run = await session.start([source, expand("broken", source, broken)])
            with self.assertRaises(RuntimeError) as failed:
                await run.result()
            self.assertIs(failed.exception.__cause__, cause)
            self.assertNotIn("private detail", str(failed.exception))
            self.assertEqual(await session.run_slot(discover), "ok")

    async def test_unencodable_and_oversize_builds_fail_only_their_runs(self) -> None:
        async def discover(_: Context) -> str:
            return "ok"

        source = Task("source", discover)
        async with asyncio.timeout(5), Session(runtime=BINARY,
                                               policy={"root": str(ROOT / "tests"), "maxResultBytes": 4096}) as session:
            for child, error in [
                (Task("\ud800", discover), UnicodeEncodeError),
                (Task("leaf", discover, output_schema={"const": "x" * session._limits["logicalBytes"]}), ValueError),
            ]:
                run = await session.start([source, expand("group", source, lambda _: [child])])
                with self.assertRaises(RuntimeError) as failed:
                    await run.result()
                self.assertIsInstance(failed.exception.__cause__, error)
                self.assertEqual(await session.run_slot(discover), "ok")

    async def test_pausing_expansion_lets_siblings_settle_but_withholds_new_grants_until_resume(self) -> None:
        entered, release, resumed = asyncio.Event(), asyncio.Event(), asyncio.Event()
        order: list[str] = []

        async def discover(_: Context) -> None:
            pass

        async def first(_: Context) -> None:
            await release.wait()
            order.append("a")

        async def sibling(_: Context) -> None:
            entered.set()
            await resumed.wait()
            order.append("b")

        async def following(_: Context) -> None:
            order.append("next")
            resumed.set()

        async def other(_: Context) -> None:
            order.append("other")

        def build(_: None) -> list[Task[None]]:
            a = Task("a", first)
            return [a, Task("b", sibling), Task("next", following, (a,))]

        async with asyncio.timeout(5), Session(runtime=BINARY, lanes={"default": 2}) as session:
            source = Task("source", discover)
            run = await session.start([source, expand("group", source, build)])
            await entered.wait()
            await run.pause()
            release.set()
            await session.run_slot(other, priority=-1)
            self.assertEqual(order, ["a", "other"])
            await run.resume()
            await run.result()
            self.assertEqual(order, ["a", "other", "next", "b"])

    async def test_cancelled_expansion_drains_late_child_results_without_dispatching_join_consumer(self) -> None:
        entered = asyncio.Event()
        active = settled = 0
        consumed = False

        async def discover(_: Context) -> list[str]:
            return ["a", "b"]

        async def work(_: Context) -> int:
            nonlocal active, settled
            active += 1
            if active == 2:
                entered.set()
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                settled += 1
            return settled

        async def consume(_: Context) -> None:
            nonlocal consumed
            consumed = True

        async with asyncio.timeout(5), Session(runtime=BINARY, lanes={"default": 2}) as session:
            source = Task("source", discover)
            group = expand("group", source, lambda ids: [Task(key, work) for key in ids])
            run = await session.start([source, group, Task("use", consume, (group,))])
            await entered.wait()
            await run.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await run.result()
            self.assertEqual(settled, 2)
            self.assertFalse(consumed)

    async def test_graph_rejection_and_callback_error_preserve_cause(self) -> None:
        cause = ValueError("bad")

        async def fail(_: Context) -> None:
            raise cause

        producer = Task("fail", fail)
        consumer = Task("consumer", fail, (producer,))
        async with Session(runtime=BINARY) as session:
            with self.assertRaises(RuntimeFailure) as rejected:
                await session.start([consumer])
            self.assertEqual(rejected.exception.problem["code"], "REJECTED")
            with self.assertRaisesRegex(RuntimeFailure, "task IDs"):
                await session.start([Task("λ" * 33000, fail)])
            run = await session.start([producer, consumer])
            with self.assertRaises(RuntimeError) as failed:
                await run.result()
            self.assertIs(failed.exception.__cause__, cause)

    async def test_native_cancellation_drains_before_next_grant(self) -> None:
        entered = asyncio.Event()
        cleaning = asyncio.Event()
        release = asyncio.Event()
        order: list[str] = []

        async def slow(_: Context) -> None:
            entered.set()
            try:
                await asyncio.Event().wait()
            finally:
                cleaning.set()
                await release.wait()
                order.append("settled")

        async def following(_: Context) -> None:
            order.append("next")

        async with Session(runtime=BINARY) as session:
            run = await session.start([Task("slow", slow)])
            await entered.wait()
            waiter = asyncio.create_task(run.result())
            asyncio.get_running_loop().call_soon(waiter.cancel)
            await cleaning.wait()
            waiter.cancel()
            next_run = await session.start([Task("next", following)])
            self.assertFalse(waiter.done())
            release.set()
            with self.assertRaises(asyncio.CancelledError):
                await waiter
            await next_run.result()
        self.assertEqual(order, ["settled", "next"])

    async def test_repeated_cancellation_drains_start_and_process_rejection_alongside_other_work(self) -> None:
        async def block(_: Context) -> None:
            await asyncio.Event().wait()

        async def survive(_: Context) -> str:
            return "unaffected"

        async with asyncio.timeout(5), Session(runtime=BINARY) as session:
            starting = asyncio.create_task(session.start([Task("block", block)]))
            rejected = asyncio.create_task(session.exec({"program": "/usr/bin/true"}))
            other = asyncio.create_task(session.run_slot(survive))
            # Let both requests enqueue, then interrupt their in-flight waits twice.
            for _ in range(2):
                await asyncio.sleep(0)
                starting.cancel()
                rejected.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await starting
            with self.assertRaises(RuntimeFailure) as failure:
                await rejected
            self.assertEqual(failure.exception.problem["code"], "NOT_AUTHORIZED")
            self.assertEqual(await other, "unaffected")

    async def test_direct_leaves_share_graph_ranking_and_cancellation_but_not_other_lanes(self) -> None:
        release = asyncio.Event()
        order: list[str] = []
        native = object()

        async def hold(_: Context) -> None:
            await release.wait()

        def record(name: str):
            async def work(_: Context) -> None:
                order.append(name)
            return work

        async def git(_: Context) -> object:
            return native

        async with asyncio.timeout(5), Session(runtime=BINARY, lanes={"work": 1, "git": 1}) as session:
            held = await session.start([Task("hold", hold, lane="work")])
            start = Task("start", record("start"), lane="work", weight=2)
            end = Task("end", record("end"), (start,), lane="work")
            self.assertEqual(await session.plan([end, start]),
                             {"order": ["start", "end"], "tails": {"start": 3, "end": 1}})
            graph = await session.start([end, start])
            direct = asyncio.create_task(session.run_slot(record("heavy"), lane="work", weight=4))
            urgent = asyncio.create_task(session.run_slot(record("urgent"), lane="work", priority=1))
            dropped = asyncio.create_task(session.run_slot(record("cancelled"), lane="work"))
            self.assertIs(await session.run_slot(git, lane="git"), native)
            dropped.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await dropped
            self.assertEqual(order, [])
            release.set()
            await asyncio.gather(held.result(), graph.result(), direct, urgent)
            self.assertEqual(order, ["urgent", "heavy", "start", "end"])

    async def test_cancellation_drains_both_siblings_without_cancelling_a_competing_handle(self) -> None:
        entered, cleaning, release = asyncio.Event(), asyncio.Event(), asyncio.Event()
        active = aborted = settled = 0

        async def sibling(_: Context) -> None:
            nonlocal active, aborted, settled
            active += 1
            if active == 2:
                entered.set()
            try:
                await asyncio.Event().wait()
            finally:
                aborted += 1
                if aborted == 2:
                    cleaning.set()
                await release.wait()
                settled += 1

        async def survivor(_: Context) -> str:
            await cleaning.wait()
            return "unaffected"

        async with asyncio.timeout(5), Session(runtime=BINARY, lanes={"default": 3}) as session:
            run = await session.start([Task("a", sibling), Task("b", sibling)])
            await entered.wait()
            other = asyncio.create_task(session.run_slot(survivor))
            cancelled = asyncio.create_task(run.cancel())
            self.assertEqual(await other, "unaffected")
            self.assertFalse(cancelled.done())
            release.set()
            await cancelled
            self.assertEqual(settled, 2)
            with self.assertRaises(asyncio.CancelledError):
                await run.result()

    async def test_close_signals_active_and_settles_waiter(self) -> None:
        entered = asyncio.Event()
        aborted = asyncio.Event()

        async def work(_: Context) -> None:
            self.assertFalse(entered.is_set())
            entered.set()
            try:
                await asyncio.Event().wait()
            finally:
                aborted.set()

        async with Session(runtime=BINARY) as session:
            active = await session.start([Task("active", work)])
            await entered.wait()
            waiting = await session.start([Task("waiting", work)])
            await session.aclose()
            await aborted.wait()
            for run in [active, waiting]:
                with self.assertRaises(asyncio.CancelledError):
                    await run.result()
            with self.assertRaisesRegex(RuntimeError, "closing"):
                await session.start([])

    async def test_close_drains_started_completion(self) -> None:
        entered, release, saved = asyncio.Event(), asyncio.Event(), asyncio.Event()

        async def completed(_: CompletedAttempt) -> None:
            entered.set()
            await release.wait()
            saved.set()

        async def work(_: Context) -> int:
            return 1

        async with asyncio.timeout(5), Session(runtime=BINARY, on_attempt_completed=completed) as session:
            run = await session.start([Task("work", work)])
            await entered.wait()
            asyncio.get_running_loop().call_later(0.05, release.set)
        self.assertTrue(saved.is_set())
        with self.assertRaises(asyncio.CancelledError):
            await run.result()

    async def test_incompatible_hello(self) -> None:
        with patch.dict(os.environ, CADRE_TEST_BAD_VERSION="1"):
            with self.assertRaisesRegex(RuntimeError, "Incompatible"):
                async with Session(runtime=PEER):
                    self.fail("admitted incompatible runtime")

    async def test_death_rejects_admitted_and_pending_runs(self) -> None:
        async def unused(_: Context) -> None:
            self.fail("no invocation")

        async with Session(runtime=PEER) as session:
            work = Task("unused", unused)
            admitted = await session.start([work])
            with self.assertRaisesRegex(RuntimeError, "peer stopped") as pending:
                await session.start([work])
            self.assertLess(len(str(pending.exception)), 4200)
            with self.assertRaisesRegex(RuntimeError, "peer stopped"):
                await admitted.result()

    async def test_negotiated_stream_limits(self) -> None:
        async with Session(runtime=PEER) as session:
            self.assertEqual((await session.exec({"program": "fragmented"})).stdout, b"abc")
        async with Session(runtime=PEER) as session:
            with self.assertRaisesRegex(RuntimeError, "Invalid output chunk"):
                await session.exec({"program": "oversized"})

    async def test_slow_reader_backpressures_admissions_without_interleaving_transfers(self) -> None:
        async def unused(_: Context) -> None:
            self.fail("no invocation")

        async with asyncio.timeout(5), Session(runtime=PEER) as session:
            bulk = asyncio.create_task(session.plan([Task("λ" * 500000, unused)]))
            await asyncio.sleep(0)
            later = asyncio.create_task(session.plan([Task("x" * 600000, unused)]))
            await asyncio.sleep(0)
            with self.assertRaisesRegex(RuntimeFailure, "TIMED_OUT"):
                await session.exec({"program": "never", "timeoutMs": 5})
            cancelled = asyncio.create_task(session.exec({"program": "never"}))
            await asyncio.sleep(0)
            cancelled.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await cancelled
            self.assertEqual((await bulk)["order"], ["received"])
            self.assertEqual((await later)["order"], ["received"])

    async def test_bursts_above_the_negotiated_window_wait_without_losing_handles(self) -> None:
        async def worker(i: int) -> int:
            async def run(_: Context) -> int:
                return i

            return await session.run_slot(run)

        async with Session(runtime=BINARY, limits={"maxCallbacks": 2, "maxProcesses": 1}) as session:
            self.assertEqual(await asyncio.gather(*(worker(i) for i in range(200))), list(range(200)))

    async def test_stalled_request_writer_fails_pending_work_without_close(self) -> None:
        async def unused(_: Context) -> None:
            self.fail("no invocation")

        with patch.dict(os.environ, CADRE_TEST_STALL="1"):
            async with asyncio.timeout(10), Session(runtime=PEER) as session:
                with self.assertRaisesRegex(TimeoutError, "writer stalled"):
                    await session.plan([Task("x" * 1000000, unused)])

    async def test_cancelled_checkout_releases_allocated_lease_before_callback_settles(self) -> None:
        delivered = False

        async def acquire(ctx: Context) -> None:
            nonlocal delivered
            await ctx.workspace.private_checkout("abc")
            delivered = True

        async with asyncio.timeout(5), Session(runtime=PEER) as session:
            run = await session.start([Task("acquire", acquire)])
            with self.assertRaises(asyncio.CancelledError):
                await run.result()
            self.assertFalse(delivered)

    async def test_close_ack_is_not_a_successful_exit(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "Runtime exited"):
            async with Session(runtime=PEER):
                pass

    async def test_cancellation_after_git_mutation_preserves_the_committed_head(self) -> None:
        async with asyncio.timeout(5), Session(runtime=PEER) as session:
            lease = Checkout("fix", "abc", "abc", False, "held")
            commit = asyncio.create_task(session.use(lease).commit("edit", expected_head="abc"))
            await asyncio.sleep(0)
            commit.cancel()
            with self.assertRaises(WorkspaceCancelled) as interrupted:
                await commit
            self.assertEqual(interrupted.exception.checkout.head, "def")

    async def test_typed_verification_ignores_repair_returns_and_preserves_causes(self) -> None:
        calls: list[str] = []

        async def verify(ctx: Context) -> str:
            calls.append(f"verify:{ctx.attempt.iteration}")
            await ctx.check([], policies=[{"name": "guard", "failure": "missing" if ctx.attempt.iteration == 1 else None}])
            return f"head-{ctx.attempt.iteration}"

        async def repair(ctx: Context) -> object:
            calls.append(f"repair:{ctx.attempt.iteration}")
            self.assertEqual(ctx.failures[0]["reason"], "missing")
            return object()

        body = Task("verify", verify, output_schema={"type": "string"})

        async def publish(ctx: Context) -> str:
            return ctx.output(body)

        consumer = Task("publish", publish, (body,))
        cause = ValueError("cannot repair")

        async def broken(_: Context) -> None:
            raise cause

        async def reusable(_: Context) -> str:
            return "ok"

        async with asyncio.timeout(5), Session(runtime=BINARY, policy={"root": str(ROOT / "tests")}) as session:
            legacy = Task("repair", reusable, output_schema={"type": "string"})
            with self.assertRaises(TypeError):
                loop = VerificationLoop(body, "repair", legacy, 2)  # pyright: ignore[reportArgumentType]
                await session.start([body], loops=[loop])
            self.assertEqual(calls, [])
            loop = VerificationLoop(body, "repair", repair, 2)
            run = await session.start([body, consumer], loops=[loop])
            self.assertEqual((await run.result()).output(consumer), "head-2")
            self.assertEqual(calls, ["verify:1", "repair:1", "verify:2"])
            failed = await session.start([body], loops=[VerificationLoop(body, "broken", broken, 2)])
            with self.assertRaises(RuntimeError) as error:
                await failed.result()
            self.assertIs(error.exception.__cause__, cause)
            self.assertEqual(await session.run_slot(reusable), "ok")

    async def test_discarded_verification_output_is_released_before_repair(self) -> None:
        class Candidate:
            pass

        refs: list[weakref.ReferenceType[Candidate]] = []

        async def verify(ctx: Context) -> Candidate:
            await ctx.check([], policies=[{"name": "check", "failure": None if refs else "retry"}])
            value = Candidate()
            refs.append(weakref.ref(value))
            return value

        async def repair(_: Context) -> None:
            self.assertIsNone(refs[0]())

        async def completed(_: CompletedAttempt) -> None:
            pass

        async with Session(runtime=BINARY, policy={"root": str(ROOT / "tests")},
                           on_attempt_completed=completed) as session:
            body = Task("verify", verify)
            run = await session.start([body], loops=[VerificationLoop(body, "repair", repair, 2)])
            self.assertIs((await run.result()).output(body), refs[1]())

    async def test_bad_values_fail_before_consumers(self) -> None:
        cycle: list[object] = []
        cycle.append(cycle)
        consumed = False

        async def consume(_: Context) -> None:
            nonlocal consumed
            consumed = True

        async with Session(runtime=BINARY) as session:
            for value in [cycle, {1: "key"}, float("nan"), float("inf"), 2**53, object(), (1, 2)]:
                async def produce(_: Context) -> object:
                    return value

                first = Task("first", produce, output_schema={})
                run = await session.start([first, Task("use", consume, (first,))])
                with self.assertRaisesRegex(RuntimeError, "Callback first failed"):
                    await run.result()
        self.assertFalse(consumed)

    async def test_cancelled_sibling_cleanup_cannot_replace_failing_callback_cause(self) -> None:
        entered = asyncio.Event()
        cause = ValueError("original failure")

        async def fail(_: Context) -> None:
            await entered.wait()
            raise cause

        async def sibling(_: Context) -> None:
            entered.set()
            try:
                await asyncio.Event().wait()
            finally:
                raise ValueError("cleanup failed")

        async with asyncio.timeout(5), Session(runtime=BINARY, lanes={"default": 2}) as session:
            tasks = [Task("fail", fail), Task("sibling", sibling)]
            run = await session.start(tasks)
            with self.assertRaises(RuntimeError) as failure:
                await run.result()
            self.assertIs(failure.exception.__cause__, cause)

    async def test_hooks_gate_attempts_and_dependents_without_blocking_other_runs(self) -> None:
        entered, release, pending, publish = (asyncio.Event() for _ in range(4))
        native = object()
        calls = []

        async def before(event: Attempt) -> None:
            if event.task == "a":
                entered.set()
                await release.wait()

        async def completed(event: CompletedAttempt) -> None:
            if event.task == "a":
                self.assertIs(event.output, native)
                pending.set()
                await publish.wait()

        async def work(ctx: Context) -> object:
            calls.append(ctx.attempt.task)
            return native

        async with asyncio.timeout(5), Session(runtime=BINARY, lanes={"default": 2},
                                               on_before_attempt=before, on_attempt_completed=completed) as session:
            a = Task("a", work)
            b = Task("b", work, (a,))
            run = await session.start([a, b])
            await entered.wait()
            self.assertFalse(calls)
            release.set()
            await pending.wait()
            self.assertIs(await session.run_slot(work), native)
            self.assertEqual(calls, ["a", "slot"])
            publish.set()
            self.assertIs((await run.result()).output(b), native)
            self.assertEqual(calls, ["a", "slot", "b"])

    async def test_concurrent_runs_keep_application_identity(self) -> None:
        started, completed = {}, {}

        async def before(event: Attempt) -> None:
            started[event.invocation] = event.context

        async def after(event: CompletedAttempt) -> None:
            completed[event.invocation] = event.context

        async def work(ctx: Context) -> Attempt:
            return ctx.attempt

        async with Session(runtime=BINARY, lanes={"default": 2}, on_before_attempt=before,
                           on_attempt_completed=after) as session:
            task = Task("publish", work)

            async def check(context: object) -> None:
                run = await session.start([task], context=context)
                attempt = (await run.result()).output(task)
                self.assertIs(attempt.context, context)
                self.assertIs(started[attempt.invocation], context)
                self.assertIs(completed[attempt.invocation], context)

            await asyncio.gather(check(object()), check(object()))

    async def test_hook_failure_preserves_cause_and_stops_only_its_run(self) -> None:
        cause = OSError("storage unavailable")
        calls = []

        async def before(event: Attempt) -> None:
            if event.task == "before":
                raise cause

        async def completed(event: CompletedAttempt) -> None:
            calls.append(event.task)
            if event.task == "after":
                raise cause

        async def work(ctx: Context) -> int:
            calls.append("callback:" + ctx.attempt.task)
            return 42

        async with asyncio.timeout(5), Session(runtime=BINARY, on_before_attempt=before,
                                               on_attempt_completed=completed) as session:
            for name in ("before", "after", "invalid"):
                a = Task(name, work, output_schema={"type": "string" if name == "invalid" else "number"})
                run = await session.start([a, Task("consumer", work, (a,))])
                with self.assertRaises(RuntimeError) as error:
                    await run.result()
                if name == "invalid":
                    self.assertEqual(str(error.exception), "INVALID_RESULT")
                else:
                    self.assertIs(error.exception.__cause__, cause)
            self.assertEqual(calls, ["callback:after", "after", "callback:invalid"])
            self.assertEqual(await session.run_slot(work), 42)

    async def test_cancel_prevents_entry_when_approval_arrives_in_same_turn(self) -> None:
        entered, release = asyncio.Event(), asyncio.Event()
        called = []

        async def before(_: Attempt) -> None:
            entered.set()
            await release.wait()

        async def publish(_: Context) -> None:
            called.append("published")

        async with asyncio.timeout(5), Session(runtime=BINARY, on_before_attempt=before) as session:
            run = await session.start([Task("publish", publish)])
            await entered.wait()
            asyncio.get_running_loop().call_soon(release.set)
            await run.cancel()
            self.assertEqual(called, [])

    async def test_cancellation_retains_completion_write_failure(self) -> None:
        entered, release = asyncio.Event(), asyncio.Event()
        cause = OSError("write failed")

        async def work(_: Context) -> int:
            return 1

        async def completed(_: CompletedAttempt) -> None:
            entered.set()
            await release.wait()
            raise cause

        async with asyncio.timeout(5), Session(runtime=BINARY, on_attempt_completed=completed) as session:
            run = await session.start([Task("work", work)])
            await entered.wait()
            asyncio.get_running_loop().call_soon(release.set)
            with self.assertRaises(asyncio.CancelledError) as cancelled:
                await run.cancel()
            self.assertIs(cancelled.exception.__cause__, cause)
            self.assertEqual(run.hook_errors, (cause,))

    async def test_cancellation_during_completion_drains_hook_without_running_consumer(self) -> None:
        entered, release = asyncio.Event(), asyncio.Event()
        calls = []
        settled = []

        async def work(ctx: Context) -> None:
            calls.append(ctx.attempt.task)

        async def completed(event: CompletedAttempt) -> None:
            entered.set()
            await release.wait()
            calls.append(f"completed:{event.task}")

        async with asyncio.timeout(5), Session(runtime=BINARY, on_attempt_completed=completed,
                                               on_attempt_settled=settled.append) as session:
            a = Task("a", work)
            run = await session.start([a, Task("consumer", work, (a,))])
            await entered.wait()
            cancelled = asyncio.create_task(run.cancel())
            await asyncio.sleep(0)
            await session.plan([a])
            self.assertFalse(cancelled.done())
            release.set()
            await cancelled
            self.assertEqual(calls, ["a", "completed:a"])
            self.assertEqual([(e.task, e.status) for e in settled], [("a", "cancelled")])
