import asyncio
import os
import unittest
from pathlib import Path
from unittest.mock import patch

from cadre import wire
from cadre import (Checkout, Context, Durability, PersistenceError, Recovery, RuntimeFailure, Session, Task,
                   UncertainAttempt, VerificationLoop, WorkspaceCancelled, expand)

ROOT = Path(__file__).resolve().parents[1]
BINARY = str(ROOT / "target/debug/cadre-runtime")
PEER = str(ROOT / "tests/peer.py")


class Store:
    current: wire.Snapshot | None = None

    async def load(self, run_key: str) -> wire.Snapshot | None:
        return self.current

    async def save(self, run_key: str, expected_revision: int, snapshot: wire.Snapshot) -> int:
        assert expected_revision == (self.current["revision"] if self.current else 0)
        self.current = snapshot
        return snapshot["revision"]


class SessionTests(unittest.IsolatedAsyncioTestCase):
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

        async def discover(_: Context) -> dict[str, object]:
            return native

        source = Task("source", discover)

        async with asyncio.timeout(5), Session(runtime=BINARY) as session:
            for first in native:
                order: list[str] = []

                def build(manifest: dict[str, object]) -> list[Task[dict[str, object]]]:
                    async def prepare(ctx: Context) -> dict[str, object]:
                        self.assertIs(ctx.output(source), manifest)
                        return manifest

                    def leaf(key: str, value: object) -> Task[object]:
                        async def work(_: Context) -> object:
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
        async with asyncio.timeout(5), Session(runtime=BINARY, snapshot_bytes=4096,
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

    async def test_slow_reader_bounds_admissions_and_drains_transfer_before_close(self) -> None:
        async def unused(_: Context) -> None:
            self.fail("no invocation")

        async with asyncio.timeout(5), Session(runtime=PEER) as session:
            bulk = asyncio.create_task(session.plan([Task("λ" * 500000, unused)]))
            await asyncio.sleep(0)
            with self.assertRaisesRegex(RuntimeError, "request queue full"):
                await session.plan([Task("x" * 600000, unused)])
            await session.aclose()
            self.assertEqual((await bulk)["order"], ["received"])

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
            calls.append(f"verify:{ctx.iteration}")
            await ctx.check([], policies=[{"name": "guard", "failure": "missing" if ctx.iteration == 1 else None}])
            return f"head-{ctx.iteration}"

        async def repair(ctx: Context) -> object:
            calls.append(f"repair:{ctx.iteration}")
            self.assertEqual(ctx.failures[0]["reason"], "missing")
            if cp := ctx.checkpoint:
                self.assertEqual(cp.attempt["task"], "verify")
                self.assertEqual(cp.attempt.get("callback"), "repair")
                self.assertEqual(cp.attempt.get("iteration"), ctx.iteration)
                cp.set_metadata("started", True)
                await cp.flush()
                cp.set_metadata("repaired", True)
            return object()

        body = Task("verify", verify, output_schema={"type": "string"})

        async def publish(ctx: Context) -> str:
            return ctx.output(body)

        consumer = Task("publish", publish, (body,))
        store = Store()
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
            for durable in (None, Durability("demo", "1", "key", store)):
                calls.clear()
                run = await session.start([body, consumer], loops=[loop], durable=durable)
                self.assertEqual((await run.result()).output(consumer), "head-2")
                self.assertEqual(calls, ["verify:1", "repair:1", "verify:2"])
            assert store.current
            self.assertEqual(store.current["metadata"], {"started": True, "repaired": True})
            self.assertEqual(store.current["outputs"], {"verify": "head-2", "publish": "head-2"})
            failed = await session.start([body], loops=[VerificationLoop(body, "broken", broken, 2)])
            with self.assertRaises(RuntimeError) as error:
                await failed.result()
            self.assertIs(error.exception.__cause__, cause)
            self.assertEqual(await session.run_slot(reusable), "ok")

    async def test_durable_expansion_joins_restore_from_leaf_outputs_without_replay(self) -> None:
        calls = 0
        payload = "x" * 2048

        async def discover(_: Context) -> list[str]:
            return ["child"]

        async def work(_: Context) -> str:
            nonlocal calls
            calls += 1
            return payload

        source = Task("source", discover)
        group = expand("group", source, lambda keys: [Task(key, work) for key in keys])
        store = Store()
        durable = Durability("demo", "1", "key", store)
        async with Session(runtime=BINARY, snapshot_bytes=4096) as session:
            for _ in range(2):
                run = await session.start([source, group], durable=durable)
                self.assertEqual((await run.result()).output(group), {"child": payload})
                assert store.current
                self.assertEqual(store.current["outputs"], {"source": ["child"], "child": payload})
        self.assertEqual(calls, 1)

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

                store = Store()
                first = Task("first", produce)
                run = await session.start([first, Task("use", consume, (first,))],
                                          durable=Durability("demo", "1", "key", store))
                with self.assertRaisesRegex(RuntimeError, "Callback first failed"):
                    await run.result()
                assert store.current
                self.assertEqual(store.current.get("failure"), {"task": "first", "message": "Callback first failed"})
        self.assertFalse(consumed)

    async def test_restore_null_invalidate_consumer_and_reject_schema_drift(self) -> None:
        calls: list[str] = []
        store = Store()

        async def build(ctx: Context) -> None:
            calls.append("build")
            assert ctx.checkpoint
            ctx.checkpoint.set_metadata("value", 1)
            await ctx.checkpoint.flush()
            ctx.checkpoint.set_metadata("value", 2)

        built = Task("build", build)

        async def consume(ctx: Context) -> int:
            calls.append("use")
            self.assertIsNone(ctx.output(built))
            assert ctx.checkpoint
            self.assertEqual(ctx.checkpoint.get_metadata("value"), 2)
            return 42

        use = Task("use", consume, (built,))
        async with Session(runtime=BINARY) as session:
            durable = Durability("demo", "1", "key", store)
            first = await session.start([use, built], durable=durable)
            self.assertEqual((await first.result()).output(use), 42)
        async with Session(runtime=BINARY) as session:
            with self.assertRaisesRegex(RuntimeFailure, "version mismatch"):
                await session.start([use, built], durable=Durability("demo", "2", "key", store))
            with self.assertRaisesRegex(RuntimeFailure, "structure"):
                await session.start([built, use], durable=durable)
            assert store.current
            redo = Durability("demo", "1", "key", store, recovery=Recovery.invalidate(use, store.current["revision"]))
            resumed = await session.start([use, built], durable=redo)
            self.assertEqual((await resumed.result()).output(use), 42)
        self.assertEqual(calls, ["build", "use", "use"])

    async def test_failed_flush_cannot_be_swallowed_by_callback(self) -> None:
        class FailingStore(Store):
            async def save(self, run_key: str, expected_revision: int, snapshot: wire.Snapshot) -> int:
                if expected_revision:
                    raise OSError("store unavailable")
                return await super().save(run_key, expected_revision, snapshot)

        async def work(ctx: Context) -> int:
            assert ctx.checkpoint
            try:
                await ctx.checkpoint.flush()
            except (PersistenceError, asyncio.CancelledError):
                return 42
            self.fail("flush reported success")

        async with Session(runtime=BINARY) as session:
            run = await session.start([Task("work", work)],
                                      durable=Durability("demo", "1", "job", FailingStore()))
            with self.assertRaises(PersistenceError) as failure:
                await run.result()
            self.assertIsInstance(failure.exception.__cause__, OSError)

    async def test_repeated_cancel_during_flush_observes_commit_before_propagating(self) -> None:
        saving, release = asyncio.Event(), asyncio.Event()
        callback: asyncio.Future[asyncio.Task[object]] = asyncio.get_running_loop().create_future()

        class BlockingStore(Store):
            async def save(self, run_key: str, expected_revision: int, snapshot: wire.Snapshot) -> int:
                if snapshot["metadata"] and not snapshot["outputs"]:
                    saving.set()
                    await release.wait()
                return await super().save(run_key, expected_revision, snapshot)

        store = BlockingStore()

        async def work(ctx: Context) -> int:
            active = asyncio.current_task()
            assert ctx.checkpoint and active
            callback.set_result(active)
            ctx.checkpoint.set_metadata("key", "value")
            with self.assertRaises(asyncio.CancelledError):
                await ctx.checkpoint.flush()
            assert store.current
            self.assertEqual(store.current["metadata"], {"key": "value"})
            self.assertEqual(ctx.checkpoint.revision, store.current["revision"])
            return ctx.checkpoint.revision

        task = Task("flush", work)
        async with asyncio.timeout(5), Session(runtime=BINARY) as session:
            run = await session.start([task], durable=Durability("demo", "1", "job", store))
            active = await callback
            await saving.wait()
            for _ in range(2):
                active.cancel()
                await asyncio.sleep(0)
            release.set()
            self.assertGreater((await run.result()).output(task), 1)

    async def test_cancelled_sibling_cleanup_cannot_replace_failing_durable_callback_cause(self) -> None:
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
            durable = Durability("demo", "1", "key", Store())
            run = await session.start(tasks, durable=durable)
            with self.assertRaises(RuntimeError) as failure:
                await run.result()
            self.assertIs(failure.exception.__cause__, cause)
            resumed = await session.start(tasks, durable=durable)
            with self.assertRaises(UncertainAttempt) as uncertain:
                await resumed.result()
            self.assertEqual(uncertain.exception.attempt["task"], "sibling")

    async def test_overlapping_flushes_observe_serialized_commits_without_replaying_old_writes(self) -> None:
        entered, saving, requested, committed = (asyncio.Event() for _ in range(4))

        class BlockingStore(Store):
            writing = False

            async def save(self, run_key: str, expected_revision: int, snapshot: wire.Snapshot) -> int:
                assert not self.writing
                self.writing = True
                if snapshot["metadata"].get("shared") == "a":
                    assert not snapshot.get("failure") and len(snapshot["attempts"]) == 2
                    saving.set()
                    await requested.wait()
                revision = await super().save(run_key, expected_revision, snapshot)
                self.writing = False
                return revision

        store = BlockingStore()

        async def first(ctx: Context) -> int:
            assert ctx.checkpoint
            await entered.wait()
            ctx.checkpoint.set_metadata("shared", "a")
            await ctx.checkpoint.flush()
            await committed.wait()
            self.assertEqual(ctx.checkpoint.get_metadata("shared"), "a")
            return ctx.checkpoint.revision

        async def second(ctx: Context) -> int:
            assert ctx.checkpoint
            entered.set()
            await saving.wait()
            self.assertIsNone(ctx.checkpoint.get_metadata("shared"))
            ctx.checkpoint.set_metadata("shared", "b")
            requested.set()
            await ctx.checkpoint.flush()
            assert store.current
            self.assertEqual(store.current["metadata"]["shared"], "b")
            committed.set()
            return ctx.checkpoint.revision

        a, b = Task("a", first), Task("b", second)
        async with asyncio.timeout(5), Session(runtime=BINARY, lanes={"default": 2}) as session:
            run = await session.start([a, b], durable=Durability("demo", "1", "key", store))
            outputs = await run.result()
            self.assertLess(outputs.output(a), outputs.output(b))
            assert store.current
            self.assertEqual(store.current["metadata"]["shared"], "b")

    async def test_deep_decimal_result_round_trips_without_replay(self) -> None:
        durable = Durability("demo", "1", "job", Store())
        value: object = 1.8248425710452698e-127
        for _ in range(48):
            value = [value]
        calls = 0

        async def nested(_: Context) -> object:
            nonlocal calls
            calls += 1
            return value

        task = Task("nested", nested)
        for _ in range(2):
            async with Session(runtime=BINARY) as session:
                run = await session.start([task], durable=durable)
                self.assertEqual((await run.result()).output(task), value)
        self.assertEqual(calls, 1)

    async def test_full_depth_schemas_reload_in_fingerprint_and_expansion(self) -> None:
        schema: dict[str, object] = {"type": "string"}
        for _ in range(47):
            schema = {"items": schema}
        calls = 0

        async def work(_: Context) -> str:
            nonlocal calls
            calls += 1
            return "ok"

        store = Store()
        durable = Durability("demo", "1", "job", store)
        source = Task("source", work, output_schema=schema)
        group = expand("group", source, lambda _: [Task("leaf", work, output_schema=schema)])
        async with Session(runtime=BINARY) as session:
            for _ in range(2):
                run = await session.start([source, group], durable=durable)
                self.assertEqual((await run.result()).output(group), {"leaf": "ok"})
            self.assertEqual(calls, 2)
            assert store.current
            store.current["metadata"]["tooDeep"] = [schema]
            with self.assertRaises(ValueError):
                await session.start([source, group], durable=durable)
            store.current["metadata"]["tooDeep"] = (1, 2)
            with self.assertRaises(TypeError):
                await session.start([source, group], durable=durable)

    async def test_shared_containers_are_independent_in_live_and_restored_portable_values(self) -> None:
        async def produce(ctx: Context) -> list[list[int]]:
            shared = [1]
            if ctx.checkpoint:
                ctx.checkpoint.set_metadata("pair", [shared, shared])
                pair = ctx.checkpoint.get_metadata("pair")
                assert isinstance(pair, list)
                self.assertIsNot(pair[0], pair[1])
            return [shared, shared]

        task = Task("pair", produce, output_schema={"type": "array"})
        durable = Durability("demo", "1", "job", Store())
        async with Session(runtime=BINARY) as session:
            for options in (None, durable, durable):
                run = await session.start([task], durable=options)
                first, second = (await run.result()).output(task)
                first.append(2)
                self.assertEqual(second, [1])
