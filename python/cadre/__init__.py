from __future__ import annotations

import asyncio
import base64
import itertools
import json
from collections import deque
from collections.abc import Awaitable, Callable, Sequence
from copy import deepcopy
from dataclasses import KW_ONLY, dataclass
from pathlib import Path
from typing import cast

from . import wire
from .portable import portable
from .wire import Agent, Launch, Policy, Verification

__all__ = [
    "Agent", "AgentError", "AgentResult", "Attempt", "Checkout", "CompletedAttempt", "Context",
    "Execution", "ExecutionCancelled", "Launch", "Leased", "LeasedContext", "Outputs",
    "Policy", "Run", "RuntimeFailure", "Session", "SettledAttempt", "Task",
    "Verification", "VerificationError", "VerificationLoop", "Workspace", "WorkspaceCancelled", "expand",
]

_LIMIT = 64 * 1024
_PROTOCOL = 4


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


class AgentError(RuntimeError):
    def __init__(self, execution: Execution, code: str | None = None):
        self.execution = execution
        outcome = execution.report.get("agent")
        super().__init__(code or (outcome and outcome.get("errorCode")) or execution.report["status"])


class VerificationError(RuntimeError):
    def __init__(self, verification: Verification):
        self.verification = verification
        super().__init__(verification.get("errorCode"))


@dataclass(frozen=True)
class AgentResult(Execution):
    output: object

    def decode[T](self, decode: Callable[[object], T]) -> T:
        try:
            return decode(self.output)
        except Exception as cause:
            raise AgentError(self, "RESULT_DECODE_FAILED") from cause


@dataclass(frozen=True, eq=False)
class Task[T]:
    id: str
    callback: Callable[[Context], Awaitable[T]] | None
    dependencies: tuple[Task[object], ...] = ()
    output_schema: dict[str, object] | None = None
    _: KW_ONLY
    lane: str = "default"
    weight: int = 1
    retry: wire.RetryPolicy | None = None
    _build: Callable[[object], Sequence[Task[object]]] | None = None


@dataclass(frozen=True)
class VerificationLoop:
    body: Task[object]
    repair_id: str
    repair_fn: Callable[[Context], Awaitable[object]]
    max_iterations: int

    def __post_init__(self) -> None:
        if not isinstance(self.repair_id, str) or not callable(self.repair_fn):
            raise TypeError("Expected a repair ID and callback, not a task")


def expand[S, T](id: str, source: Task[S], build: Callable[[S], Sequence[Task[T]]]) -> Task[dict[str, T]]:
    """Build a child DAG from a manifest using run-unique IDs."""
    return Task(id, None, (source,), _build=lambda value: build(cast(S, value)))


def _lower(tasks: Sequence[Task[object]]) -> list[wire.Task]:
    definitions: list[wire.Task] = []
    for task in tasks:
        portable(task.output_schema)
        definition: wire.Task = {"id": task.id, "dependencies": [d.id for d in task.dependencies],
                                 "outputSchema": task.output_schema, "lane": task.lane, "weight": task.weight,
                                 "retry": task.retry}
        if task._build is not None:
            definition["expand"] = True
        definitions.append(definition)
    return definitions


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
    lease_id: str
    changed_paths: tuple[str, ...] | None = None


class WorkspaceCancelled(asyncio.CancelledError):
    """A Git mutation completed before cancellation could withdraw it."""

    def __init__(self, checkout: Checkout) -> None:
        self.checkout = checkout
        super().__init__("Workspace mutation completed during cancellation")


