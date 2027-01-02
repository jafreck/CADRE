import asyncio
import os
import unittest
from pathlib import Path
from unittest.mock import patch

import wire
from cadre import Context, Durability, PersistenceError, Recovery, RuntimeFailure, Session, Task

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
        async with Session(BINARY) as session:
            run = await session.start([use, unrelated, b, a])
            self.assertIs((await run.result()).output(use), native)

    async def test_graph_rejection_and_callback_error_preserve_cause(self) -> None:
        cause = ValueError("bad")

        async def fail(_: Context) -> None:
            raise cause

        producer = Task("fail", fail)
        consumer = Task("consumer", fail, (producer,))
        async with Session(BINARY) as session:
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

        async with Session(BINARY) as session:
            run = await session.start([Task("slow", slow)])
            await entered.wait()
            waiter = asyncio.create_task(run.result())
            asyncio.get_running_loop().call_soon(waiter.cancel)
            await cleaning.wait()
            next_run = await session.start([Task("next", following)])
            self.assertFalse(waiter.done())
            release.set()
            with self.assertRaises(asyncio.CancelledError):
                await waiter
            await next_run.result()
        self.assertEqual(order, ["settled", "next"])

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

        async with Session(BINARY) as session:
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
                async with Session(PEER):
                    self.fail("admitted incompatible runtime")

    async def test_death_rejects_admitted_and_pending_runs(self) -> None:
        async def unused(_: Context) -> None:
            self.fail("no invocation")

        async with Session(PEER) as session:
            work = Task("unused", unused)
            admitted = await session.start([work])
            with self.assertRaisesRegex(RuntimeError, "peer stopped") as pending:
                await session.start([work])
            self.assertLess(len(str(pending.exception)), 4200)
            with self.assertRaisesRegex(RuntimeError, "peer stopped"):
                await admitted.result()

    async def test_negotiated_stream_limits(self) -> None:
        async with Session(PEER) as session:
            self.assertEqual((await session.exec({"program": "fragmented"})).stdout, b"abc")
        async with Session(PEER) as session:
            with self.assertRaisesRegex(RuntimeError, "Invalid output chunk"):
                await session.exec({"program": "oversized"})

    async def test_close_ack_is_not_a_successful_exit(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "Runtime exited"):
            async with Session(PEER):
                pass

    async def test_bad_values_fail_before_consumers(self) -> None:
        cycle: list[object] = []
        cycle.append(cycle)
        consumed = False

        async def consume(_: Context) -> None:
            nonlocal consumed
            consumed = True

        async with Session(BINARY) as session:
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
                self.assertEqual(store.current["state"]["status"], "failed")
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
        async with Session(BINARY) as session:
            durable = Durability("demo", "1", "key", store)
            first = await session.start([use, built], durable=durable)
            self.assertEqual((await first.result()).output(use), 42)
        async with Session(BINARY) as session:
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

        async with Session(BINARY) as session:
            run = await session.start([Task("work", work)],
                                      durable=Durability("demo", "1", "job", FailingStore()))
            with self.assertRaises(PersistenceError) as failure:
                await run.result()
            self.assertIsInstance(failure.exception.__cause__, OSError)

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
            async with Session(BINARY) as session:
                run = await session.start([task], durable=durable)
                self.assertEqual((await run.result()).output(task), value)
        self.assertEqual(calls, 1)
