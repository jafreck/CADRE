from __future__ import annotations

import asyncio
import base64
import itertools
import json
from collections import deque
from collections.abc import Callable
from typing import TYPE_CHECKING

from . import wire

if TYPE_CHECKING:
    from .run import Run

_LIMIT = 64 * 1024


async def _shield[T](
    pending: asyncio.Future[T], on_cancel: Callable[[], None] | None = None,
) -> tuple[T, asyncio.CancelledError | None]:
    """Signal cancellation once, but drain the actual reply even across repeated cancel() calls."""
    cancelled = None
    while True:
        try:
            return await asyncio.shield(pending), cancelled
        except asyncio.CancelledError as exc:
            if pending.cancelled():
                raise
            if cancelled is None:
                cancelled = exc
                if on_cancel:
                    on_cancel()


class RuntimeFailure(RuntimeError):
    def __init__(self, problem: wire.Problem):
        super().__init__(f"{problem['domain']}.{problem['code']}: {problem['message']}")
        self.problem = problem


def _encode(value: object) -> bytes:
    return json.dumps(value, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode()


class Transport:
    def __init__(self) -> None:
        self._limits: wire.StreamLimits
        self._ids = itertools.count(1)
        self._pending: dict[int, tuple[asyncio.Future[wire.ResultBody], Run | None]] = {}
        self._outbox: deque[tuple[int, bytes, bool]] = deque()
        self._admissions = asyncio.Lock()
        self._space = asyncio.Event()
        self._queued_bytes = 0
        self._reply_bytes = 0
        self._writer: asyncio.Task[None] | None = None
        self._transfers: dict[int, tuple[int, bytearray]] = {}
        self._runs: dict[int, Run] = {}
        self._draining: set[Run] = set()
        self._child: asyncio.subprocess.Process | None = None
        self._failure: Exception | None = None
        self._closing = False
        self._tail = b""

    async def _connect(self, runtime: str) -> None:
        if self._child or self._closing:
            raise RuntimeError("Session already used")
        self._child = await asyncio.create_subprocess_exec(
            runtime, "serve", stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE, limit=_LIMIT,
        )
        assert self._child.stdout and self._child.stderr
        self._diagnostics = asyncio.create_task(self._drain(self._child.stderr))
        self._reader = asyncio.create_task(self._read(self._child.stdout))

    async def _wait_reply(self, request: wire.Request) -> tuple[wire.ResultBody, asyncio.CancelledError | None]:
        pending = await self._admit(request)
        return await _shield(pending, lambda: self._stop_request(request["id"]))

    async def _admit(self, request: wire.Request, run: Run | None = None) -> asyncio.Future[wire.ResultBody]:
        if not self._child:
            raise RuntimeError("Session not open")
        if (request["method"] not in self._limits["admissionMethods"]
                or (request["method"] == "workspace.apply" and request["params"]["operation"]["action"] == "release")):
            return self._send(request, run)
        # Serialize only admission, never execution or replies. A control message
        # may overtake a waiter, so assign the wire ID only when ready to send.
        launches: list[wire.Launch] = []
        if request["method"] == "sandbox.exec" or request["method"] == "agent.run":
            launches = [request["params"]["launch"]]
        elif request["method"] == "sandbox.check":
            launches = request["params"]["commands"]
        budgets = [ms if (ms := item.get("timeoutMs")) is not None else 30_000 for item in launches]
        # Keep invalid values intact for the runtime's normal policy rejection.
        if any(type(ms) is not int or not 1 <= ms <= 3_600_000 for ms in budgets):
            budgets = []
        loop = asyncio.get_running_loop()
        started = loop.time()
        timeout = min(budgets) / 1000 if budgets else None
        try:
            async with asyncio.timeout(timeout), self._admissions:
                while True:
                    if self._failure:
                        raise self._failure
                    if self._closing or not self._child or not self._child.stdin:
                        raise RuntimeError("Session is closing")
                    total = self._queued_bytes + self._reply_bytes + self._child.stdin.transport.get_write_buffer_size()
                    if len(self._pending) < self._limits["admissionPending"]:
                        request["id"] = next(self._ids)
                        elapsed = int((loop.time() - started) * 1000)
                        if elapsed and budgets:
                            if elapsed >= min(budgets):
                                raise TimeoutError
                            adjusted: list[wire.Launch] = [
                                {**item, "timeoutMs": ms - elapsed} for item, ms in zip(launches, budgets)
                            ]
                            if request["method"] == "sandbox.check":
                                request["params"]["commands"] = adjusted
                            elif request["method"] == "sandbox.exec" or request["method"] == "agent.run":
                                request["params"]["launch"] = adjusted[0]
                        data = _encode(request)
                        if len(data) > self._limits["logicalBytes"]:
                            raise ValueError("Request exceeds logical budget")
                        if not total or total + len(data) <= self._limits["inFlightBytes"]:
                            return self._send(request, run, data)
                    self._space.clear()
                    await self._space.wait()
        except TimeoutError as exc:
            raise RuntimeFailure({"domain": "runtime", "code": "TIMED_OUT", "message": "timed out before admission"}) from exc

    async def _settle(self, request: wire.Request) -> wire.ResultBody:
        result, cancelled = await self._wait_reply(request)
        if cancelled:
            raise cancelled
        return result

    def _stop_request(self, request_id: int) -> None:
        self._control({"kind": "request", "id": next(self._ids), "method": "runtime.stop",
                       "params": {"requestId": request_id}})

    def _send(self, request: wire.Request, run: Run | None = None, data: bytes | None = None) -> asyncio.Future[wire.ResultBody]:
        if self._failure:
            raise self._failure
        if self._closing and request["method"] != "runtime.close":
            raise RuntimeError("Session is closing")
        if not self._child or not self._child.stdin:
            raise RuntimeError("Session not open")
        if data is None:
            data = _encode(request)
        stdin = self._child.stdin
        limits = None if request["method"] == "runtime.hello" else self._limits
        logical = limits["logicalBytes"] if limits else _LIMIT - 1
        if len(data) > logical:
            raise ValueError("Request exceeds logical budget")
        reply = limits is not None and request["method"] in limits["replyMethods"]
        if limits:
            window = limits["inFlightBytes"]
            # Allow one oversized admission on an idle pipe. Reserve a control window and one reply per grant.
            full = (self._reply_bytes + len(data) > limits["maxGrants"] * logical if reply
                    else self._queued_bytes + len(data) > max(logical, window) + max(_LIMIT, window))
            if full or len(self._pending) >= limits["maxPending"]:
                raise RuntimeError("Runtime request queue full")
        response = asyncio.get_running_loop().create_future()
        self._pending[request["id"]] = (response, run)
        if reply:
            self._reply_bytes += len(data)
        else:
            self._queued_bytes += len(data)
        self._outbox.append((request["id"], data, reply))
        if len(self._outbox) == 1:
            self._writer = asyncio.create_task(self._write(stdin))
        return response

    async def _write(self, stdin: asyncio.StreamWriter) -> None:
        try:
            while self._outbox:
                request_id, data, reply = self._outbox[0]
                size = len(data) if len(data) < _LIMIT else self._limits["chunkBytes"]
                for offset in range(0, len(data), size):
                    if len(data) < _LIMIT:
                        frame = data
                    else:
                        part: wire.Chunk = {"kind": "chunk", "transfer": request_id, "total": len(data),
                                            "offset": offset, "base64": base64.b64encode(data[offset:offset+size]).decode()}
                        frame = _encode(part)
                    stdin.write(frame + b"\n")
                    async with asyncio.timeout(5):
                        await stdin.drain()
                self._outbox.popleft()
                if reply:
                    self._reply_bytes -= len(data)
                else:
                    self._queued_bytes -= len(data)
                self._space.set()
        except TimeoutError:
            self._fail(TimeoutError("Runtime writer stalled"))
        except Exception as exc:
            self._fail(exc.with_traceback(None))

    def _accepted(self, response: asyncio.Future[wire.ResultBody]) -> None:
        try:
            response.result()
        except Exception as exc:
            self._fail(exc)

    def _control(self, request: wire.Request) -> asyncio.Future[wire.ResultBody] | None:
        if self._closing or self._failure:
            return
        try:
            pending = self._send(request)
            pending.add_done_callback(self._accepted)
            return pending
        except Exception as exc:
            self._fail(exc)

    def _respond(self, handle: int, invocation: int, error: str | None,
                 output: wire.Completion | None, agent_failure: bool) -> asyncio.Future[wire.ResultBody] | None:
        return self._control({
            "kind": "request", "id": next(self._ids), "method": "graph.respond",
            "params": {"handleId": handle, "invocation": invocation, "error": error, "output": output,
                       "agentFailure": agent_failure},
        })

    def _cancel(self, handle: int) -> None:
        self._control({
            "kind": "request", "id": next(self._ids), "method": "runtime.cancel",
            "params": {"handleId": handle},
        })

    def _receive(self, reply: wire.Reply | wire.Chunk) -> None:
        if reply["kind"] == "chunk":
            key, offset, total = reply["transfer"], reply["offset"], reply["total"]
            expected, data = self._transfers.setdefault(key, (total, bytearray()))
            part = base64.b64decode(reply["base64"], validate=True)
            if (not _LIMIT <= total <= self._limits["logicalBytes"] or total != expected or offset != len(data)
                    or len(part) != min(self._limits["chunkBytes"], total - offset) or len(self._transfers) > self._limits["maxPending"]):
                raise RuntimeError("Invalid output chunk")
            data.extend(part)
            if len(data) == total:
                del self._transfers[key]
                message = json.loads(data.decode())
                if message["kind"] == "chunk":
                    raise RuntimeError("Nested output chunk")
                self._receive(message)
            return
        if reply["kind"] == "event":
            handle = reply["handleId"]
            run = self._runs[handle]
            run._event(reply["seq"], reply["event"])
            if run._finished.is_set() or run in self._draining:
                del self._runs[handle]
            return
        future, starting = self._pending[reply["id"]]
        if reply["kind"] == "err":
            future.set_exception(RuntimeFailure(reply["error"]))
        elif reply["kind"] == "ok":
            if starting:
                handle = reply["result"].get("handleId")
                if type(handle) is not int or handle <= 0 or handle in self._runs:
                    raise RuntimeError("Invalid run handle")
                starting._handle = handle
                self._runs[handle] = starting
            future.set_result(reply["result"])
        else:
            raise RuntimeError("Invalid runtime reply")
        del self._pending[reply["id"]]
        self._space.set()

    async def _drain(self, stream: asyncio.StreamReader) -> None:
        while data := await stream.read(4096):
            self._tail = (self._tail + data)[-4096:]

    async def _read(self, stream: asyncio.StreamReader) -> None:
        try:
            while line := await stream.readline():
                if len(line) > _LIMIT or not line.endswith(b"\n"):
                    raise RuntimeError("Invalid runtime frame")
                self._receive(json.loads(line.decode()))
            async with asyncio.timeout(5):
                await asyncio.shield(self._diagnostics)
            if not self._closing or self._runs or self._pending or self._transfers:
                raise RuntimeError(f"Runtime exited: {self._tail.decode(errors='replace')}")
        except Exception as exc:
            # A caller can clear the exception traceback while this reader is
            # still draining. Do not give it the suspended reader's frame.
            self._fail(exc.with_traceback(None))
            # An oversized line can leave the pipe paused even after kill().
            while await stream.read(_LIMIT):
                pass

    def _fail(self, error: Exception) -> None:
        if self._failure:
            return
        self._failure = error
        self._space.set()
        for future, _ in self._pending.values():
            if not future.done():
                future.set_exception(error)
        for run in (*self._runs.values(), *self._draining):
            run._fail(error)
        self._draining.clear()
        self._pending.clear()
        self._runs.clear()
        self._kill()

    def _kill(self) -> None:
        if self._child and self._child.returncode is None:
            try:
                self._child.kill()
            except ProcessLookupError:
                pass

    async def _stop(self) -> None:
        assert self._child
        if not self._failure:
            self._kill()
        if self._writer:
            self._writer.cancel()
            await asyncio.gather(self._writer, return_exceptions=True)
        self._outbox.clear()
        self._queued_bytes = self._reply_bytes = 0
        await self._child.wait()
        await self._reader
        await self._diagnostics

    async def aclose(self) -> None:
        if not self._child:
            return
        if self._failure:
            await self._stop()
            return
        try:
            async with asyncio.timeout(5):
                if not self._closing:
                    self._closing = True
                    self._space.set()
                    await self._send({
                        "kind": "request", "id": next(self._ids),
                        "method": "runtime.close", "params": {},
                    })
                code = await self._child.wait()
                await self._reader
                if self._draining:
                    await asyncio.gather(*(run._finished.wait() for run in self._draining))
                if self._failure:
                    raise self._failure
                if code:
                    raise RuntimeError(f"Runtime exited ({code}): {self._tail.decode(errors='replace')}")
        except TimeoutError as exc:
            self._fail(exc)
            raise
        finally:
            await self._stop()

    async def __aexit__(self, *_: object) -> None:
        await self.aclose()