@dataclass(frozen=True)
class _Workspace:
    _session: Session
    _invocation: int | None

    async def _apply(self, operation: wire.Operation, lease_id: str | None = None) -> Checkout:
        try:
            response, cancelled = await self._session._wait_reply({
                "kind": "request", "id": next(self._session._ids), "method": "workspace.apply",
                "params": {"operation": operation, "invocation": self._invocation, "leaseId": lease_id},
            })
        except RuntimeFailure as exc:
            if exc.problem["code"] == "CANCELLED":
                raise asyncio.CancelledError() from exc
            raise
        info = response.get("workspace")
        if not info:
            raise RuntimeError("Missing workspace result")
        changes = info.get("changedPaths")
        checkout = Checkout(info["branch"], info["head"], info["baseSha"], info["clean"], info["leaseId"],
                            tuple(changes) if changes is not None else None)
        if cancelled:
            if operation["action"] in ("checkout", "private"):
                await self._session.use(checkout).release()
            elif operation["action"] in ("commit", "publish", "prune"):
                raise WorkspaceCancelled(checkout) from cancelled
            raise cancelled
        return checkout


class Workspace(_Workspace):
    async def checkout(self, branch: str, *, base: str, base_sha: str, expected_head: str | None = None) -> Checkout:
        return await self._apply({"action": "checkout", "branch": branch, "base": base,
                                  "baseSha": base_sha, "expectedHead": expected_head})

    async def private_checkout(self, revision: str, writable: bool = False) -> Checkout:
        return await self._apply({"action": "private", "revision": revision, "writable": writable})

    async def prune(self, branch: str, *, expected_head: str) -> None:
        await self._apply({"action": "prune", "branch": branch, "expectedHead": expected_head})


@dataclass(frozen=True)
class Leased(_Workspace):
    _lease_id: str

    async def verify(self) -> wire.Report:
        return await self._session._verify(self._invocation, self._lease_id)

    async def exec(self, launch: Launch) -> Execution:
        return await self._session._process(launch, None, self._invocation, self._lease_id)

    async def agent(self, launch: Launch, agent: Agent) -> AgentResult:
        return await self._session._agent(launch, agent, self._invocation, self._lease_id)

    async def inspect(self) -> Checkout:
        return await self._apply({"action": "inspect"}, self._lease_id)

    async def diff(self) -> Checkout:
        return await self._apply({"action": "diff"}, self._lease_id)

    async def commit(self, message: str, *, expected_head: str) -> Checkout:
        return await self._apply({"action": "commit", "message": message, "expectedHead": expected_head}, self._lease_id)

    async def publish(self, branch: str, *, expected_head: str) -> Checkout:
        return await self._apply({"action": "publish", "branch": branch, "expectedHead": expected_head}, self._lease_id)

    async def release(self) -> None:
        # Cleanup must outlive cancellation of the owning invocation.
        await self._session.workspace._apply({"action": "release"}, self._lease_id)


@dataclass(frozen=True)
class LeasedContext(Leased):
    _invocation: int

    async def check(self, commands: Sequence[Launch], *, policies: Sequence[wire.PolicyCheck] = (),
                    advisory: Sequence[int] = ()) -> Verification:
        return await self._session._check(commands, self._invocation, self._lease_id, policies, advisory)


@dataclass(frozen=True)
class Attempt:
    handle_id: int
    invocation: int
    task: str
    callback: str
    iteration: int
    retry: wire.Retry | None
    _: KW_ONLY
    parent_expansion: str | None = None
    context: object = None


@dataclass(frozen=True)
class CompletedAttempt(Attempt):
    output: object


@dataclass(frozen=True)
class SettledAttempt(Attempt):
    status: wire.AttemptStatus
    message: str | None


class Context(Outputs):
    def __init__(self, run: Run, attempt: Attempt, refs: dict[str, int], failures: list[wire.CheckFailure]):
        super().__init__(run._tasks, refs, run._values)
        self._session = run._session
        self.attempt = attempt
        self._invocation = attempt.invocation
        self.workspace = Workspace(self._session, self._invocation)
        self.iteration = attempt.iteration
        self.retry = attempt.retry
        self.failures = failures

    def use(self, lease: Checkout) -> LeasedContext:
        return LeasedContext(self._session, self._invocation, lease.lease_id)

    async def exec(self, launch: Launch) -> Execution:
        return await self._session._process(launch, None, self._invocation)

    async def agent(self, launch: Launch, agent: Agent) -> AgentResult:
        return await self._session._agent(launch, agent, self._invocation)

    async def check(self, commands: Sequence[Launch], *, policies: Sequence[wire.PolicyCheck] = (),
                    advisory: Sequence[int] = ()) -> Verification:
        return await self._session._check(commands, self._invocation, None, policies, advisory)


