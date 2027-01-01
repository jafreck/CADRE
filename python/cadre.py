from __future__ import annotations

import asyncio
import base64
import itertools
import json
from collections.abc import Awaitable, Callable, Sequence
from copy import deepcopy
from dataclasses import dataclass
from pathlib import Path
from typing import cast

import wire
from checkpoint import Checkpoint, Durability, PersistenceError, UncertainAttempt, VerificationLoop

_LIMIT = 64 * 1024
type Observer = Callable[[wire.Update], None]


@dataclass(frozen=True)
class Execution:
    report: wire.Report
    stdout: bytes
    stderr: bytes
    invocation: int | None


class ExecutionCancelled(asyncio.CancelledError):
    def __init__(self, execution: Execution) -> None:
        self.execution = execution
        super().__init__("Execution cancelled")


class _Stream:
    def __init__(self, invocation: int | None, observer: Observer | None):
        self.invocation = invocation
        self.observer = observer
        self.stdout = bytearray()
        self.stderr = bytearray()
        self.seq = 0

    def consume(self, seq: int, data: wire.Data) -> None:
        self.seq += 1
        if seq != self.seq or seq > 36:
            raise RuntimeError("Invalid execution stream")
        if data["type"] == "agent":
            if self.observer:
                asyncio.get_running_loop().call_soon(self.observer, data["update"])
        else:
            chunk = base64.b64decode(data["base64"], validate=True)
            output = self.stdout if data["type"] == "stdout" else self.stderr
            if len(chunk) > 32768 or len(output) + len(chunk) > _LIMIT:
                raise RuntimeError("Invalid output chunk")
            output.extend(chunk)


@dataclass(frozen=True, eq=False)
class Task[T]:
    id: str
    callback: Callable[[Context], Awaitable[T]]
    dependencies: tuple[Task[object], ...] = ()


class Context:
    def __init__(self, tasks: dict[str, Task[object]], refs: dict[str, int],
                 values: dict[int, object], checkpoint: Checkpoint | None = None,
                 owner: tuple[Session, int] | None = None) -> None:
        self._owner = owner
        self.checkpoint = checkpoint
        self._outputs = {tasks[key]: values[ref] for key, ref in refs.items()}
        if checkpoint:
            self._outputs = {task: deepcopy(value) for task, value in self._outputs.items()}

    def output[T](self, task: Task[T]) -> T:
        return cast(T, self._outputs[task])

    async def exec(self, launch: wire.Launch) -> Execution:
        if not self._owner:
            raise RuntimeError("Not an invocation")
        return await self._owner[0]._process(launch, None, self._owner[1], None)

    async def agent(self, launch: wire.Launch, agent: wire.Agent,
                    on_update: Observer | None = None) -> Execution:
        if not self._owner:
            raise RuntimeError("Not an invocation")
        return await self._owner[0]._process(launch, agent, self._owner[1], on_update)

    async def check(self, commands: tuple[wire.Launch, wire.Launch]) -> wire.Verification:
        if not self._owner:
            raise RuntimeError("Not an invocation")
        return await self._owner[0]._check(commands, self._owner[1])

    async def workspace(self, operation: wire.Operation) -> wire.Info:
        if not self._owner:
            raise RuntimeError("Not an invocation")
        return await self._owner[0]._workspace(operation, self._owner[1])


class RuntimeFailure(RuntimeError):
    def __init__(self, problem: wire.Problem):
        super().__init__(f"{problem['domain']}.{problem['code']}: {problem['message']}")
        self.problem = problem


