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
from checkpoint import Checkpoint, Durability, PersistenceError, Recovery, UncertainAttempt, VerificationLoop
from wire import Agent, Launch, Policy, Snapshot, Update, Verification

_LIMIT = 64 * 1024
type Observer = Callable[[Update], None]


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
    def __init__(self, limits: wire.StreamLimits, observer: Observer | None):
        self.limits = limits
        self.observer = observer
        self.stdout = bytearray()
        self.stderr = bytearray()
        self.seq = 0
        self.updates = 0

    def consume(self, seq: int, data: wire.Data) -> None:
        self.seq += 1
        if seq != self.seq:
            raise RuntimeError("Invalid execution stream")
        if data["type"] == "agent":
            self.updates += 1
            if self.updates > self.limits["maxUpdates"]:
                raise RuntimeError("Agent update limit exceeded")
            if self.observer:
                asyncio.get_running_loop().call_soon(self.observer, data["update"])
        else:
            chunk = base64.b64decode(data["base64"], validate=True)
            output = self.stdout if data["type"] == "stdout" else self.stderr
            if not chunk or len(chunk) > self.limits["chunkBytes"] or len(output) + len(chunk) > self.limits["captureBytes"]:
                raise RuntimeError("Invalid output chunk")
            output.extend(chunk)


@dataclass(frozen=True, eq=False)
class Task[T]:
    id: str
    callback: Callable[[Context], Awaitable[T]]
    dependencies: tuple[Task[object], ...] = ()


class Outputs:
    def __init__(self, tasks: dict[str, Task[object]], refs: dict[str, int],
                 values: dict[int, object]) -> None:
        self._outputs = {tasks[key]: values[ref] for key, ref in refs.items()}

    def output[T](self, task: Task[T]) -> T:
        return cast(T, self._outputs[task])


@dataclass(frozen=True)
class Checkout:
    branch: str
    head: str
    base_sha: str
    clean: bool


class Workspace:
    def __init__(self, session: Session, invocation: int | None = None):
        self._session = session
        self._invocation = invocation

    async def _apply(self, operation: wire.Operation) -> Checkout:
        response = await self._session._settle({
            "kind": "request", "id": next(self._session._ids), "method": "workspace.apply",
            "params": {"operation": operation, "invocation": self._invocation},
        })
        info = response.get("workspace")
        if not info:
            raise RuntimeError("Missing workspace result")
        return Checkout(info["branch"], info["head"], info["baseSha"], info["clean"])

    async def checkout(self, branch: str, *, base: str, base_sha: str, expected_head: str | None = None) -> Checkout:
        return await self._apply({"action": "checkout", "branch": branch, "base": base,
                                  "baseSha": base_sha, "expectedHead": expected_head})

    async def inspect(self) -> Checkout:
        return await self._apply({"action": "inspect"})

    async def commit(self, message: str, *, expected_head: str) -> Checkout:
        return await self._apply({"action": "commit", "message": message, "expectedHead": expected_head})

    async def release(self) -> None:
        await self._apply({"action": "release"})

    async def prune(self, branch: str, *, expected_head: str) -> None:
        await self._apply({"action": "prune", "branch": branch, "expectedHead": expected_head})