class RuntimeFailure(RuntimeError):
    def __init__(self, problem: wire.Problem):
        super().__init__(f"{problem['domain']}.{problem['code']}: {problem['message']}")
        self.problem = problem


class Run:
    def __init__(self, session: Session, tasks: Sequence[Task[object]], loops: Sequence[VerificationLoop],
                 context: object = None) -> None:
        self._context = context
        self._session = session
        self._completions: dict[int, CompletedAttempt] = {}
        self._attempts: dict[int, Attempt] = {}
        self._hooks: set[asyncio.Task[None]] = set()
        self._hook_errors: list[BaseException] = []
        self._tasks = {task.id: task for task in tasks}
        self._repairs = {loop.repair_id: loop.repair_fn for loop in loops}
        self._values: dict[int, object] = {}
        self._finished = asyncio.Event()
        self._cancelling = False
        self._active: dict[int, asyncio.Task[object]] = {}
        self._causes: dict[int | str, BaseException] = {}
        self._error: BaseException | None = None
        self._result: Outputs | None = None
        self._seq = 0
        self._handle: int

    @property
    def hook_errors(self) -> tuple[BaseException, ...]:
        return tuple(self._hook_errors)

    async def pause(self) -> None:
        await self._session._settle({
            "kind": "request", "id": next(self._session._ids), "method": "graph.pause",
            "params": {"handleId": self._handle},
        })

    async def resume(self) -> None:
        await self._session._settle({
            "kind": "request", "id": next(self._session._ids), "method": "graph.resume",
            "params": {"handleId": self._handle},
        })

    def _request_cancel(self) -> None:
        if not self._finished.is_set() and not self._cancelling:
            self._cancelling = True
            self._session._cancel(self._handle)

    async def _wait(self, *, cancelling: bool = False) -> None:
        # Event.wait gives each caller its own waiter. Wake it before the
        # next invocation, without shield's extra event-loop turn.
        cancelled = None
        while not self._finished.is_set():
            try:
                await self._finished.wait()
            except asyncio.CancelledError as exc:
                cancelled = exc
                self._request_cancel()
        if self._error and not (cancelling and isinstance(self._error, asyncio.CancelledError) and not self._hook_errors):
            raise self._error
        if cancelled:
            raise cancelled

    async def cancel(self) -> None:
        self._request_cancel()
        await self._wait(cancelling=True)

    async def result(self) -> Outputs:
        await self._wait()
        assert self._result is not None
        return self._result

    def _event(self, seq: int, event: wire.Action) -> None:
        self._seq += 1
        if self._seq != seq:
            raise RuntimeError("Unexpected event sequence")
        if event["type"] == "build":
            self._build(event["expansion"], event["source"])
        elif event["type"] == "assemble":
            self._values[event["reference"]] = {key: self._values[ref] for key, ref in event["entries"].items()}
        elif event["type"] == "invoke":
            invocation = event["invocation"]
            if invocation in self._active:
                raise RuntimeError("Duplicate invocation")
            name, completion = event["callback"], event["completion"]
            if completion not in ("native", "portable", "ignore"):
                raise RuntimeError("Unknown completion mode")
            task = self._tasks.get(name)
            callback = task.callback if task else self._repairs.get(name)
            if callback is None:
                raise RuntimeError("Unknown callback")
            attempt = Attempt(self._handle, invocation, event["task"], name,
                              event.get("iteration", 1), event.get("retry"),
                              parent_expansion=event.get("parentExpansion"), context=self._context)
            if self._session._settled is not None:
                self._attempts[invocation] = attempt
            ctx = Context(self, attempt, event["bindings"], event.get("failures", []))

            async def invoke() -> object:
                if self._cancelling or self._session._closing:
                    raise asyncio.CancelledError()
                if self._session._before is not None:
                    await self._session._before(attempt)
                    current = asyncio.current_task()
                    if self._cancelling or self._session._closing or (current and current.cancelling()):
                        raise asyncio.CancelledError()
                return await callback(ctx)

            active = self._active[invocation] = asyncio.create_task(invoke())
            # A task cancelled before its first poll never enters the coroutine.
            active.add_done_callback(lambda done: self._respond(attempt, completion, done))
        elif event["type"] == "attemptCompleted":
            completed = self._completions.pop(event["invocation"])
            hook = asyncio.create_task(self._complete(completed))
            self._hooks.add(hook)
            hook.add_done_callback(self._hook_done)
        elif event["type"] == "attemptSettled":
            self._completions.pop(event["invocation"], None)
            if event["status"] != "success":
                self._values.pop(event["invocation"], None)
            observer = self._session._settled
            if observer is None:
                return
            attempt = self._attempts.pop(event["invocation"])
            notification = SettledAttempt(**vars(attempt), status=event["status"], message=event.get("message"))
            try:
                observer(notification)
            except (Exception, asyncio.CancelledError) as exc:
                asyncio.get_running_loop().call_exception_handler({"message": "Attempt observer failed", "exception": exc})
        elif event["type"] == "cancel":
            active = self._active.get(event["invocation"])
            if not active:
                raise RuntimeError("Unknown invocation")
            asyncio.get_running_loop().call_soon(active.cancel)
        elif event["type"] == "finish":
            self._completions.clear()
            outcome = event["outcome"]
            if outcome["status"] == "completed":
                self._result = Outputs(self._tasks, outcome["outputs"], self._values)
            elif outcome["status"] == "failed":
                self._error = RuntimeError(outcome["message"])
                origin = outcome.get("invocation") or outcome.get("builder")
                if origin is not None:
                    self._error.__cause__ = self._causes.get(origin)
            elif outcome["status"] == "cancelled":
                if self._hooks:
                    self._values.clear()
                    self._session._draining.add(self)
                    return
                self._cancelled()
            else:
                raise RuntimeError("Unknown outcome")
            self._values.clear()
            self._finished.set()
        else:
            raise RuntimeError("Unknown runtime action")

    def _hook_done(self, hook: asyncio.Task[None]) -> None:
        self._hooks.discard(hook)
        if not self._hooks and self in self._session._draining:
            self._session._draining.remove(self)
            self._cancelled()
            self._finished.set()

    def _cancelled(self) -> None:
        self._error = asyncio.CancelledError()
        if self._hook_errors:
            self._error.__cause__ = (self._hook_errors[0] if len(self._hook_errors) == 1
                                     else BaseExceptionGroup("Completion hooks failed", self._hook_errors))

    def _build(self, expansion: str, source: int) -> None:
        build = self._tasks[expansion]._build
        if build is None:
            raise RuntimeError("Unknown expansion")
        value = self._values[source]
        try:
            children = build(value)
            tasks = _lower(children)
            for child in children:
                self._tasks.setdefault(child.id, child)
            # Encoding and the logical budget check are part of building, before enqueue.
            self._session._send({
                "kind": "request", "id": next(self._session._ids), "method": "graph.built",
                "params": {"handleId": self._handle, "expansion": expansion, "tasks": tasks},
            }).add_done_callback(self._session._accepted)
        except (Exception, asyncio.CancelledError) as cause:
            self._causes[expansion] = cause
            self._session._control({
                "kind": "request", "id": next(self._session._ids), "method": "graph.built",
                "params": {"handleId": self._handle, "expansion": expansion, "tasks": [], "error": "build failed"},
            })

    async def _complete(self, event: CompletedAttempt) -> None:
        success = False
        try:
            hook = self._session._completed
            if hook is None:
                raise RuntimeError("Unexpected attempt completion")
            await hook(event)
            success = True
        except (Exception, asyncio.CancelledError) as exc:
            self._hook_errors.append(exc)
            self._causes[event.invocation] = exc
        self._session._control({
            "kind": "request", "id": next(self._session._ids), "method": "graph.acknowledge",
            "params": {"handleId": self._handle, "invocation": event.invocation, "success": success},
        })

    def _respond(self, attempt: Attempt, completion: wire.CompletionMode, done: asyncio.Task[object]) -> None:
        invocation = attempt.invocation
        error = None
        output = None
        try:
            value = done.result()
            if completion == "portable":
                output = wire.Completion(value=portable(value))
            if output and len(_encode(output)) > self._session._limits["logicalBytes"] - _LIMIT:
                raise ValueError("Output exceeds negotiated budget")
            if completion != "ignore":
                self._values[invocation] = output["value"] if output else value
            if self._session._completed is not None:
                result = deepcopy(output["value"]) if output else self._values.get(invocation)
                self._completions[invocation] = CompletedAttempt(**vars(attempt), output=result)
        except (Exception, asyncio.CancelledError) as exc:
            self._causes[invocation] = exc
            output = None
            error = f"Callback {attempt.callback} failed"
        # A cancellation can cross a response in flight.
        cause = self._causes.get(invocation)
        agent_failure = isinstance(cause, AgentError) and cause.execution.invocation == invocation
        accepted = self._session._respond(self._handle, invocation, error, output, agent_failure)
        if accepted:
            accepted.add_done_callback(lambda _: self._active.pop(invocation))

    def _fail(self, error: Exception) -> None:
        for hook in self._hooks:
            hook.cancel()
        for active in self._active.values():
            active.cancel()
        self._error = error
        self._finished.set()