class Run:
    def __init__(self, session: Session, tasks: Sequence[Task[object]], durable: Durability | None) -> None:
        self._session = session
        self._durable = durable
        self._saving: asyncio.Task[None] | None = None
        self._save_error: BaseException | None = None
        self._flushing: asyncio.Future[int] | None = None
        self._tasks = {task.id: task for task in tasks}
        if durable:
            self._tasks.update({loop.repair.id: loop.repair for loop in durable.loops})
        self._values: dict[int, object] = {}
        self._finished = asyncio.Event()
        self._cancelling = False
        self._active: asyncio.Task[object] | None = None
        self._cause: BaseException | None = None
        self._error: BaseException | None = None
        self._result: Context | None = None
        self._seq = 0
        self._handle: int
        self._invocation: int

    async def cancel(self) -> None:
        if not self._finished.is_set() and not self._cancelling:
            self._cancelling = True
            self._session._cancel(self._handle)
        await self._finished.wait()
        if self._error and not isinstance(self._error, asyncio.CancelledError):
            raise self._error

    async def result(self) -> Context:
        try:
            await self._finished.wait()
        except asyncio.CancelledError:
            await self.cancel()
            raise
        if self._error:
            raise self._error
        assert self._result is not None
        return self._result

    def _event(self, seq: int, event: wire.Action) -> None:
        self._seq += 1
        if self._seq != seq:
            raise RuntimeError("Unexpected event sequence")
        if event["type"] == "restore":
            self._values.update({int(key): value for key, value in event["values"].items()})
        elif event["type"] == "saveCheckpoint":
            self._saving = asyncio.create_task(self._save(event["expectedRevision"], event["snapshot"]))
        elif event["type"] == "flushed":
            if not self._flushing or self._invocation != event["invocation"]:
                raise RuntimeError("Unexpected flush")
            if event["committed"]:
                self._flushing.set_result(event["revision"])
            else:
                error = PersistenceError("Flush not committed")
                error.__cause__ = self._save_error
                self._flushing.set_exception(error)
        elif event["type"] == "invoke":
            self._invocation = event["invocation"]
            task = self._tasks[event["callback"]]
            data = event.get("durable")
            if bool(data) != bool(self._durable):
                raise RuntimeError("Wrong invocation mode")
            invocation = self._invocation
            checkpoint = Checkpoint(data, lambda changes: self._flush(invocation, changes)) if data else None
            ctx = Context(self._tasks, event["bindings"], self._values, checkpoint, (self._session, invocation))

            async def invoke() -> object:
                try:
                    value = await task.callback(ctx)
                finally:
                    unfinished = await self._session._drain_children(invocation)
                if unfinished:
                    raise RuntimeError("Callback returned with unfinished processes")
                return value

            self._active = asyncio.create_task(invoke())
            # A task cancelled before its first poll never enters the coroutine.
            self._active.add_done_callback(lambda done: self._respond(task.id, done, checkpoint))
        elif event["type"] == "cancel":
            if not self._active or self._invocation != event["invocation"]:
                raise RuntimeError("Unknown invocation")
            asyncio.get_running_loop().call_soon(self._active.cancel)
        elif event["type"] == "finish":
            self._stop_storage()
            outcome = event["outcome"]
            if outcome["status"] == "completed":
                self._result = Context(self._tasks, outcome["outputs"], self._values)
            elif outcome["status"] == "failed":
                self._error = RuntimeError(outcome["message"])
                self._error.__cause__ = self._cause
            elif outcome["status"] == "uncertain":
                self._error = UncertainAttempt(outcome["attempt"], outcome["revision"], outcome["metadata"])
            elif outcome["status"] == "persistenceError":
                self._error = PersistenceError(outcome["message"])
                self._error.__cause__ = self._save_error
            elif outcome["status"] == "cancelled":
                self._error = asyncio.CancelledError()
            else:
                raise RuntimeError("Unknown outcome")
            self._finished.set()
        else:
            raise RuntimeError("Unknown runtime action")

    async def _save(self, expected: int, snapshot: wire.Snapshot) -> None:
        committed = None
        revision = snapshot["revision"]
        try:
            if not self._durable:
                raise RuntimeError("Missing checkpoint store")
            result = await self._durable.store.save(snapshot["runKey"], expected, snapshot)
            if type(result) is not int or result != revision:
                raise ValueError(f"Unexpected committed revision {result}")
            committed = result
        except (Exception, asyncio.CancelledError) as error:
            self._save_error = error
        self._session._saved(self._handle, revision, committed)

    async def _flush(self, invocation: int, changes: dict[str, object]) -> int:
        if (self._flushing or invocation != self._invocation
                or self._active != asyncio.current_task() or self._finished.is_set()):
            raise RuntimeError("Flush requires the active callback and no outstanding flush")
        pending = self._flushing = asyncio.get_running_loop().create_future()
        try:
            accepted = self._session._flush(self._handle, invocation, changes)
            try:
                await asyncio.shield(accepted)
                return await asyncio.shield(pending)
            except asyncio.CancelledError:
                await accepted
                await pending
                raise
        finally:
            self._flushing = None

    def _stop_storage(self) -> None:
        if self._saving:
            self._saving.cancel()
        if self._flushing and not self._flushing.done():
            self._flushing.set_exception(PersistenceError("Run ended before flush"))

    def _respond(self, name: str, done: asyncio.Task[object], checkpoint: Checkpoint | None) -> None:
        error = None
        output = None
        try:
            value = done.result()
            output = checkpoint.completion(value) if checkpoint else None
            self._values[self._invocation] = output["value"] if output else value
        except (Exception, asyncio.CancelledError) as exc:
            self._cause = exc
            error = f"Callback {name} failed"
        self._session._respond(self._handle, self._invocation, error, output)

    def _fail(self, error: Exception) -> None:
        self._stop_storage()
        if self._active:
            self._active.cancel()
        self._error = error
        self._finished.set()


