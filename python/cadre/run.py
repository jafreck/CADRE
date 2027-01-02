from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable, Mapping, Sequence
from copy import deepcopy
from dataclasses import KW_ONLY, dataclass, replace
from inspect import iscoroutine
from typing import TYPE_CHECKING, Literal, TypedDict, Unpack, cast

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
    _scoped: bool = False
    _control: _Branch | _Loop | None = None
    _origin: Task[object] | None = None


class _Options(TypedDict, total=False):
    lane: str
    weight: int
    retry: wire.RetryPolicy | None


def task[T](id: str, callback: Callable[[Context], Awaitable[T]], dependencies: Sequence[Task[object]] = (),
            output_schema: dict[str, object] | None = None, **options: Unpack[_Options]) -> Task[T]:
    return Task(id, callback, tuple(dependencies), output_schema, **options)


def agent_task(id: str, launch: Launch, agent: Agent, dependencies: Sequence[Task[object]] = (),
               **options: Unpack[_Options]) -> Task[AgentResult]:
    """Run an agent under this attempt's invocation, with retries only when requested."""
    return task(id, lambda ctx: ctx.agent(launch, agent), dependencies, **options)


def command_task(id: str, launch: Launch, dependencies: Sequence[Task[object]] = (),
                 **options: Unpack[_Options]) -> Task[Execution]:
    """Return the full execution even on nonzero exit; inspect its report to enforce success."""
    return task(id, lambda ctx: ctx.exec(launch), dependencies, **options)


def chain[*Tasks](*tasks: *Tasks) -> tuple[*Tasks]:
    """Add sequential dependencies without changing definitions or their output references."""
    result: list[Task[object]] = []
    for current in tasks:
        if not isinstance(current, Task):
            raise TypeError("Expected tasks to chain")
        if result and all(d.id != result[-1].id for d in current.dependencies):
            current = replace(current, dependencies=(*current.dependencies, result[-1]), _origin=current)
        result.append(current)
    return cast(tuple[*Tasks], tuple(result))


@dataclass(frozen=True)
class BranchResult:
    selected: str | None
    outputs: dict[str, object]


@dataclass(frozen=True)
class _Branch:
    select: Callable[[Outputs], str | bool | None]
    cases: Mapping[str, Sequence[Task[object]]]


def branch(id: str, select: Callable[[Outputs], str | bool | None], cases: Mapping[str, Sequence[Task[object]]],
           dependencies: Sequence[Task[object]] = ()) -> Task[BranchResult]:
    """Choose one local DAG by name, True/False for then/else, or None to skip."""
    return Task(id, None, tuple(dependencies), _control=_Branch(select, cases))


@dataclass(frozen=True)
class LoopResult:
    iterations: Sequence[dict[str, object]]
    reason: Literal["while", "until", "exhausted"]


@dataclass(frozen=True)
class _Loop:
    body: Sequence[Task[object]] | Callable[[LoopState], Sequence[Task[object]]]
    max_iterations: int
    while_: Callable[[LoopState], bool] | None
    until: Callable[[LoopState], bool] | None
    require_convergence: bool
    recover: Callable[[Context, BaseException], Awaitable[object]] | None


def loop(id: str, body: Sequence[Task[object]] | Callable[[LoopState], Sequence[Task[object]]], *,
         max_iterations: int, dependencies: Sequence[Task[object]] = (),
         while_: Callable[[LoopState], bool] | None = None, until: Callable[[LoopState], bool] | None = None,
         require_convergence: bool = False,
         recover: Callable[[Context, BaseException], Awaitable[object]] | None = None) -> Task[LoopResult]:
    """Test while_ before each body and until after each successful body, including the last."""
    control = _Loop(body, max_iterations, while_, until, require_convergence, recover)
    return Task(id, None, tuple(dependencies), _control=control)


@dataclass(frozen=True)
class VerificationLoop:
    body: Task[object]
    repair_id: str
    repair_fn: Callable[[Context], Awaitable[object]]
    max_iterations: int
    repair_lane: str | None = None

    def __post_init__(self) -> None:
        if not isinstance(self.repair_id, str) or not callable(self.repair_fn):
            raise TypeError("Expected a repair ID and callback, not a task")


