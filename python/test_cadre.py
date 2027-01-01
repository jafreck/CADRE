import asyncio
import os
import unittest
from pathlib import Path
from unittest.mock import patch

from cadre import Context, RuntimeFailure, Session, Task

ROOT = Path(__file__).resolve().parents[1]
BINARY = str(ROOT / "target/debug/cadre-runtime")
PEER = str(ROOT / "tests/peer.py")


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
            with self.assertRaisesRegex(ValueError, "64 KiB"):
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

    async def test_close_ack_is_not_a_successful_exit(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "Runtime exited"):
            async with Session(PEER):
                pass