class Context(Outputs):
    def __init__(self, run: Run, refs: dict[str, int], checkpoint: Checkpoint | None,
                 iteration: int, failures: list[wire.CheckFailure]):
        super().__init__(run._tasks, refs, run._values)
        if checkpoint:
            self._outputs = {task: deepcopy(value) for task, value in self._outputs.items()}
        self._session = run._session
        self._invocation = run._invocation
        self.workspace = Workspace(self._session, self._invocation)
        self.checkpoint = checkpoint
        self.iteration = iteration
        self.failures = failures

    async def exec(self, launch: Launch) -> Execution:
        return await self._session._process(launch, None, self._invocation, None)

    async def agent(self, launch: Launch, agent: Agent, on_update: Observer | None = None) -> Execution:
        return await self._session._process(launch, agent, self._invocation, on_update)

    async def check(self, commands: Sequence[Launch]) -> Verification:
        response = await self._session._settle({
            "kind": "request", "id": next(self._session._ids), "method": "sandbox.check",
            "params": {"commands": list(commands), "invocation": self._invocation},
        })
        verification = response.get("verification")
        if not verification or response.get("invocation") != self._invocation:
            raise RuntimeError("Unexpected verification result")
        return verification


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
        self._values: dict[int, object] = {}
        self._finished = asyncio.Event()
        self._cancelling = False
        self._active: asyncio.Task[object] | None = None
        self._cause: BaseException | None = None
        self._error: BaseException | None = None
        self._result: Outputs | None = None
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

    async def result(self) -> Outputs:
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
            ctx = Context(self, event["bindings"], checkpoint, event.get("iteration", 1), event.get("failures", []))

            async def invoke() -> object:
                return await task.callback(ctx)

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
                self._result = Outputs(self._tasks, outcome["outputs"], self._values)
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
        self.workspace = Workspace(self)
        self._limits: wire.StreamLimits
        self._ids = itertools.count(1)
        self._pending: dict[int, tuple[asyncio.Future[wire.ResultBody], Run | None, _Stream | None]] = {}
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
            bounds = hello.get("streamLimits")
            if not bounds or not (0 < bounds["chunkBytes"] <= bounds["captureBytes"] <= _LIMIT
                                  and 0 < bounds["maxUpdates"] <= 256):
                raise RuntimeError("Incompatible stream limits")
            self._limits = bounds
            self._checkpoints = "checkpoints" in hello.get("capabilities", [])
            return self
        except BaseException:
            await self._stop()
            raise

    async def verify(self) -> wire.Report:
        response = await self._settle({"kind": "request", "id": next(self._ids),
                                       "method": "sandbox.verify", "params": {}})
        report = response.get("execution")
        if not report or not report.get("proof"):
            raise RuntimeError("Missing confinement proof")
        return report

    async def _settle(self, request: wire.Request) -> wire.ResultBody:
        pending = self._send(request)
        try:
            return await asyncio.shield(pending)
        except asyncio.CancelledError:
            self._stop_request(request["id"])
            await pending
            raise

    async def exec(self, launch: wire.Launch) -> Execution:
        return await self._process(launch, None, None, None)

    async def agent(self, launch: wire.Launch, agent: wire.Agent,
                    on_update: Observer | None = None) -> Execution:
        return await self._process(launch, agent, None, on_update)

    def _stop_request(self, request_id: int) -> None:
        self._control({"kind": "request", "id": next(self._ids), "method": "runtime.stop",
                       "params": {"requestId": request_id}})

    async def _process(self, launch: wire.Launch, agent: wire.Agent | None, invocation: int | None,
                       observer: Observer | None) -> Execution:
        request_id = next(self._ids)
        request: wire.Request
        if agent is None:
            request = {"kind": "request", "id": request_id, "method": "sandbox.exec",
                       "params": {"launch": launch, "invocation": invocation}}
        else:
            request = {"kind": "request", "id": request_id, "method": "agent.run",
                       "params": {"launch": launch, "agent": agent, "invocation": invocation,
                                  "stream": observer is not None}}
        stream = _Stream(self._limits, observer)
        response = self._send(request, stream=stream)
        cancelled = False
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

    async def start(self, tasks: Sequence[Task[object]], *, priority: int = 0,
                    durable: Durability | None = None, loops: Sequence[VerificationLoop] = ()) -> Run:
        if self._closing:
            raise RuntimeError("Session is closing")
        if durable and not self._checkpoints:
            raise RuntimeError("Runtime lacks checkpoint support")
        options = await durable.load() if durable else None
        if any(loop.repair.dependencies for loop in loops):
            raise ValueError("Repair callbacks inherit the body's dependencies")
        run = Run(self, [*tasks, *(loop.repair for loop in loops)], durable)
        definitions: list[wire.Task] = [
            {"id": t.id, "dependencies": [d.id for d in t.dependencies]} for t in tasks
        ]
        started = self._send({
            "kind": "request", "id": next(self._ids), "method": "graph.start",
            "params": {"tasks": definitions, "priority": priority, "durable": options,
                       "loops": [{"body": loop.body.id, "repair": loop.repair.id,
                                  "maxIterations": loop.max_iterations} for loop in loops]},
        }, run)
        try:
            await asyncio.shield(started)
        except asyncio.CancelledError:
            await started
            await run.cancel()
            raise
        return run

    def _send(self, request: wire.Request, run: Run | None = None,
              stream: _Stream | None = None) -> asyncio.Future[wire.ResultBody]:
        if self._failure:
            raise self._failure
        if self._closing and request["method"] != "runtime.close":
            raise RuntimeError("Session is closing")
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
        self._pending[request["id"]] = (response, run, stream)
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
        if reply["kind"] == "event":
            handle = reply["handleId"]
            run = self._runs[handle]
            run._event(reply["seq"], reply["event"])
            if run._finished.is_set():
                del self._runs[handle]
            return
        future, starting, stream = self._pending[reply["id"]]
        if reply["kind"] == "stream":
            if not stream:
                raise RuntimeError("Unexpected process data")
            stream.consume(reply["seq"], reply["data"])
            return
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
        for future, _, _ in self._pending.values():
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
