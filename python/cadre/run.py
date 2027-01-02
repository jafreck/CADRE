from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable, Sequence
from copy import deepcopy
from dataclasses import KW_ONLY, dataclass
from typing import TYPE_CHECKING, cast

from . import wire
from .portable import portable
from .transport import RuntimeFailure, _encode, _LIMIT
from .wire import Agent, Launch, Verification

if TYPE_CHECKING:
    from . import Session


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