class Session:
    def __init__(self, binary: str, policy: wire.Policy | None = None, repository: str | None = None) -> None:
        if not Path(binary).is_absolute():
            raise ValueError("Expected an absolute runtime path")
        self._binary = binary
        self._policy = policy
        self._repository = repository
        self._streams: dict[int, _Stream] = {}
        self._ids = itertools.count(1)
        self._pending: dict[int, tuple[asyncio.Future[wire.ResultBody], Run | None]] = {}
        self._runs: dict[int, Run] = {}
        self._child: asyncio.subprocess.Process | None = None
        self._failure: Exception | None = None
        self._closing = False
        self._checkpoints = False
        self._tail = b""

    async def __aenter__(self) -> Session:
        if self._child or self._closing:
            raise RuntimeError("Session already used")
        self._child = await asyncio.create_subprocess_exec(
            self._binary, "serve", stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE, limit=_LIMIT,
        )
        assert self._child.stdout and self._child.stderr
        self._diagnostics = asyncio.create_task(self._drain(self._child.stderr))
        self._reader = asyncio.create_task(self._read(self._child.stdout))
        try:
            async with asyncio.timeout(5):
                hello = await self._send({
                    "kind": "request", "id": next(self._ids), "method": "runtime.hello",
                    "params": {"protocolVersion": 1, "policy": self._policy, "repository": self._repository},
                })
            if (hello.get("protocolVersion") != 1 or hello.get("maxFrameBytes") != _LIMIT
                    or "tasks" not in hello.get("capabilities", [])
                    or (self._policy and "sandbox" not in hello.get("capabilities", []))
                    or (self._repository and "workspace" not in hello.get("capabilities", []))):
                raise RuntimeError("Incompatible runtime")
            self._checkpoints = "checkpoints" in hello.get("capabilities", [])
            return self
        except BaseException:
            await self._stop()
            raise

    async def verify(self) -> wire.Report:
        response = await self._send({"kind": "request", "id": next(self._ids),
                                     "method": "sandbox.verify", "params": {}})
        report = response.get("execution")
        if not report or not report.get("proof"):
            raise RuntimeError("Missing confinement proof")
        return report

    async def _settle(self, request: wire.Request) -> wire.ResultBody:
        if self._closing:
            raise RuntimeError("Session is closing")
        pending = self._send(request)
        try:
            return await asyncio.shield(pending)
        except asyncio.CancelledError:
            self._stop_request(request["id"])
            await pending
            raise

    async def workspace(self, operation: wire.Operation) -> wire.Info:
        return await self._workspace(operation, None)

    async def _workspace(self, operation: wire.Operation, invocation: int | None) -> wire.Info:
        response = await self._settle({"kind": "request", "id": next(self._ids), "method": "workspace.apply",
                                       "params": {"operation": operation, "invocation": invocation}})
        info = response.get("workspace")
        if not info:
            raise RuntimeError("Missing workspace result")
        return info

    async def _check(self, commands: tuple[wire.Launch, wire.Launch], invocation: int) -> wire.Verification:
        response = await self._settle({"kind": "request", "id": next(self._ids), "method": "sandbox.check",
                                       "params": {"commands": list(commands), "invocation": invocation}})
        verification = response.get("verification")
        if not verification:
            raise RuntimeError("Missing verification result")
        return verification

    async def exec(self, launch: wire.Launch) -> Execution:
        return await self._process(launch, None, None, None)

    async def agent(self, launch: wire.Launch, agent: wire.Agent,
                    on_update: Observer | None = None) -> Execution:
        return await self._process(launch, agent, None, on_update)

    def _stop_request(self, request_id: int) -> None:
        self._control({"kind": "request", "id": next(self._ids), "method": "runtime.stop",
                       "params": {"requestId": request_id}})

    async def _drain_children(self, invocation: int) -> bool:
        pending = []
        for request_id, stream in self._streams.items():
            if stream.invocation == invocation and request_id in self._pending:
                self._stop_request(request_id)
                pending.append(self._pending[request_id][0])
        if pending:
            await asyncio.wait(pending)
        return bool(pending)

    async def _process(self, launch: wire.Launch, agent: wire.Agent | None, invocation: int | None,
                       observer: Observer | None) -> Execution:
        if self._closing:
            raise RuntimeError("Session is closing")
        request_id = next(self._ids)
        request: wire.Request
        if agent is None:
            request = {"kind": "request", "id": request_id, "method": "sandbox.exec",
                       "params": {"launch": launch, "invocation": invocation}}
        else:
            request = {"kind": "request", "id": request_id, "method": "agent.run",
                       "params": {"launch": launch, "agent": agent, "invocation": invocation,
                                  "stream": observer is not None}}
        response = self._send(request)
        stream = self._streams[request_id] = _Stream(invocation, observer)
        cancelled = False
        try:
            try:
                result = await asyncio.shield(response)
            except asyncio.CancelledError:
                cancelled = True
                self._stop_request(request_id)
                result = await response
            report = result.get("execution")
            if not report or result.get("invocation") != invocation:
                raise RuntimeError("Unexpected process result")
            execution = Execution(report, bytes(stream.stdout), bytes(stream.stderr), invocation)
            if cancelled:
                raise ExecutionCancelled(execution)
            return execution
        finally:
            del self._streams[request_id]

    async def start(self, tasks: Sequence[Task[object]], *, priority: int = 0,
                    durable: Durability | None = None) -> Run:
        if self._closing:
            raise RuntimeError("Session is closing")
        if durable and not self._checkpoints:
            raise RuntimeError("Runtime lacks checkpoint support")
        options = await durable.load() if durable else None
        if self._closing:
            raise RuntimeError("Session is closing")
        run = Run(self, tasks, durable)
        definitions: list[wire.Task] = [
            {"id": t.id, "dependencies": [d.id for d in t.dependencies]} for t in tasks
        ]
        started = self._send({
            "kind": "request", "id": next(self._ids), "method": "graph.start",
            "params": {"tasks": definitions, "priority": priority, "durable": options},
        }, run)
        try:
            await asyncio.shield(started)
        except asyncio.CancelledError:
            await started
            await run.cancel()
            raise
        return run

    def _send(self, request: wire.Request, run: Run | None = None) -> asyncio.Future[wire.ResultBody]:
        if self._failure:
            raise self._failure
        if not self._child or not self._child.stdin:
            raise RuntimeError("Session not open")
        data = (json.dumps(request, ensure_ascii=False, allow_nan=False, separators=(",", ":")) + "\n").encode()
        if len(data) > _LIMIT:
            raise ValueError("Request exceeds 64 KiB")
        stdin = self._child.stdin
        admission = run or request["method"] in ("sandbox.exec", "agent.run", "sandbox.verify",
                                                "sandbox.check", "workspace.apply")
        if admission and (len(self._pending) >= 64 or stdin.transport.get_write_buffer_size() + len(data) > 4 * _LIMIT):
            raise RuntimeError("Runtime request queue full")
        response = asyncio.get_running_loop().create_future()
        stdin.write(data)
        self._pending[request["id"]] = (response, run)
        return response

    def _control(self, request: wire.Request) -> None:
        if self._closing or self._failure:
            return

        def accepted(response: asyncio.Future[wire.ResultBody]) -> None:
            try:
                response.result()
            except Exception as exc:
                self._fail(exc)

        try:
            self._send(request).add_done_callback(accepted)
        except Exception as exc:
            self._fail(exc)

    def _flush(self, handle: int, invocation: int, changes: dict[str, object]) -> asyncio.Future[wire.ResultBody]:
        if self._closing:
            raise RuntimeError("Session is closing")
        return self._send({
            "kind": "request", "id": next(self._ids), "method": "graph.flush",
            "params": {"handleId": handle, "invocation": invocation, "changes": changes},
        })

    def _saved(self, handle: int, revision: int, committed: int | None) -> None:
        self._control({
            "kind": "request", "id": next(self._ids), "method": "graph.saved",
            "params": {"handleId": handle, "revision": revision, "committed": committed},
        })

    def _respond(self, handle: int, invocation: int, error: str | None, output: wire.Completion | None) -> None:
        self._control({
            "kind": "request", "id": next(self._ids), "method": "graph.respond",
            "params": {"handleId": handle, "invocation": invocation, "error": error, "output": output},
        })

    def _cancel(self, handle: int) -> None:
        self._control({
            "kind": "request", "id": next(self._ids), "method": "runtime.cancel",
            "params": {"handleId": handle},
        })

    def _receive(self, reply: wire.Reply) -> None:
        if reply["kind"] == "stream":
            self._streams[reply["id"]].consume(reply["seq"], reply["data"])
            return
        if reply["kind"] == "event":
            handle = reply["handleId"]
            run = self._runs[handle]
            run._event(reply["seq"], reply["event"])
            if run._finished.is_set():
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
            if not self._closing or self._runs or self._pending:
                raise RuntimeError(f"Runtime exited: {self._tail.decode(errors='replace')}")
        except Exception as exc:
            self._fail(exc)
            # An oversized line can leave the pipe paused even after kill().
            while await stream.read(_LIMIT):
                pass

    def _fail(self, error: Exception) -> None:
        if self._failure:
            return
        self._failure = error
        for future, _ in self._pending.values():
            if not future.done():
                future.set_exception(error)
        for run in self._runs.values():
            run._fail(error)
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
        self._kill()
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
                    await self._send({
                        "kind": "request", "id": next(self._ids),
                        "method": "runtime.close", "params": {},
                    })
                code = await self._child.wait()
                await self._reader
                if self._failure:
                    raise self._failure
                if code:
                    raise RuntimeError(f"Runtime exited ({code}): {self._tail.decode(errors='replace')}")
        finally:
            await self._stop()

    async def __aexit__(self, *_: object) -> None:
        await self.aclose()