def expand[S, T](id: str, source: Task[S], build: Callable[[S], Sequence[Task[T]]]) -> Task[dict[str, T]]:
    """Build a child DAG from a manifest using IDs unique in the enclosing scope."""
    return Task(id, None, (source,), _build=lambda value: build(cast(S, value)))


def _item_id(source: Task[object], index: int) -> str:
    key = str(index)
    return f"i{key}" if key == source.id else key


def map[S, T](id: str, source: Task[Sequence[S]], async_fn: Callable[[S, int, Context], Awaitable[T]],
              **options: Unpack[_Options]) -> Task[list[T]]:
    """Run one independent callback per item, collecting outputs in input order."""
    def child(index: int, item: S) -> Task[T]:
        return Task(_item_id(source, index), lambda ctx: async_fn(item, index, ctx), (source,))

    def build(value: object) -> list[Task[T]]:
        if not isinstance(value, Sequence):
            raise TypeError("Expected a sequence as map input")
        return [child(i, item) for i, item in enumerate(cast(Sequence[S], value))]

    return Task(id, None, (source,), _build=build, _scoped=True, **options)


def _lower(tasks: Sequence[Task[object]]) -> list[wire.Task]:
    definitions: list[wire.Task] = []
    for task in tasks:
        if task._build is None and task._control is None and not callable(task.callback):
            raise TypeError("Expected a task callback")
        portable(task.output_schema)
        definition: wire.Task = {"id": task.id, "dependencies": [d.id for d in task.dependencies],
                                 "outputSchema": task.output_schema, "lane": task.lane, "weight": task.weight,
                                 "retry": task.retry}
        if task._build is not None:
            definition["expand"] = True
            if task._scoped:
                definition["scoped"] = True
        control = task._control
        if isinstance(control, _Branch):
            definition["control"] = {"kind": "branch"}
        elif isinstance(control, _Loop):
            definition["control"] = {"kind": "loop", "maxIterations": control.max_iterations,
                                     "requireConvergence": control.require_convergence,
                                     "recover": control.recover is not None}
        definitions.append(definition)
    return definitions


class Outputs:
    def __init__(self, tasks: dict[str, Task[object]], refs: dict[str, int],
                 values: dict[int, object]) -> None:
        self._outputs: dict[Task[object], object] = {}
        for key, ref in refs.items():
            current = tasks[key]
            while current is not None:
                self._outputs[current] = values[ref]
                current = current._origin

    def output[T](self, task: Task[T]) -> T:
        return cast(T, self._outputs[task])


class LoopState(Outputs):
    """Parent dependencies, one-based iteration, and outputs from the latest successful body."""

    def __init__(self, tasks: dict[str, Task[object]], refs: dict[str, int], values: dict[int, object],
                 iteration: int, previous: dict[str, object] | None) -> None:
        super().__init__(tasks, refs, values)
        self.iteration = iteration
        self.previous = previous


def _sync[T](value: T) -> T:
    if iscoroutine(value):
        value.close()
        raise TypeError("Expected a synchronous graph builder or selector")
    return value


def _predicate(value: bool) -> bool:
    if not isinstance(_sync(value), bool):
        raise TypeError("Loop predicates must return bool")
    return value