def _encode(value: object) -> bytes:
    return json.dumps(value, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode()


class Session:
    def __init__(self, *, runtime: str | None = None, policy: wire.Policy | None = None, repository: str | None = None,
                 lanes: dict[str, int] | None = None,
                 on_before_attempt: Callable[[Attempt], Awaitable[None]] | None = None,
                 on_attempt_completed: Callable[[CompletedAttempt], Awaitable[None]] | None = None,
                 on_attempt_settled: Callable[[SettledAttempt], None] | None = None) -> None:
        if runtime is None:
            runtime = str(Path(__file__).with_name("cadre-runtime"))
        if not Path(runtime).is_absolute():
            raise ValueError("Expected an absolute runtime path")
        self._runtime = runtime
        self._policy = policy
        self._repository = repository
        self._lanes = lanes
        self._before = on_before_attempt
        self._completed = on_attempt_completed
        self._settled = on_attempt_settled
        self._settlements = False
        self.workspace = Workspace(self, None)
        self._limits: wire.StreamLimits
        self._ids = itertools.count(1)
        self._pending: dict[int, tuple[asyncio.Future[wire.ResultBody], Run | None]] = {}
        self._outbox: deque[tuple[int, bytes, bool]] = deque()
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

    async def __aenter__(self) -> Session:
        if self._child or self._closing:
            raise RuntimeError("Session already used")
        self._child = await asyncio.create_subprocess_exec(
            self._runtime, "serve", stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE, limit=_LIMIT,
        )
        assert self._child.stdout and self._child.stderr
        self._diagnostics = asyncio.create_task(self._drain(self._child.stderr))
        self._reader = asyncio.create_task(self._read(self._child.stdout))
        try:
            async with asyncio.timeout(5):
                portable(self._lanes)
                hello = await self._send({
                    "kind": "request", "id": next(self._ids), "method": "runtime.hello",
                    "params": {"protocolVersion": _PROTOCOL, "policy": self._policy, "repository": self._repository,
                               "lanes": self._lanes},
                })
            if (hello.get("protocolVersion") != _PROTOCOL or hello.get("maxFrameBytes") != _LIMIT
                    or "tasks" not in hello.get("capabilities", [])
                    or (self._completed is not None and "attemptHooks" not in hello.get("capabilities", []))
                    or (self._settled is not None and "attemptSettled" not in hello.get("capabilities", []))
                    or (self._lanes is not None and "lanes" not in hello.get("capabilities", []))
                    or (self._policy and "sandbox" not in hello.get("capabilities", []))
                    or (self._repository and "workspace" not in hello.get("capabilities", []))):
                raise RuntimeError("Incompatible runtime")
            bounds = hello.get("streamLimits")
            self._settlements = "attemptSettled" in hello.get("capabilities", [])
            if not bounds or not (0 < bounds["chunkBytes"] <= _LIMIT // 2 and 0 < bounds["captureBytes"] <= _LIMIT
                                  and _LIMIT <= bounds["logicalBytes"] <= 0xffffffff and 0 < bounds["inFlightBytes"] <= 0xffffffff
                                  and bounds["resultBytes"] > 0
                                  and 0 < bounds["admissionPending"] < bounds["maxPending"]
                                  and 0 < bounds["maxGrants"] <= bounds["maxPending"]
                                  and isinstance(bounds["admissionMethods"], list)
                                  and isinstance(bounds["replyMethods"], list)):
                raise RuntimeError("Incompatible stream limits")
            self._limits = bounds
            return self
        except BaseException:
            await self._stop()
            raise

    def use(self, lease: Checkout) -> Leased:
        return Leased(self, None, lease.lease_id)

    async def verify(self) -> wire.Report:
        return await self._verify(None, None)

    async def _verify(self, invocation: int | None, lease_id: str | None) -> wire.Report:
        response = await self._settle({
            "kind": "request", "id": next(self._ids), "method": "sandbox.verify",
            "params": {"invocation": invocation, "leaseId": lease_id},
        })
        report = response.get("execution")
        if not report or not report.get("proof") or response.get("invocation") != invocation:
            raise RuntimeError("Missing confinement proof")
        return report

    async def _check(self, commands: Sequence[Launch], invocation: int, lease_id: str | None,
                     policies: Sequence[wire.PolicyCheck], advisory: Sequence[int]) -> Verification:
        response = await self._settle({
            "kind": "request", "id": next(self._ids), "method": "sandbox.check",
            "params": {"commands": list(commands), "invocation": invocation, "leaseId": lease_id,
                       "policies": list(policies), "advisory": list(advisory)},
        })
        verification = response.get("verification")
        if not verification or response.get("invocation") != invocation:
            raise RuntimeError("Unexpected verification result")
        if verification.get("errorCode") is not None:
            raise VerificationError(verification)
        return verification

    async def _wait_reply(self, request: wire.Request) -> tuple[wire.ResultBody, asyncio.CancelledError | None]:
        return await _shield(self._send(request), lambda: self._stop_request(request["id"]))

    async def _settle(self, request: wire.Request) -> wire.ResultBody:
        result, cancelled = await self._wait_reply(request)
        if cancelled:
            raise cancelled
        return result

    async def exec(self, launch: wire.Launch) -> Execution:
        return await self._process(launch, None, None)

    async def agent(self, launch: Launch, agent: Agent) -> AgentResult:
        return await self._agent(launch, agent, None)

    async def _agent(self, launch: Launch, agent: Agent, invocation: int | None,
                     lease_id: str | None = None) -> AgentResult:
        requested = agent.get("output")
        portable(requested, max_depth=49)
        execution = await self._process(launch, agent, invocation, lease_id)
        outcome = execution.report.get("agent")
        if not outcome or execution.report["status"] != "completed":
            raise AgentError(execution)
        output = outcome.get("output")
        log = outcome.get("transcript")
        if ((output and output["mode"]) != (requested and requested["mode"]) or
                (agent.get("transcript") is not None and
                 (not log or not log["complete"] or log["id"] != agent.get("transcript")))):
            raise AgentError(execution, "INVALID_AGENT_OUTCOME")
        return AgentResult(execution.report, execution.stdout, execution.stderr, invocation,
                           output["value"] if output else None)

    def _stop_request(self, request_id: int) -> None:
        self._control({"kind": "request", "id": next(self._ids), "method": "runtime.stop",
                       "params": {"requestId": request_id}})

    async def _process(self, launch: Launch, agent: Agent | None, invocation: int | None,
                       lease_id: str | None = None) -> Execution:
        request_id = next(self._ids)
        request: wire.Request
        if agent is None:
            request = {"kind": "request", "id": request_id, "method": "sandbox.exec",
                       "params": {"launch": launch, "invocation": invocation, "leaseId": lease_id}}
        else:
            request = {"kind": "request", "id": request_id, "method": "agent.run",
                       "params": {"launch": launch, "agent": agent, "invocation": invocation, "leaseId": lease_id}}
        result, cancelled = await self._wait_reply(request)
        if "execution" not in result or result.get("invocation") != invocation:
            raise RuntimeError("Unexpected process result")
        report = result["execution"]
        stdout = base64.b64decode(result["stdout"], validate=True)
        stderr = base64.b64decode(result["stderr"], validate=True)
        if max(len(stdout), len(stderr)) > self._limits["captureBytes"]:
            raise RuntimeError("Invalid command capture")
        execution = Execution(report, stdout, stderr, invocation)
        if cancelled:
            raise ExecutionCancelled(execution)
        return execution

    async def plan(self, tasks: Sequence[Task[object]]) -> wire.GraphPlan:
        response = await self._settle({
            "kind": "request", "id": next(self._ids), "method": "graph.plan", "params": {"tasks": _lower(tasks)},
        })
        plan = response.get("plan")
        if not plan:
            raise RuntimeError("Missing graph plan")
        return plan

    async def run_slot[T](self, fn: Callable[[Context], Awaitable[T]], *, lane: str = "default",
                          weight: int = 1, priority: int = 0, context: object = None) -> T:
        slot = Task("slot", fn, lane=lane, weight=weight)
        run = await self.start([slot], priority=priority, context=context)
        return (await run.result()).output(slot)

    async def start(self, tasks: Sequence[Task[object]], *, priority: int = 0,
                    loops: Sequence[VerificationLoop] = (), context: object = None) -> Run:
        if self._closing:
            raise RuntimeError("Session is closing")
        run = Run(self, tasks, loops, context)
        request: wire.Request = {
            "kind": "request", "id": next(self._ids), "method": "graph.start",
            "params": {"tasks": _lower(tasks), "priority": priority, "awaitCompletion": self._completed is not None,
                       "loops": [{"body": loop.body.id, "repair": loop.repair_id,
                                  "maxIterations": loop.max_iterations} for loop in loops]},
        }
        if self._settled is not None or (loops and self._settlements):
            request["params"]["observeAttempts"] = True
        started = self._send(request, run)
        _, cancelled = await _shield(started)
        if cancelled:
            await run.cancel()
            raise cancelled
        return run

    def _send(self, request: wire.Request, run: Run | None = None) -> asyncio.Future[wire.ResultBody]:
        if self._failure:
            raise self._failure
        if self._closing and request["method"] != "runtime.close":
            raise RuntimeError("Session is closing")
        if not self._child or not self._child.stdin:
            raise RuntimeError("Session not open")
        data = _encode(request)
        stdin = self._child.stdin
        limits = None if request["method"] == "runtime.hello" else self._limits
        logical = limits["logicalBytes"] if limits else _LIMIT - 1
        if len(data) > logical:
            raise ValueError("Request exceeds logical budget")
        reply = limits is not None and request["method"] in limits["replyMethods"]
        if limits:
            window = limits["inFlightBytes"]
            admission = request["method"] in limits["admissionMethods"]
            if request["method"] == "workspace.apply" and request["params"]["operation"]["action"] == "release":
                admission = False
            # Allow one oversized admission on an idle pipe. Reserve a control window and one reply per grant.
            total = self._queued_bytes + self._reply_bytes + stdin.transport.get_write_buffer_size()
            pressured = len(self._pending) >= limits["admissionPending"] or (total > 0 and total + len(data) > window)
            full = (self._reply_bytes + len(data) > limits["maxGrants"] * logical if reply
                    else self._queued_bytes + len(data) > max(logical, window) + max(_LIMIT, window))
            if full or len(self._pending) >= limits["maxPending"] or (admission and pressured):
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
                    or len(part) != min(self._limits["chunkBytes"], total - offset) or len(self._transfers) > 128):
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