@dataclass(frozen=True)
class Checkout:
    branch: str
    head: str
    base_sha: str
    clean: bool
    lease_id: str
    changed_paths: tuple[str, ...] | None = None
    changes: wire.Changes | None = None
    staged_tree: str | None = None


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
                            tuple(changes) if changes is not None else None, info.get("changes"), info.get("stagedTree"))
        if cancelled:
            if operation["action"] in ("checkout", "private"):
                await self._session.use(checkout).release()
            elif operation["action"] in ("commit", "publish", "prune", "discard", "stage"):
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

    async def status(self) -> Checkout:
        return await self._apply({"action": "status"}, self._lease_id)

    async def discard(self, *, expected_head: str) -> Checkout:
        return await self._apply({"action": "discard", "expectedHead": expected_head}, self._lease_id)

    async def stage(self, *, expected_head: str) -> Checkout:
        return await self._apply({"action": "stage", "expectedHead": expected_head}, self._lease_id)

    async def commit(self, message: str, *, expected_head: str, expected_tree: str | None = None) -> Checkout:
        operation: wire.Operation = {"action": "commit", "message": message, "expectedHead": expected_head}
        if expected_tree is not None:
            operation["expectedTree"] = expected_tree
        return await self._apply(operation, self._lease_id)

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
    scope: int = 0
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
    def __init__(self, run: Run, attempt: Attempt, refs: dict[str, int], failures: list[wire.CheckFailure],
                 bindings_scope: int):
        super().__init__(run._tasks[bindings_scope], refs, run._values)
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
        self._tasks = {0: {task.id: task for task in tasks}}
        self._selected: dict[tuple[int, str], str | None] = {}
        self._iterations: dict[tuple[int, str], list[dict[str, object]]] = {}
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
        if event["type"] == "build" or event["type"] == "decide":
            self._build(event)
        elif event["type"] == "assemble":
            expansion = self._tasks[event.get("scope") or 0][event["expansion"]]
            entries = self._entries(event["entries"])
            self._values[event["reference"]] = (
                [entries[_item_id(expansion.dependencies[0], i)] for i in range(len(entries))]
                if expansion._scoped else entries
            )
        elif event["type"] == "resolved":
            key = (event["scope"], event["task"])
            reason = event["reason"]
            if reason in ("selected", "skip"):
                self._values[event["reference"]] = BranchResult(self._selected.pop(key), self._entries(event["entries"]))
            else:
                self._values[event["reference"]] = LoopResult(self._iterations.pop(key), reason)
        elif event["type"] == "invoke":
            invocation = event["invocation"]
            if invocation in self._active:
                raise RuntimeError("Duplicate invocation")
            name, completion = event["callback"], event["completion"]
            if completion not in ("native", "portable", "ignore"):
                raise RuntimeError("Unknown completion mode")
            scope = event.get("scope") or 0
            bindings_scope = scope
            if recovery := event.get("recovery"):
                bindings_scope = recovery["scope"]
                control = self._tasks[bindings_scope][recovery["task"]]._control
                if not isinstance(control, _Loop) or not control.recover:
                    raise RuntimeError("Unexpected recovery")
                cause = self._causes.pop(recovery["failure"], RuntimeError("Loop body failed"))
                recover = control.recover

                def repair(ctx: Context) -> Awaitable[object]:
                    return recover(ctx, cause)

                callback = repair
            else:
                task = self._tasks[scope].get(name)
                callback = task.callback if task else self._repairs.get(name) if scope == 0 else None
            if callback is None:
                raise RuntimeError("Unknown callback")
            attempt = Attempt(self._handle, invocation, event["task"], name,
                              event.get("iteration", 1), event.get("retry"),
                              scope=scope, parent_expansion=event.get("parentExpansion"), context=self._context)
            if self._session._settled is not None:
                self._attempts[invocation] = attempt
            ctx = Context(self, attempt, event["bindings"], event.get("failures", []), bindings_scope)
            approval_failed = False

            async def invoke() -> object:
                nonlocal approval_failed
                if self._cancelling or self._session._closing:
                    raise asyncio.CancelledError()
                if self._session._before is not None:
                    try:
                        await self._session._before(attempt)
                    except (Exception, asyncio.CancelledError):
                        approval_failed = True
                        raise
                    current = asyncio.current_task()
                    if self._cancelling or self._session._closing or (current and current.cancelling()):
                        raise asyncio.CancelledError()
                return await callback(ctx)

            active = self._active[invocation] = asyncio.create_task(invoke())
            # A task cancelled before its first poll never enters the coroutine.
            active.add_done_callback(lambda done: self._respond(attempt, completion, done, approval_failed))
        elif event["type"] == "attemptCompleted":
            completed = self._completions.pop(event["invocation"])
            hook = asyncio.create_task(self._complete(completed))
            self._hooks.add(hook)
            hook.add_done_callback(self._hook_done)
        elif event["type"] == "attemptSettled":
            if event["status"] != "failed":
                self._causes.pop(event["invocation"], None)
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
                self._result = Outputs(self._tasks[0], outcome["outputs"], self._values)
            elif outcome["status"] == "failed":
                self._error = RuntimeError(outcome["message"])
                origin = outcome.get("invocation") or outcome.get("builder")
                if origin is not None:
                    self._error.__cause__ = self._causes.get(origin)
            elif outcome["status"] == "cancelled":
                if not self._hooks:
                    self._cancelled()
            else:
                raise RuntimeError("Unknown outcome")
            self._values.clear()
            self._tasks.clear()
            self._causes.clear()
            self._repairs.clear()
            self._context = None
            self._iterations.clear()
            self._selected.clear()
            if outcome["status"] == "cancelled" and self._hooks:
                self._session._draining.add(self)
                return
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

    def _entries(self, refs: dict[str, int]) -> dict[str, object]:
        return {key: self._values[ref] for key, ref in refs.items()}

    def _decide(self, event: wire.Action3, parent: Task[object]) -> tuple[wire.Decision, Sequence[Task[object]]]:
        key = (event["scope"], event["task"])
        tasks, bindings = self._tasks[event["scope"]], event["bindings"]
        control = parent._control
        if isinstance(control, _Branch):
            choice = _sync(control.select(Outputs(tasks, bindings, self._values)))
            if isinstance(choice, bool):
                choice = "then" if choice else "else"
            self._selected[key] = choice
            if choice is None:
                return "skip", ()
            if not isinstance(choice, str) or choice not in control.cases:
                raise ValueError("Unknown branch case")
            return "run", control.cases[choice]
        if not isinstance(control, _Loop):
            raise RuntimeError("Unknown control")
        history = self._iterations.setdefault(key, [])
        iteration = event["iteration"]
        previous = event.get("previous")
        if previous is not None:
            history.append(self._entries(previous))
            completed = LoopState(tasks, bindings, self._values, iteration, history[-1])
            if control.until is not None and _predicate(control.until(completed)):
                return "until", ()
            return "continue", ()
        state = LoopState(tasks, bindings, self._values, iteration, history[-1] if history else None)
        if control.while_ is not None and not _predicate(control.while_(state)):
            return "while", ()
        return "run", control.body(state) if callable(control.body) else control.body

    def _build(self, event: wire.Action1 | wire.Action3) -> None:
        scope = event.get("scope") or 0
        child_scope = event.get("childScope") or scope
        expansion = event["expansion"] if event["type"] == "build" else event["task"]
        tasks = self._tasks[scope]
        parent = tasks[expansion]
        decision = None
        try:
            if self._cancelling or self._session._closing:
                raise asyncio.CancelledError()
            if event["type"] == "build":
                if parent._build is None:
                    raise RuntimeError("Unknown expansion")
                children = parent._build(self._values[event["source"]])
                dependencies = [parent.dependencies[0].id]
            else:
                decision, children = self._decide(event, parent)
                dependencies = event["bindings"].keys()
            children = tuple(_sync(children))
            definitions = _lower(children)
            if children and child_scope != scope:
                self._tasks[child_scope] = {name: tasks[name] for name in dependencies}
            for child in children:
                self._tasks[child_scope].setdefault(child.id, child)
            # Encoding and the logical budget check are part of building, before enqueue.
            self._session._send({
                "kind": "request", "id": next(self._session._ids), "method": "graph.built",
                "params": {"handleId": self._handle, "expansion": expansion, "childScope": child_scope,
                           "tasks": definitions, "decision": decision},
            }).add_done_callback(self._session._accepted)
        except (Exception, asyncio.CancelledError) as cause:
            self._causes[expansion] = cause
            self._session._control({
                "kind": "request", "id": next(self._session._ids), "method": "graph.built",
                "params": {"handleId": self._handle, "expansion": expansion, "childScope": child_scope,
                           "tasks": [], "error": "build failed"},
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

    def _respond(self, attempt: Attempt, completion: wire.CompletionMode, done: asyncio.Task[object],
                 approval_failed: bool) -> None:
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
        if approval_failed:
            accepted = self._session._control({
                "kind": "request", "id": next(self._session._ids), "method": "graph.respond",
                "params": {"handleId": self._handle, "invocation": invocation, "error": error, "approvalFailed": True},
            })
        else:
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
