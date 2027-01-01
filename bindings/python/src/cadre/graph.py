"""Idiomatic Python asyncio graph scheduler and DSL backed by sans-I/O Rust `cadre-graph`."""

from __future__ import annotations

import asyncio
import copy
import json
import math
import re
from collections.abc import Awaitable, Callable, Mapping, Sequence
from dataclasses import dataclass, field, replace
from datetime import datetime, timezone
from typing import Any, Generic, Literal, Protocol, TypeVar

from cadre._native import (
    PyLanePool,
    PyRunEngine,
    evaluate_retry_decision as _native_evaluate_retry_decision,
    invalidate_graph_checkpoint as _native_invalidate_graph_checkpoint,
    is_valid_graph_segment as _native_is_valid_graph_segment,
    plan_dag as _native_plan_dag,
    validate_graph_checkpoint as _native_validate_graph_checkpoint,
)
from cadre.agent import AgentRequest, AgentResponse, AgentRunner, is_transient_error_kind
from cadre.errors import (
    GraphError,
    GraphLoopExhaustionError,
    GraphTimeoutError,
    decode_cadre_error,
    rethrow_cadre_error,
)
from cadre.sandbox import CancelToken

T = TypeVar("T")
TContext = TypeVar("TContext")
TOutput = TypeVar("TOutput")
TManifest = TypeVar("TManifest")
TItem = TypeVar("TItem")

FailurePolicy = Literal["fail-fast", "continue"]
BackoffKind = Literal["fixed", "linear", "exponential"]
RunWhenMode = Literal["all-succeeded", "all-settled", "any-failed"]
NodeKind = Literal["task", "branch", "loop", "expand"]
NodeStatus = Literal["pending", "running", "completed", "failed", "skipped", "cancelled"]
GraphRunStatus = Literal["completed", "failed", "cancelled", "timed-out"]
GraphCheckpoint = dict[str, Any]

_ITER_SEGMENT_RE = re.compile(r"^iter-(\d+)$")


def _now_iso() -> str:
    return datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")


def _is_finite_json(value: Any) -> bool:
    if value is None or isinstance(value, (bool, str, int)):
        return True
    if isinstance(value, float):
        return math.isfinite(value)
    if isinstance(value, (list, tuple)):
        return all(_is_finite_json(v) for v in value)
    if isinstance(value, dict):
        return all(isinstance(k, str) and _is_finite_json(v) for k, v in value.items())
    return False


def _try_clone_finite_json(value: Any) -> tuple[bool, Any]:
    if not _is_finite_json(value):
        return False, None
    try:
        return True, json.loads(json.dumps(value, allow_nan=False))
    except (TypeError, ValueError):
        return False, None


def _clone_json_strict(value: Any, label: str = "value") -> Any:
    ok, cloned = _try_clone_finite_json(value)
    if not ok:
        raise GraphError(
            f"{label} must be finite JSON-serializable data",
            code="GRAPH_NON_FINITE_VALUE",
        )
    return cloned


async def _maybe_await(val: Any) -> Any:
    if asyncio.iscoroutine(val) or isinstance(val, Awaitable):
        return await val
    return val


# ============================================================================
# Public types & DSL
# ============================================================================


class NodeRef(Generic[T]):
    """Typed handle referencing a graph node's output."""

    id: str


NodeDependency = str | NodeRef[Any]


@dataclass(frozen=True)
class RetryPolicy:
    max_attempts: int = 1
    max_infra_retries: int | None = None
    backoff: BackoffKind = "exponential"
    base_delay_ms: int = 500
    max_delay_ms: int = 30_000
    is_transient: Callable[[BaseException], bool] | None = None
    should_retry: Callable[[BaseException, int], bool] | None = None
    retry_after_ms: Callable[[BaseException], int | float | None] | None = None
    on_retry: Callable[[dict[str, Any]], Any] | None = None

    def to_wire(self) -> dict[str, Any]:
        max_infra = (
            self.max_infra_retries
            if self.max_infra_retries is not None
            else (5 if self.is_transient is not None else 0)
        )
        if not isinstance(self.max_attempts, int) or isinstance(self.max_attempts, bool) or self.max_attempts < 1:
            raise GraphError(
                f"RetryPolicy.max_attempts must be an integer >= 1 (received {self.max_attempts})",
                code="GRAPH_INVALID_DEFINITION",
            )
        if not isinstance(max_infra, int) or isinstance(max_infra, bool) or max_infra < 0:
            raise GraphError(
                f"RetryPolicy.max_infra_retries must be an integer >= 0 (received {max_infra})",
                code="GRAPH_INVALID_DEFINITION",
            )
        return {
            "maxAttempts": self.max_attempts,
            "maxInfraRetries": max_infra,
            "backoff": self.backoff,
            "baseDelayMs": self.base_delay_ms,
            "maxDelayMs": self.max_delay_ms,
        }


RunWhen = RunWhenMode | Callable[["TaskContext[Any]"], Any]
CatchHandler = Callable[["TaskContext[Any]", GraphError], Any]


@dataclass(frozen=True)
class TaskNode(NodeRef[TOutput], Generic[TContext, TOutput]):
    id: str
    run: Callable[["TaskContext[TContext]"], Any]
    depends_on: tuple[NodeDependency, ...] = ()
    lane: str = "default"
    slots: int = 1
    weight: float = 1.0
    timeout_ms: int | float | None = None
    retry: RetryPolicy | None = None
    run_when: RunWhen = "all-succeeded"
    catch: CatchHandler | None = None
    name: str | None = None
    description: str | None = None
    metadata: Mapping[str, Any] = field(default_factory=dict)
    kind: Literal["task"] = "task"


@dataclass(frozen=True)
class BranchNode(NodeRef[dict[str, Any]], Generic[TContext]):
    id: str
    select: Callable[["TaskContext[TContext]"], Any]
    cases: Mapping[str, Sequence["GraphNode[TContext]"]]
    depends_on: tuple[NodeDependency, ...] = ()
    weight: float = 1.0
    on_failure: FailurePolicy | None = None
    run_when: RunWhen = "all-succeeded"
    catch: CatchHandler | None = None
    kind: Literal["branch"] = "branch"


@dataclass(frozen=True)
class LoopNode(NodeRef[dict[str, Any]], Generic[TContext]):
    id: str
    max_iterations: int
    body: Sequence["GraphNode[TContext]"] | Callable[[int, "TaskContext[TContext]"], Any]
    while_: Callable[["TaskContext[TContext]", int], Any] | None = None
    until: Callable[["TaskContext[TContext]", int], Any] | None = None
    require_convergence: bool = False
    depends_on: tuple[NodeDependency, ...] = ()
    weight: float = 1.0
    on_failure: FailurePolicy | None = None
    run_when: RunWhen = "all-succeeded"
    catch: CatchHandler | None = None
    kind: Literal["loop"] = "loop"


@dataclass(frozen=True)
class ExpandNode(NodeRef[dict[str, Any]], Generic[TContext, TManifest]):
    id: str
    build: Callable[..., Any]
    discover: Callable[["TaskContext[TContext]"], Any] | None = None
    depends_on: tuple[NodeDependency, ...] = ()
    weight: float = 1.0
    on_failure: FailurePolicy | None = None
    run_when: RunWhen = "all-succeeded"
    catch: CatchHandler | None = None
    kind: Literal["expand"] = "expand"


GraphNode = TaskNode[TContext, Any] | BranchNode[TContext] | LoopNode[TContext] | ExpandNode[TContext, Any]


@dataclass(frozen=True)
class GraphDefinition(Generic[TContext]):
    id: str
    nodes: tuple[GraphNode[TContext], ...]
    description: str | None = None


def define_graph(
    id: str,
    nodes: Sequence[GraphNode[TContext]],
    *,
    description: str | None = None,
) -> GraphDefinition[TContext]:
    return GraphDefinition(id=id, nodes=tuple(nodes), description=description)


def task(
    id: str,
    run: Callable[["TaskContext[TContext]"], Any],
    *,
    depends_on: Sequence[NodeDependency] = (),
    lane: str = "default",
    slots: int = 1,
    weight: float = 1.0,
    timeout_ms: int | float | None = None,
    retry: RetryPolicy | None = None,
    run_when: RunWhen = "all-succeeded",
    catch: CatchHandler | None = None,
    name: str | None = None,
    description: str | None = None,
    metadata: Mapping[str, Any] | None = None,
) -> TaskNode[TContext, Any]:
    return TaskNode(
        id=id,
        run=run,
        depends_on=tuple(depends_on),
        lane=lane,
        slots=slots,
        weight=weight,
        timeout_ms=timeout_ms,
        retry=retry,
        run_when=run_when,
        catch=catch,
        name=name,
        description=description,
        metadata=dict(metadata) if metadata is not None else {},
    )


def branch(
    id: str,
    select: Callable[["TaskContext[TContext]"], Any],
    cases: Mapping[str, Sequence[GraphNode[TContext]]],
    *,
    depends_on: Sequence[NodeDependency] = (),
    weight: float = 1.0,
    on_failure: FailurePolicy | None = None,
    run_when: RunWhen = "all-succeeded",
    catch: CatchHandler | None = None,
) -> BranchNode[TContext]:
    return BranchNode(
        id=id,
        select=select,
        cases={k: tuple(v) for k, v in cases.items()},
        depends_on=tuple(depends_on),
        weight=weight,
        on_failure=on_failure,
        run_when=run_when,
        catch=catch,
    )


def loop(
    id: str,
    max_iterations: int,
    body: Sequence[GraphNode[TContext]] | Callable[[int, "TaskContext[TContext]"], Any],
    *,
    while_: Callable[["TaskContext[TContext]", int], Any] | None = None,
    until: Callable[["TaskContext[TContext]", int], Any] | None = None,
    require_convergence: bool = False,
    depends_on: Sequence[NodeDependency] = (),
    weight: float = 1.0,
    on_failure: FailurePolicy | None = None,
    run_when: RunWhen = "all-succeeded",
    catch: CatchHandler | None = None,
) -> LoopNode[TContext]:
    normalized_body = body if callable(body) else tuple(body)
    return LoopNode(
        id=id,
        max_iterations=max_iterations,
        body=normalized_body,
        while_=while_,
        until=until,
        require_convergence=require_convergence,
        depends_on=tuple(depends_on),
        weight=weight,
        on_failure=on_failure,
        run_when=run_when,
        catch=catch,
    )


def expand(
    id: str,
    build: Callable[..., Any],
    *,
    discover: Callable[["TaskContext[TContext]"], Any] | None = None,
    depends_on: Sequence[NodeDependency] = (),
    weight: float = 1.0,
    on_failure: FailurePolicy | None = None,
    run_when: RunWhen = "all-succeeded",
    catch: CatchHandler | None = None,
) -> ExpandNode[TContext, Any]:
    return ExpandNode(
        id=id,
        build=build,
        discover=discover,
        depends_on=tuple(depends_on),
        weight=weight,
        on_failure=on_failure,
        run_when=run_when,
        catch=catch,
    )


def _dep_id(dep: NodeDependency) -> str:
    return dep if isinstance(dep, str) else dep.id


def chain(nodes: Sequence[GraphNode[TContext]]) -> list[GraphNode[TContext]]:
    """Pure combinator wiring sequential `depends_on` edges across a list of nodes."""
    out: list[GraphNode[TContext]] = []
    for idx, node in enumerate(nodes):
        if idx == 0:
            out.append(node)
            continue
        prev_id = nodes[idx - 1].id
        existing_ids = {_dep_id(d) for d in node.depends_on}
        if prev_id in existing_ids:
            out.append(node)
        else:
            out.append(replace(node, depends_on=(*node.depends_on, prev_id)))
    return out


def for_each(
    id: str,
    items: Sequence[TItem] | Callable[["TaskContext[TContext]"], Any],
    build: Callable[[TItem, int, "TaskContext[TContext]"], GraphNode[TContext]],
    *,
    depends_on: Sequence[NodeDependency] = (),
    weight: float = 1.0,
    on_failure: FailurePolicy | None = None,
    run_when: RunWhen = "all-succeeded",
    catch: CatchHandler | None = None,
) -> ExpandNode[TContext, None]:
    """Pure combinator returning a unified `expand` node mapping items into child nodes."""

    async def _build(ctx: TaskContext[TContext]) -> list[GraphNode[TContext]]:
        resolved = await _maybe_await(items(ctx)) if callable(items) else items
        return [build(item, i, ctx) for i, item in enumerate(resolved)]

    return expand(
        id=id,
        build=_build,
        depends_on=depends_on,
        weight=weight,
        on_failure=on_failure,
        run_when=run_when,
        catch=catch,
    )


class AgentTaskError(Exception):
    """Raised by `agent_task` when `not response.ok` and `throw_on_failure=True`."""

    response: AgentResponse
    code: str | None

    def __init__(self, response: AgentResponse) -> None:
        msg = (
            response.error.message
            if response.error is not None
            else f"Agent '{response.adapter}' failed ({response.status})"
        )
        super().__init__(msg)
        self.response = response
        self.code = response.error.code if response.error is not None else None


def agent_task(
    id: str,
    *,
    runner: AgentRunner,
    request: AgentRequest | Callable[["TaskContext[TContext]"], Any],
    map_result: Callable[[AgentResponse, "TaskContext[TContext]"], Any] | None = None,
    throw_on_failure: bool = True,
    depends_on: Sequence[NodeDependency] = (),
    lane: str = "default",
    slots: int = 1,
    weight: float = 1.0,
    timeout_ms: int | float | None = None,
    retry: RetryPolicy | None = None,
    run_when: RunWhen = "all-succeeded",
    catch: CatchHandler | None = None,
    name: str | None = None,
    description: str | None = None,
    metadata: Mapping[str, Any] | None = None,
) -> TaskNode[TContext, Any]:
    """Pure combinator returning a `TaskNode` backed by `AgentRunner.run()`."""
    effective_retry: RetryPolicy | None = None
    if retry is not None:
        effective_retry = replace(
            retry,
            is_transient=retry.is_transient
            or (
                lambda err: isinstance(err, AgentTaskError)
                and is_transient_error_kind(err.response.error.kind if err.response.error else None)
            ),
            retry_after_ms=retry.retry_after_ms
            or (
                lambda err: (
                    err.response.error.retry_after_ms
                    if isinstance(err, AgentTaskError) and err.response.error is not None
                    else None
                )
            ),
        )

    async def _run(ctx: TaskContext[TContext]) -> Any:
        req: AgentRequest = await _maybe_await(request(ctx)) if callable(request) else request
        token = CancelToken()
        watcher = asyncio.create_task(_forward_cancel_event(ctx.cancelled, token))
        try:
            response = await runner.run(req, cancel_token=token)
        except asyncio.CancelledError:
            token.cancel("agent_task cancelled")
            raise
        finally:
            watcher.cancel()
        if throw_on_failure and not response.ok:
            raise AgentTaskError(response)
        if map_result is not None:
            return await _maybe_await(map_result(response, ctx))
        return response

    return task(
        id=id,
        run=_run,
        depends_on=depends_on,
        lane=lane,
        slots=slots,
        weight=weight,
        timeout_ms=timeout_ms,
        retry=effective_retry,
        run_when=run_when,
        catch=catch,
        name=name,
        description=description,
        metadata=metadata,
    )


async def _forward_cancel_event(event: asyncio.Event, token: CancelToken) -> None:
    await event.wait()
    token.cancel("graph node cancelled")


# ============================================================================
# Serialization & Pure Graph Functions
# ============================================================================


def serialize_node_def(node: GraphNode[Any]) -> dict[str, Any]:
    weight = float(node.weight)
    if not math.isfinite(weight) or weight < 0:
        raise GraphError(
            f"Node '{node.id}' weight must be a finite non-negative number",
            code="GRAPH_NON_FINITE_VALUE",
            node_id=node.id,
        )
    base: dict[str, Any] = {
        "kind": node.kind,
        "id": node.id,
        "dependsOn": [_dep_id(d) for d in node.depends_on],
        "weight": weight,
        "runWhen": node.run_when if isinstance(node.run_when, str) else "all-succeeded",
        "hasRunWhenPredicate": callable(node.run_when),
        "hasCatch": callable(node.catch),
    }
    if isinstance(node, TaskNode):
        if not isinstance(node.slots, int) or isinstance(node.slots, bool) or node.slots < 1:
            raise GraphError(
                f"Task '{node.id}' slots must be an integer >= 1 (received {node.slots})",
                code="GRAPH_INVALID_SLOTS",
                node_id=node.id,
            )
        out = {**base, "lane": node.lane, "slots": node.slots}
        if node.timeout_ms is not None:
            if isinstance(node.timeout_ms, bool) or not isinstance(node.timeout_ms, (int, float)):
                raise GraphError(
                    f"Task '{node.id}' timeout_ms must be a finite non-negative number (received {node.timeout_ms!r})",
                    code="GRAPH_INVALID_DEFINITION",
                    node_id=node.id,
                )
            if not math.isfinite(node.timeout_ms):
                raise GraphError(
                    f"Task '{node.id}' timeout_ms must be a finite non-negative number (received {node.timeout_ms!r})",
                    code="GRAPH_NON_FINITE_VALUE",
                    node_id=node.id,
                )
            if node.timeout_ms < 0:
                raise GraphError(
                    f"Task '{node.id}' timeout_ms must be a finite non-negative number (received {node.timeout_ms!r})",
                    code="GRAPH_INVALID_DEFINITION",
                    node_id=node.id,
                )
            out["timeoutMs"] = int(node.timeout_ms)
        if node.retry is not None:
            out["retry"] = node.retry.to_wire()
        return out
    if isinstance(node, BranchNode):
        out = {**base, "cases": {k: [serialize_node_def(c) for c in v] for k, v in node.cases.items()}}
        if node.on_failure is not None:
            out["onFailure"] = node.on_failure
        return out
    if isinstance(node, LoopNode):
        if (
            not isinstance(node.max_iterations, int)
            or isinstance(node.max_iterations, bool)
            or node.max_iterations < 0
        ):
            raise GraphError(
                f"Loop '{node.id}' max_iterations must be an integer >= 0 (received {node.max_iterations})",
                code="GRAPH_INVALID_DEFINITION",
                node_id=node.id,
            )
        body_wire = (
            {"mode": "dynamic"}
            if callable(node.body)
            else {"mode": "static", "nodes": [serialize_node_def(c) for c in node.body]}
        )
        out = {
            **base,
            "maxIterations": node.max_iterations,
            "hasWhile": callable(node.while_),
            "hasUntil": callable(node.until),
            "requireConvergence": bool(node.require_convergence),
            "body": body_wire,
        }
        if node.on_failure is not None:
            out["onFailure"] = node.on_failure
        return out
    out = {**base, "hasDiscover": callable(node.discover)}
    if node.on_failure is not None:
        out["onFailure"] = node.on_failure
    return out


def serialize_graph_definition(definition: GraphDefinition[Any]) -> dict[str, Any]:
    out: dict[str, Any] = {
        "id": definition.id,
        "nodes": [serialize_node_def(n) for n in definition.nodes],
    }
    if definition.description is not None:
        out["description"] = definition.description
    return out


def plan_dag(
    nodes: Sequence[Mapping[str, Any]],
    *,
    label: str | None = None,
    completed: Sequence[str] | None = None,
) -> dict[str, Any]:
    """Compute exact-decimal critical-path metrics, topological order, and priority-ready order."""
    opts: dict[str, Any] = {"nodes": [dict(n) for n in nodes]}
    if label is not None:
        opts["label"] = label
    if completed is not None:
        opts["completed"] = list(completed)
    try:
        return _native_plan_dag(opts)
    except Exception as exc:
        rethrow_cadre_error(exc, fallback_domain="graph", fallback_code="GRAPH_INVALID_DEFINITION")


def is_valid_segment(segment: str) -> bool:
    """Validate a graph path segment (`graph.id`, node ID, or control-flow segment)."""
    return _native_is_valid_graph_segment(segment)


def validate_checkpoint(definition: GraphDefinition[Any], snapshot: GraphCheckpoint) -> None:
    """Validate structural compatibility between a `GraphDefinition` and a v1 `GraphCheckpoint`."""
    try:
        _native_validate_graph_checkpoint(serialize_graph_definition(definition), snapshot)
    except Exception as exc:
        rethrow_cadre_error(exc, fallback_domain="graph", fallback_code="GRAPH_CHECKPOINT_MISMATCH")


def invalidate_checkpoint(
    snapshot: GraphCheckpoint,
    segments: Sequence[str],
    *,
    metadata_keys: Sequence[str] | None = None,
    force_reset_status: bool = False,
    updated_at: str | None = None,
) -> GraphCheckpoint:
    """Prune checkpoint state whose execution path contains any invalidated segment."""
    try:
        return _native_invalidate_graph_checkpoint(
            snapshot,
            list(segments),
            list(metadata_keys) if metadata_keys is not None else None,
            force_reset_status,
            updated_at,
        )
    except Exception as exc:
        rethrow_cadre_error(exc, fallback_domain="graph", fallback_code="GRAPH_CHECKPOINT_MISMATCH")


def evaluate_retry_decision(
    policy: RetryPolicy,
    *,
    logical_attempts_completed: int,
    infra_retries_used: int,
    is_transient: bool,
    should_retry_logical: bool,
    retry_after_ms: int | float | None = None,
) -> dict[str, Any]:
    try:
        return _native_evaluate_retry_decision(
            policy.to_wire(),
            logical_attempts_completed,
            infra_retries_used,
            is_transient,
            should_retry_logical,
            float(retry_after_ms) if retry_after_ms is not None else None,
        )
    except Exception as exc:
        rethrow_cadre_error(exc, fallback_domain="graph", fallback_code="GRAPH_INVALID_DEFINITION")


# ============================================================================
# Checkpoint Adapter, LanePool, TaskContext, RunResult, Scheduler
# ============================================================================


class CheckpointAdapter(Protocol):
    def load(self, graph_id: str) -> Awaitable[GraphCheckpoint | None] | GraphCheckpoint | None: ...
    def save(self, snapshot: GraphCheckpoint) -> Awaitable[None] | None: ...


class MemoryCheckpointAdapter:
    """In-memory `CheckpointAdapter` suitable for tests and ephemeral workflows."""

    def __init__(self) -> None:
        self._store: dict[str, GraphCheckpoint] = {}

    async def load(self, graph_id: str) -> GraphCheckpoint | None:
        snap = self._store.get(graph_id)
        return copy.deepcopy(snap) if snap is not None else None

    async def save(self, snapshot: GraphCheckpoint) -> None:
        self._store[str(snapshot["graphId"])] = copy.deepcopy(snapshot)


@dataclass(frozen=True)
class LaneStats:
    capacity: float
    active_slots: int
    queued: int


class SlotLease:
    """Active slot lease acquired from `LanePool` or `Scheduler`."""

    def __init__(self, lane: str, slots: int, release_fn: Callable[[], None]) -> None:
        self.lane = lane
        self.slots = slots
        self._release_fn = release_fn
        self._released = False

    def release(self) -> None:
        if not self._released:
            self._released = True
            self._release_fn()

    def __enter__(self) -> SlotLease:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.release()


class LanePool:
    """Standalone deterministic `LanePool` backed by Rust `PyLanePool`."""

    def __init__(
        self,
        *,
        concurrency: float | None = None,
        lanes: Mapping[str, float] | None = None,
    ) -> None:
        try:
            self._native = PyLanePool(
                float(concurrency) if concurrency is not None else None,
                {k: float(v) for k, v in lanes.items()} if lanes is not None else None,
            )
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="graph", fallback_code="GRAPH_INVALID_LANE")
        self._waiters: dict[int, Callable[[dict[str, Any]], None]] = {}
        self._external_seq = 0

    def _lane_capacities(self) -> dict[str, int | None]:
        return {name: self._native.lane_capacity(name) for name in self._native.lane_names()}

    def get_lane_stats(self, lane: str = "default") -> LaneStats:
        try:
            raw = self._native.lane_stats(lane)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="graph", fallback_code="GRAPH_INVALID_LANE")
        cap = raw["capacity"]
        return LaneStats(
            capacity=float(cap) if cap is not None else math.inf,
            active_slots=int(raw["activeSlots"]),
            queued=int(raw["queued"]),
        )

    def lane_capacity(self, lane: str = "default") -> float:
        try:
            cap = self._native.lane_capacity(lane)
            return float(cap) if cap is not None else math.inf
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="graph", fallback_code="GRAPH_INVALID_LANE")

    def available_slots(self, lane: str = "default") -> float:
        try:
            avail = self._native.available_slots(lane)
            return float(avail) if avail is not None else math.inf
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="graph", fallback_code="GRAPH_INVALID_LANE")

    async def acquire_slot(
        self,
        *,
        lane: str = "default",
        slots: int = 1,
        weight: float = 1.0,
    ) -> SlotLease:
        if not isinstance(slots, int) or isinstance(slots, bool) or slots < 1:
            raise GraphError(f"Requested slots ({slots}) must be an integer >= 1", code="GRAPH_INVALID_SLOTS")
        if not math.isfinite(weight) or weight < 0:
            raise GraphError(f"Slot weight ({weight}) must be finite and >= 0", code="GRAPH_NON_FINITE_VALUE")

        self._external_seq += 1
        seq = self._external_seq
        req = {
            "lane": lane,
            "slots": slots,
            "priority": {
                "criticalPathTail": weight,
                "remainingSerialSteps": 1,
                "downstreamCount": 0,
                "weight": weight,
                "declarationOrder": seq,
            },
            "tag": f"__external__/slot-{seq}",
        }
        try:
            outcome = self._native.request_slot(req)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="graph", fallback_code="GRAPH_INVALID_LANE")

        if outcome["status"] == "granted":
            lease_data = outcome["lease"]
        else:
            waiter_id = int(outcome["waiterId"])
            fut: asyncio.Future[dict[str, Any]] = asyncio.get_running_loop().create_future()
            self._waiters[waiter_id] = lambda l: None if fut.done() else fut.set_result(l)
            try:
                lease_data = await fut
            except asyncio.CancelledError:
                self._waiters.pop(waiter_id, None)
                res = self._native.cancel_waiter(waiter_id)
                self._dispatch_grants(res["granted"])
                raise

        lease_id = int(lease_data["leaseId"])
        return SlotLease(
            str(lease_data["lane"]),
            int(lease_data["slots"]),
            lambda: self._release_slot(lease_id),
        )

    async def run_slot(
        self,
        fn: Callable[[], Any],
        *,
        lane: str = "default",
        slots: int = 1,
        weight: float = 1.0,
    ) -> Any:
        lease = await self.acquire_slot(lane=lane, slots=slots, weight=weight)
        try:
            return await _maybe_await(fn())
        finally:
            lease.release()

    def _submit_batch(
        self,
        requests: list[dict[str, Any]],
        on_granted: Callable[[int, dict[str, Any]], None],
        on_queued: Callable[[int, int], None],
    ) -> None:
        batch = self._native.submit_batch(requests)
        granted_by_waiter = {int(l["waiterId"]): l for l in batch["granted"]}
        for idx, wid in enumerate(batch["waiterIds"]):
            wid_int = int(wid)
            immediate = granted_by_waiter.pop(wid_int, None)
            if immediate is not None:
                on_granted(idx, immediate)
            else:
                on_queued(idx, wid_int)
                self._waiters[wid_int] = lambda l, i=idx: on_granted(i, l)
        if granted_by_waiter:
            self._dispatch_grants(list(granted_by_waiter.values()))

    def _release_slot(self, lease_id: int) -> None:
        self._dispatch_grants(self._native.release_slot(lease_id))

    def _cancel_waiter(self, waiter_id: int) -> None:
        self._waiters.pop(waiter_id, None)
        res = self._native.cancel_waiter(waiter_id)
        self._dispatch_grants(res["granted"])

    def _update_priority(self, waiter_id: int, priority: dict[str, Any]) -> None:
        self._dispatch_grants(self._native.update_waiter_priority(waiter_id, priority))

    def _dispatch_grants(self, leases: list[dict[str, Any]]) -> None:
        queue = list(leases)
        while queue:
            lease = queue.pop(0)
            waiter = self._waiters.pop(int(lease["waiterId"]), None)
            if waiter is None:
                queue.extend(self._native.release_slot(int(lease["leaseId"])))
                continue
            waiter(lease)


@dataclass
class TaskContext(Generic[TContext]):
    """Execution context passed to task, branch, loop, expand, and catch handlers."""

    graph_id: str
    node_id: str
    execution_path: str
    path_segments: tuple[str, ...]
    attempt: int
    started_at: str
    cancelled: asyncio.Event
    context: TContext
    _output_fn: Callable[[str | NodeRef[Any]], Any]
    _output_at_fn: Callable[[str], Any]
    _status_fn: Callable[[str | NodeRef[Any]], NodeStatus | None]
    _status_at_fn: Callable[[str], NodeStatus | None]
    _error_fn: Callable[[str | NodeRef[Any]], GraphError | None]
    _get_meta_fn: Callable[[str], Any]
    _set_meta_fn: Callable[[str, Any], None]
    _flush_cp_fn: Callable[[], Awaitable[None]]

    def output(self, target: str | NodeRef[T]) -> T | None:
        return self._output_fn(target)

    def output_at(self, path: str) -> Any:
        return self._output_at_fn(path)

    def status(self, target: str | NodeRef[Any]) -> NodeStatus | None:
        return self._status_fn(target)

    def status_at(self, path: str) -> NodeStatus | None:
        return self._status_at_fn(path)

    def error(self, target: str | NodeRef[Any]) -> GraphError | None:
        return self._error_fn(target)

    def get_metadata(self, key: str) -> Any:
        return self._get_meta_fn(key)

    def set_metadata(self, key: str, value: Any) -> None:
        self._set_meta_fn(key, value)

    async def flush_checkpoint(self) -> None:
        await self._flush_cp_fn()


@dataclass(frozen=True)
class GraphRunResult(Generic[TContext]):
    graph_id: str
    status: GraphRunStatus
    outputs: dict[str, Any]
    root_outputs: dict[str, Any]
    statuses: dict[str, NodeStatus]
    context: TContext
    started_at: str
    finished_at: str
    checkpoint: GraphCheckpoint
    error: GraphError | None = None


def _to_graph_error(
    exc: BaseException,
    *,
    graph_id: str | None = None,
    node_id: str | None = None,
    execution_path: str | None = None,
    fallback_code: str = "GRAPH_NODE_FAILED",
) -> GraphError:
    if isinstance(exc, GraphError):
        return exc
    decoded = decode_cadre_error(exc, fallback_domain="graph", fallback_code=fallback_code)
    code = decoded.code if isinstance(decoded, GraphError) else fallback_code
    msg = str(decoded)
    if code == "GRAPH_TIMEOUT":
        return GraphTimeoutError(msg, graph_id=graph_id, node_id=node_id, execution_path=execution_path)
    if code == "GRAPH_CONVERGENCE_FAILED":
        return GraphLoopExhaustionError(msg, graph_id=graph_id, node_id=node_id, execution_path=execution_path)
    return GraphError(msg, code=code, graph_id=graph_id, node_id=node_id, execution_path=execution_path)


class Scheduler:
    """Thin asyncio graph driver over Rust `PyLanePool` + `PyRunEngine`.

    Stores arbitrary Python task outputs natively in `dict[str, Any]`, executes
    coroutines via `asyncio.create_task`, and preserves genuine Python tracebacks
    and typed `GraphError` subclasses.
    """

    def __init__(
        self,
        *,
        concurrency: float | None = None,
        lanes: Mapping[str, float] | None = None,
        pool: LanePool | None = None,
    ) -> None:
        self._pool = pool if pool is not None else LanePool(concurrency=concurrency, lanes=lanes)

    def get_lane_stats(self, lane: str = "default") -> LaneStats:
        return self._pool.get_lane_stats(lane)

    async def acquire_slot(
        self,
        *,
        lane: str = "default",
        slots: int = 1,
        weight: float = 1.0,
    ) -> SlotLease:
        return await self._pool.acquire_slot(lane=lane, slots=slots, weight=weight)

    async def run_slot(
        self,
        fn: Callable[[], Any],
        *,
        lane: str = "default",
        slots: int = 1,
        weight: float = 1.0,
    ) -> Any:
        return await self._pool.run_slot(fn, lane=lane, slots=slots, weight=weight)

    async def run(
        self,
        graph: GraphDefinition[TContext],
        context: TContext | None = None,
        *,
        on_failure: FailurePolicy = "fail-fast",
        checkpoint: CheckpointAdapter | None = None,
        cancel_event: asyncio.Event | None = None,
        timeout_ms: int | float | None = None,
        on_event: Callable[[dict[str, Any]], Any] | None = None,
    ) -> GraphRunResult[TContext]:
        if checkpoint is not None:
            saved = await _maybe_await(checkpoint.load(graph.id))
            if saved is not None:
                return await self.resume(
                    graph,
                    saved,
                    context,
                    on_failure=on_failure,
                    checkpoint=checkpoint,
                    cancel_event=cancel_event,
                    timeout_ms=timeout_ms,
                    on_event=on_event,
                )
        return await self._execute(
            graph,
            None,
            context,  # type: ignore[arg-type]
            on_failure=on_failure,
            checkpoint_adapter=checkpoint,
            cancel_event=cancel_event,
            timeout_ms=timeout_ms,
            on_event=on_event,
        )

    async def resume(
        self,
        graph: GraphDefinition[TContext],
        snapshot: GraphCheckpoint,
        context: TContext | None = None,
        *,
        on_failure: FailurePolicy = "fail-fast",
        checkpoint: CheckpointAdapter | None = None,
        cancel_event: asyncio.Event | None = None,
        timeout_ms: int | float | None = None,
        on_event: Callable[[dict[str, Any]], Any] | None = None,
    ) -> GraphRunResult[TContext]:
        return await self._execute(
            graph,
            snapshot,
            context,  # type: ignore[arg-type]
            on_failure=on_failure,
            checkpoint_adapter=checkpoint,
            cancel_event=cancel_event,
            timeout_ms=timeout_ms,
            on_event=on_event,
        )

    async def _execute(
        self,
        graph: GraphDefinition[TContext],
        snapshot: GraphCheckpoint | None,
        context: TContext,
        *,
        on_failure: FailurePolicy,
        checkpoint_adapter: CheckpointAdapter | None,
        cancel_event: asyncio.Event | None,
        timeout_ms: int | float | None,
        on_event: Callable[[dict[str, Any]], Any] | None,
    ) -> GraphRunResult[TContext]:
        ev_loop = asyncio.get_running_loop()
        started_at = (snapshot.get("startedAt") if snapshot else None) or _now_iso()
        serialized_def = serialize_graph_definition(graph)
        engine_opts: dict[str, Any] = {
            "onFailure": on_failure,
            "laneCapacities": self._pool._lane_capacities(),
            "startedAt": started_at,
        }
        try:
            engine = (
                PyRunEngine.from_checkpoint(serialized_def, snapshot, engine_opts)
                if snapshot is not None
                else PyRunEngine(serialized_def, engine_opts)
            )
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="graph", fallback_code="GRAPH_CHECKPOINT_MISMATCH")

        node_registry: dict[str, GraphNode[TContext]] = {}
        static_loop_bodies: dict[str, tuple[GraphNode[TContext], ...]] = {}
        registered_loop_iters: set[str] = set()

        def register_nodes(prefix: Sequence[str], nodes: Sequence[GraphNode[TContext]]) -> None:
            p_str = "/".join(prefix)
            for n in nodes:
                path = f"{p_str}/{n.id}"
                node_registry[path] = n
                if isinstance(n, BranchNode):
                    for case_key, children in n.cases.items():
                        register_nodes([*prefix, n.id, case_key], children)
                elif isinstance(n, LoopNode) and not callable(n.body):
                    static_loop_bodies[path] = tuple(n.body)

        def ensure_node(execution_path: str) -> GraphNode[TContext] | None:
            found = node_registry.get(execution_path)
            if found is not None:
                return found
            segs = execution_path.split("/")
            for i in range(1, len(segs) - 1):
                if not _ITER_SEGMENT_RE.match(segs[i]):
                    continue
                loop_path = "/".join(segs[:i])
                iter_path = "/".join(segs[: i + 1])
                if iter_path in registered_loop_iters:
                    continue
                body = static_loop_bodies.get(loop_path)
                if body is not None:
                    registered_loop_iters.add(iter_path)
                    register_nodes(segs[: i + 1], body)
            return node_registry.get(execution_path)

        register_nodes([graph.id], graph.nodes)

        outputs: dict[str, Any] = dict(snapshot["outputs"]) if snapshot and "outputs" in snapshot else {}
        py_errors: dict[str, GraphError] = {}
        raw_errors: dict[str, BaseException] = {}
        node_cancel_events: dict[str, asyncio.Event] = {}
        node_start_times: dict[str, str] = {}
        req_to_waiter: dict[int, int] = {}
        active_leases: set[int] = set()
        timers: dict[int, asyncio.TimerHandle] = {}
        child_paths: dict[str, list[str]] = {}
        branch_case: dict[str, str | None] = {}
        in_catch: set[str] = set()
        loop_iter_outputs: dict[str, list[dict[str, Any]]] = {}
        if snapshot and isinstance(snapshot.get("decisions"), Mapping):
            for lp, dec in snapshot["decisions"].items():
                if dec.get("kind") == "loop" and isinstance(dec.get("iterationOutputs"), list):
                    loop_iter_outputs[lp] = [
                        dict(entry) if isinstance(entry, Mapping) else {}
                        for entry in dec["iterationOutputs"]
                    ]
        metadata: dict[str, Any] = (
            dict(snapshot["metadata"]) if snapshot and isinstance(snapshot.get("metadata"), Mapping) else {}
        )

        background_tasks: set[asyncio.Task[Any]] = set()
        checkpoint_tasks: list[asyncio.Task[Any]] = []
        checkpoint_error: BaseException | None = None
        event_tail: asyncio.Task[None] | None = None
        done_event = asyncio.Event()
        run_settled = False
        run_status: GraphRunStatus = "completed"
        run_error: GraphError | None = None

        def get_cancel_event(path: str) -> asyncio.Event:
            ev = node_cancel_events.get(path)
            if ev is None:
                ev = asyncio.Event()
                node_cancel_events[path] = ev
            return ev

        def spawn_bg(coro: Awaitable[Any]) -> asyncio.Task[Any]:
            t = asyncio.create_task(coro)  # type: ignore[arg-type]
            background_tasks.add(t)
            t.add_done_callback(background_tasks.discard)
            return t

        def release_all_resources(cancel_all: bool = False) -> None:
            for handle in timers.values():
                handle.cancel()
            timers.clear()
            if cancel_all:
                for ev in node_cancel_events.values():
                    ev.set()
            for wid in list(req_to_waiter.values()):
                self._pool._cancel_waiter(wid)
            req_to_waiter.clear()
            for lid in list(active_leases):
                self._pool._release_slot(lid)
            active_leases.clear()

        def queue_save_checkpoint(snap: GraphCheckpoint) -> None:
            if checkpoint_adapter is None:
                return
            prev = checkpoint_tasks[-1] if checkpoint_tasks else None

            async def _save() -> None:
                nonlocal checkpoint_error
                if prev is not None:
                    await prev
                try:
                    await _maybe_await(checkpoint_adapter.save(snap))
                except BaseException as exc:
                    if checkpoint_error is None:
                        checkpoint_error = exc

            checkpoint_tasks.append(asyncio.create_task(_save()))

        def queue_emit_event(payload: dict[str, Any]) -> None:
            nonlocal event_tail
            if on_event is None:
                return
            prev = event_tail

            async def _emit() -> None:
                if prev is not None:
                    try:
                        await prev
                    except BaseException:
                        pass
                await _safe_callback(on_event, payload)

            event_tail = asyncio.create_task(_emit())

        def resolve_lexical(
            scope_path: Sequence[str],
            target: str | NodeRef[Any],
            pred: Callable[[str], bool],
        ) -> str | None:
            tid = target if isinstance(target, str) else target.id
            for length in range(len(scope_path), 0, -1):
                prefix = scope_path[:length]
                direct = f"{'/'.join(prefix)}/{tid}"
                if pred(direct):
                    return direct
                m = _ITER_SEGMENT_RE.match(prefix[-1])
                if m:
                    iter_num = int(m.group(1))
                    parent_prefix = "/".join(prefix[:-1])
                    for prev_i in range(iter_num - 1, 0, -1):
                        cand = f"{parent_prefix}/iter-{prev_i}/{tid}"
                        if pred(cand):
                            return cand
            return None

        def build_py_error(detail: Mapping[str, Any]) -> GraphError:
            ep = str(detail["executionPath"])
            causes_raw = detail.get("causes") or ()
            existing = py_errors.get(ep)
            if existing is not None and not causes_raw:
                return existing
            causes = tuple(build_py_error(c) for c in causes_raw)
            code = str(detail.get("code", "GRAPH_NODE_FAILED"))
            msg = str(detail.get("message", "Node failed"))
            gid = str(detail.get("graphId", graph.id))
            nid = str(detail.get("nodeId", ""))
            if code == "GRAPH_CONVERGENCE_FAILED":
                return GraphLoopExhaustionError(msg, graph_id=gid, node_id=nid, execution_path=ep, causes=causes)
            if code == "GRAPH_TIMEOUT":
                return GraphTimeoutError(msg, graph_id=gid, node_id=nid, execution_path=ep, causes=causes)
            return GraphError(msg, code=code, graph_id=gid, node_id=nid, execution_path=ep, causes=causes)

        def make_ctx(
            execution_path: str,
            node_id: str,
            scope_path: Sequence[str],
            attempt: int,
            cancelled_ev: asyncio.Event,
        ) -> TaskContext[TContext]:
            def _set_meta(key: str, val: Any) -> None:
                cloned = None if val is None else _clone_json_strict(val, f"metadata[{key!r}]")
                if val is None:
                    metadata.pop(key, None)
                else:
                    metadata[key] = cloned
                step_engine(
                    {
                        "type": "checkpointMetadataUpdated",
                        "key": key,
                        "value": cloned,
                        "timestamp": _now_iso(),
                    }
                )

            async def _flush_cp() -> None:
                step_engine({"type": "flushCheckpoint", "timestamp": _now_iso()})
                if checkpoint_tasks:
                    await checkpoint_tasks[-1]
                if checkpoint_error is not None:
                    raise checkpoint_error

            return TaskContext(
                graph_id=graph.id,
                node_id=node_id,
                execution_path=execution_path,
                path_segments=tuple(execution_path.split("/")),
                attempt=attempt,
                started_at=node_start_times.get(execution_path) or _now_iso(),
                cancelled=cancelled_ev,
                context=context,
                _output_fn=lambda t: (
                    outputs.get(p) if (p := resolve_lexical(scope_path, t, lambda k: k in outputs)) else None
                ),
                _output_at_fn=lambda p: outputs.get(p),
                _status_fn=lambda t: (
                    (engine.status_at(p) or "completed")  # type: ignore[return-value]
                    if (
                        p := resolve_lexical(
                            scope_path,
                            t,
                            lambda k: engine.status_at(k) is not None or k in outputs,
                        )
                    )
                    else None
                ),
                _status_at_fn=lambda p: engine.status_at(p),  # type: ignore[return-value]
                _error_fn=lambda t: (
                    py_errors.get(p) if (p := resolve_lexical(scope_path, t, lambda k: k in py_errors)) else None
                ),
                _get_meta_fn=lambda k: metadata.get(k),
                _set_meta_fn=_set_meta,
                _flush_cp_fn=_flush_cp,
            )

        def collect_children_outputs(parent_path: str) -> dict[str, Any]:
            rec: dict[str, Any] = {}
            for cp in child_paths.get(parent_path, ()):
                if engine.status_at(cp) == "completed":
                    rec[cp.rsplit("/", 1)[-1]] = outputs.get(cp)
            return rec

        def assemble_composite_output(path: str, node_kind: str) -> None:
            if path in in_catch:
                if path not in outputs:
                    outputs[path] = collect_children_outputs(path)
                return
            if node_kind == "branch":
                chosen = branch_case.get(path)
                if chosen is None:
                    snap_out = engine.snapshot().get("outputs", {}).get(path)
                    if isinstance(snap_out, Mapping):
                        chosen = snap_out.get("branch")
                outputs[path] = {"branch": chosen, "outputs": collect_children_outputs(path)}
            elif node_kind == "expand":
                outputs[path] = collect_children_outputs(path)
            elif node_kind == "loop":
                snap_out = engine.snapshot().get("outputs", {}).get(path)
                if isinstance(snap_out, Mapping):
                    merged = dict(snap_out)
                    native_iters = loop_iter_outputs.get(path)
                    if native_iters is not None and len(native_iters) == snap_out.get("iterations"):
                        merged["outputs"] = native_iters
                    outputs[path] = merged

        step_queue: list[dict[str, Any]] = []
        stepping = False

        def step_engine(event: dict[str, Any]) -> None:
            nonlocal stepping, run_settled, run_status, run_error
            if run_settled:
                return
            step_queue.append(event)
            if stepping:
                return
            stepping = True
            try:
                while step_queue and not run_settled:
                    ev = step_queue.pop(0)
                    try:
                        actions = engine.step(ev)
                    except Exception as exc:
                        run_settled = True
                        step_queue.clear()
                        run_status = "failed"
                        run_error = _to_graph_error(exc, graph_id=graph.id)
                        release_all_resources(cancel_all=True)
                        done_event.set()
                        return
                    handle_actions(actions)
            finally:
                stepping = False

        def report_control_failure(execution_path: str, node_id: str, exc: BaseException) -> None:
            g_err = _to_graph_error(exc, graph_id=graph.id, node_id=node_id, execution_path=execution_path)
            raw_errors[execution_path] = exc
            py_errors[execution_path] = g_err
            step_engine(
                {
                    "type": "taskFailed",
                    "executionPath": execution_path,
                    "message": str(g_err),
                    "code": g_err.code,
                    "isTransient": False,
                    "shouldRetry": False,
                    "timestamp": _now_iso(),
                }
            )

        async def run_task_async(
            node: TaskNode[TContext, Any],
            execution_path: str,
            node_id: str,
            scope_path: Sequence[str],
            attempt: int,
            task_timeout_ms: float | None,
            node_cancel_ev: asyncio.Event,
        ) -> None:
            local_cancel = asyncio.Event()
            if node_cancel_ev.is_set():
                local_cancel.set()
            watcher = asyncio.create_task(_mirror_event(node_cancel_ev, local_cancel))
            timed_out = False
            try:
                ctx = make_ctx(execution_path, node_id, scope_path, attempt, local_cancel)
                coro = _maybe_await(node.run(ctx))
                if task_timeout_ms is not None and task_timeout_ms > 0:
                    try:
                        value = await asyncio.wait_for(coro, timeout=task_timeout_ms / 1000.0)
                    except asyncio.TimeoutError:
                        timed_out = True
                        local_cancel.set()
                        raise GraphTimeoutError(
                            f"Task '{node_id}' timed out after {task_timeout_ms}ms",
                            graph_id=graph.id,
                            node_id=node_id,
                            execution_path=execution_path,
                        ) from None
                else:
                    value = await coro

                outputs[execution_path] = value
                is_json, json_val = _try_clone_finite_json(value)
                ev: dict[str, Any] = {
                    "type": "taskCompleted",
                    "executionPath": execution_path,
                    "timestamp": _now_iso(),
                }
                if is_json:
                    ev["output"] = json_val
                step_engine(ev)
            except BaseException as exc:
                actual_exc: BaseException = (
                    GraphTimeoutError(
                        f"Task '{node_id}' timed out after {task_timeout_ms}ms",
                        graph_id=graph.id,
                        node_id=node_id,
                        execution_path=execution_path,
                    )
                    if timed_out and not isinstance(exc, GraphTimeoutError)
                    else exc
                )
                raw_errors[execution_path] = actual_exc
                g_err = _to_graph_error(
                    actual_exc,
                    graph_id=graph.id,
                    node_id=node_id,
                    execution_path=execution_path,
                    fallback_code="GRAPH_TIMEOUT" if timed_out else "GRAPH_NODE_FAILED",
                )
                py_errors[execution_path] = g_err
                retry = node.retry
                is_trans = bool(retry.is_transient(actual_exc)) if (retry and retry.is_transient) else False
                should_ret = bool(retry.should_retry(actual_exc, attempt)) if (retry and retry.should_retry) else True
                hint = retry.retry_after_ms(actual_exc) if (retry and retry.retry_after_ms) else None
                ev = {
                    "type": "taskFailed",
                    "executionPath": execution_path,
                    "message": str(g_err),
                    "code": g_err.code,
                    "isTransient": is_trans,
                    "shouldRetry": should_ret,
                    "timestamp": _now_iso(),
                }
                if hint is not None and math.isfinite(hint) and hint >= 0:
                    ev["retryAfterMs"] = int(hint)
                step_engine(ev)
            finally:
                watcher.cancel()

        def handle_actions(actions: list[dict[str, Any]]) -> None:
            nonlocal run_settled, run_status, run_error
            slot_requests: list[dict[str, Any]] = []
            slot_req_ids: list[int] = []
            releases: list[int] = []

            for action in actions:
                atype = action["type"]
                if atype == "requestSlot":
                    slot_req_ids.append(int(action["requestId"]))
                    slot_requests.append(
                        {
                            "lane": action["lane"],
                            "slots": action["slots"],
                            "priority": action["priority"],
                            "tag": action["executionPath"],
                        }
                    )
                elif atype == "updateSlotPriority":
                    wid = req_to_waiter.get(int(action["requestId"]))
                    if wid is not None:
                        self._pool._update_priority(wid, action["priority"])
                elif atype == "releaseSlot":
                    releases.append(int(action["leaseId"]))
                elif atype == "runTask":
                    ep = str(action["executionPath"])
                    nid = str(action["nodeId"])
                    sp = list(action["scopePath"])
                    att = int(action["attempt"])
                    tms = action.get("timeoutMs")
                    node = ensure_node(ep)
                    if not isinstance(node, TaskNode):
                        step_engine(
                            {
                                "type": "taskFailed",
                                "executionPath": ep,
                                "message": f"Missing Python task handler for '{ep}'",
                                "code": "GRAPH_ENGINE_PROTOCOL",
                                "shouldRetry": False,
                            }
                        )
                        continue
                    spawn_bg(run_task_async(node, ep, nid, sp, att, tms, get_cancel_event(ep)))
                elif atype == "evalRunWhen":
                    ep = str(action["executionPath"])
                    nid = str(action["nodeId"])
                    sp = list(action["scopePath"])
                    node = ensure_node(ep)
                    pred = node.run_when if (node is not None and callable(node.run_when)) else None
                    ctx = make_ctx(ep, nid, sp, 1, get_cancel_event(ep))

                    async def _eval_rw(p: Any = pred, c: TaskContext[TContext] = ctx, path: str = ep, node_id: str = nid) -> None:
                        try:
                            res = bool(await _maybe_await(p(c))) if p is not None else True
                            step_engine({"type": "runWhenEvaluated", "executionPath": path, "shouldRun": res, "timestamp": _now_iso()})
                        except BaseException as exc:
                            report_control_failure(path, node_id, exc)

                    spawn_bg(_eval_rw())
                elif atype == "evalBranch":
                    ep = str(action["executionPath"])
                    nid = str(action["nodeId"])
                    sp = list(action["scopePath"])
                    bnode = ensure_node(ep)
                    assert isinstance(bnode, BranchNode)
                    ctx = make_ctx(ep, nid, sp, 1, get_cancel_event(ep))

                    async def _eval_br(n: BranchNode[TContext] = bnode, c: TaskContext[TContext] = ctx, path: str = ep, node_id: str = nid) -> None:
                        try:
                            raw = await _maybe_await(n.select(c))
                            chosen = ("then" if raw else "else") if isinstance(raw, bool) else raw
                            branch_case[path] = chosen
                            if chosen is not None and chosen in n.cases:
                                child_paths[path] = [f"{path}/{chosen}/{ch.id}" for ch in n.cases[chosen]]
                            step_engine({"type": "branchSelected", "executionPath": path, "selectedCase": chosen, "timestamp": _now_iso()})
                        except BaseException as exc:
                            report_control_failure(path, node_id, exc)

                    spawn_bg(_eval_br())
                elif atype == "evalExpandDiscover":
                    ep = str(action["executionPath"])
                    nid = str(action["nodeId"])
                    sp = list(action["scopePath"])
                    enode = ensure_node(ep)
                    assert isinstance(enode, ExpandNode) and enode.discover is not None
                    ctx = make_ctx(ep, nid, sp, 1, get_cancel_event(ep))

                    async def _eval_disc(n: ExpandNode[TContext, Any] = enode, c: TaskContext[TContext] = ctx, path: str = ep, node_id: str = nid) -> None:
                        try:
                            manifest = await _maybe_await(n.discover(c))  # type: ignore[misc]
                            cloned = _clone_json_strict(manifest, f"expand '{node_id}' manifest")
                            step_engine({"type": "expandDiscovered", "executionPath": path, "manifest": cloned, "timestamp": _now_iso()})
                        except BaseException as exc:
                            report_control_failure(path, node_id, exc)

                    spawn_bg(_eval_disc())
                elif atype == "evalExpandBuild":
                    ep = str(action["executionPath"])
                    nid = str(action["nodeId"])
                    sp = list(action["scopePath"])
                    manifest_val = action.get("manifest")
                    enode = ensure_node(ep)
                    assert isinstance(enode, ExpandNode)
                    ctx = make_ctx(ep, nid, sp, 1, get_cancel_event(ep))

                    async def _eval_bld(
                        n: ExpandNode[TContext, Any] = enode,
                        c: TaskContext[TContext] = ctx,
                        m: Any = manifest_val,
                        path: str = ep,
                        node_id: str = nid,
                    ) -> None:
                        try:
                            built = (
                                await _maybe_await(n.build(copy.deepcopy(m), c))
                                if n.discover is not None
                                else await _maybe_await(n.build(c))
                            )
                            children = list(built)
                            register_nodes(path.split("/"), children)
                            child_paths[path] = [f"{path}/{ch.id}" for ch in children]
                            step_engine(
                                {
                                    "type": "expandBuilt",
                                    "executionPath": path,
                                    "nodes": [serialize_node_def(ch) for ch in children],
                                    "timestamp": _now_iso(),
                                }
                            )
                        except BaseException as exc:
                            report_control_failure(path, node_id, exc)

                    spawn_bg(_eval_bld())
                elif atype == "evalLoopCondition":
                    ep = str(action["executionPath"])
                    nid = str(action["nodeId"])
                    sp = list(action["scopePath"])
                    ckind = str(action["kind"])
                    iteration = int(action["iteration"])
                    lnode = ensure_node(ep)
                    assert isinstance(lnode, LoopNode)
                    fn = lnode.while_ if ckind == "while" else lnode.until
                    assert fn is not None
                    ctx = make_ctx(ep, nid, sp, 1, get_cancel_event(ep))

                    async def _eval_lc(f: Any = fn, c: TaskContext[TContext] = ctx, it: int = iteration, path: str = ep, node_id: str = nid) -> None:
                        try:
                            res = bool(await _maybe_await(f(c, it)))
                            step_engine({"type": "loopConditionEvaluated", "executionPath": path, "result": res, "timestamp": _now_iso()})
                        except BaseException as exc:
                            report_control_failure(path, node_id, exc)

                    spawn_bg(_eval_lc())
                elif atype == "evalLoopBody":
                    ep = str(action["executionPath"])
                    nid = str(action["nodeId"])
                    sp = list(action["scopePath"])
                    iteration = int(action["iteration"])
                    lnode = ensure_node(ep)
                    assert isinstance(lnode, LoopNode) and callable(lnode.body)
                    ctx = make_ctx(ep, nid, sp, 1, get_cancel_event(ep))

                    async def _eval_lb(n: LoopNode[TContext] = lnode, c: TaskContext[TContext] = ctx, it: int = iteration, path: str = ep, node_id: str = nid) -> None:
                        try:
                            children = list(await _maybe_await(n.body(it, c)))  # type: ignore[operator]
                            iter_seg = f"iter-{it + 1}"
                            iter_path = f"{path}/{iter_seg}"
                            register_nodes([*path.split("/"), iter_seg], children)
                            child_paths[iter_path] = [f"{iter_path}/{ch.id}" for ch in children]
                            step_engine(
                                {
                                    "type": "loopBodyBuilt",
                                    "executionPath": path,
                                    "nodes": [serialize_node_def(ch) for ch in children],
                                    "timestamp": _now_iso(),
                                }
                            )
                        except BaseException as exc:
                            report_control_failure(path, node_id, exc)

                    spawn_bg(_eval_lb())
                elif atype == "evalCatch":
                    ep = str(action["executionPath"])
                    nid = str(action["nodeId"])
                    sp = list(action["scopePath"])
                    detail = action["error"]
                    node = ensure_node(ep)
                    assert node is not None and node.catch is not None
                    g_err = build_py_error(detail)
                    in_catch.add(ep)
                    ctx = make_ctx(ep, nid, sp, 1, get_cancel_event(ep))

                    async def _eval_ct(n: GraphNode[TContext] = node, c: TaskContext[TContext] = ctx, err: GraphError = g_err, path: str = ep, node_id: str = nid) -> None:
                        try:
                            catch_nodes = list(await _maybe_await(n.catch(c, err)))  # type: ignore[misc]
                            prefix = [*path.split("/"), "catch"]
                            register_nodes(prefix, catch_nodes)
                            child_paths[path] = [f"{'/'.join(prefix)}/{ch.id}" for ch in catch_nodes]
                            step_engine(
                                {
                                    "type": "catchCompleted",
                                    "executionPath": path,
                                    "nodes": [serialize_node_def(ch) for ch in catch_nodes],
                                    "timestamp": _now_iso(),
                                }
                            )
                        except BaseException as exc:
                            c_err = _to_graph_error(exc, graph_id=graph.id, node_id=node_id, execution_path=path)
                            py_errors[path] = c_err
                            step_engine(
                                {
                                    "type": "catchFailed",
                                    "executionPath": path,
                                    "message": str(c_err),
                                    "code": c_err.code,
                                    "timestamp": _now_iso(),
                                }
                            )

                    spawn_bg(_eval_ct())
                elif atype == "scheduleTimer":
                    tid = int(action["timerId"])
                    ep = str(action["executionPath"])
                    delay_ms = float(action["delayMs"])
                    att = int(action["attempt"])
                    infra = bool(action["infra"])
                    node = ensure_node(ep)
                    last_err = raw_errors.get(ep)

                    async def _arm_timer(
                        timer_id: int = tid,
                        path: str = ep,
                        dms: float = delay_ms,
                        attempt_n: int = att,
                        is_infra: bool = infra,
                        n: GraphNode[TContext] | None = node,
                        err: BaseException | None = last_err,
                    ) -> None:
                        if isinstance(n, TaskNode) and n.retry and n.retry.on_retry:
                            try:
                                await _maybe_await(
                                    n.retry.on_retry(
                                        {"attempt": attempt_n, "infra": is_infra, "delayMs": dms, "error": err}
                                    )
                                )
                            except Exception:
                                pass
                        if run_settled or engine.is_finished or get_cancel_event(path).is_set():
                            return

                        def _fire() -> None:
                            timers.pop(timer_id, None)
                            step_engine({"type": "retryTimerFired", "timerId": timer_id, "timestamp": _now_iso()})

                        timers[timer_id] = ev_loop.call_later(dms / 1000.0, _fire)

                    spawn_bg(_arm_timer())
                elif atype == "cancelNode":
                    ep = str(action["executionPath"])
                    get_cancel_event(ep).set()
                    if action.get("requestId") is not None:
                        wid = req_to_waiter.pop(int(action["requestId"]), None)
                        if wid is not None:
                            self._pool._cancel_waiter(wid)
                    if action.get("timerId") is not None:
                        h = timers.pop(int(action["timerId"]), None)
                        if h is not None:
                            h.cancel()
                elif atype == "saveCheckpoint":
                    snap = action["snapshot"]
                    for lp, dec in snap.get("decisions", {}).items():
                        if dec.get("kind") == "loop":
                            count = int(dec.get("completedIterations", 0))
                            existing = loop_iter_outputs.setdefault(lp, [])
                            while len(existing) < count:
                                iter_num = len(existing) + 1
                                iter_path = f"{lp}/iter-{iter_num}"
                                lnode = ensure_node(lp)
                                iter_children = child_paths.get(iter_path)
                                if iter_children is None and isinstance(lnode, LoopNode) and not callable(lnode.body):
                                    iter_children = [f"{iter_path}/{ch.id}" for ch in lnode.body]
                                if iter_children is not None:
                                    rec = {
                                        cp.rsplit("/", 1)[-1]: outputs[cp]
                                        for cp in iter_children
                                        if cp in outputs
                                    }
                                    existing.append(rec)
                                else:
                                    snap_iters = dec.get("iterationOutputs") or []
                                    entry = snap_iters[iter_num - 1] if iter_num - 1 < len(snap_iters) else {}
                                    existing.append(dict(entry) if isinstance(entry, Mapping) else {})
                    queue_save_checkpoint(snap)
                elif atype == "emitEvent":
                    raw = action["event"]
                    ev_type = str(raw["type"])
                    ep = str(raw["executionPath"])
                    nid = str(raw["nodeId"])
                    nkind = str(raw["nodeKind"])
                    now = _now_iso()
                    if ev_type == "node-start":
                        node_start_times[ep] = now
                        if nkind == "branch":
                            dec = engine.snapshot().get("decisions", {}).get(ep)
                            bnode = ensure_node(ep)
                            if dec and dec.get("kind") == "branch" and dec.get("case") and isinstance(bnode, BranchNode):
                                chosen = str(dec["case"])
                                if chosen in bnode.cases:
                                    branch_case[ep] = chosen
                                    child_paths[ep] = [f"{ep}/{chosen}/{ch.id}" for ch in bnode.cases[chosen]]
                    elif ev_type == "node-complete":
                        assemble_composite_output(ep, nkind)
                    elif ev_type == "node-failed":
                        py_errors[ep] = build_py_error(raw["error"])
                    if on_event is not None:
                        payload: dict[str, Any] = {
                            "type": ev_type,
                            "graphId": graph.id,
                            "nodeId": nid,
                            "nodeKind": nkind,
                            "executionPath": ep,
                            "attempt": int(raw.get("attempt", 0)),
                            "startedAt": node_start_times.get(ep, now),
                        }
                        if ev_type != "node-start":
                            payload["finishedAt"] = now
                        if ev_type == "node-complete":
                            payload["output"] = outputs.get(ep)
                        elif ev_type == "node-failed":
                            payload["error"] = py_errors.get(ep)
                        if "reason" in raw:
                            payload["reason"] = raw["reason"]
                        queue_emit_event(payload)
                elif atype == "finished":
                    run_settled = True
                    run_status = action["status"]
                    if action.get("error") is not None:
                        run_error = build_py_error(action["error"])
                    done_event.set()

            if slot_requests:
                def _on_granted(idx: int, lease: dict[str, Any], rids: list[int] = slot_req_ids) -> None:
                    rid = rids[idx]
                    req_to_waiter.pop(rid, None)
                    lid = int(lease["leaseId"])
                    if run_settled:
                        self._pool._release_slot(lid)
                        return
                    active_leases.add(lid)
                    step_engine({"type": "slotGranted", "requestId": rid, "leaseId": lid})

                def _on_queued(idx: int, wid: int, rids: list[int] = slot_req_ids) -> None:
                    if not run_settled and not engine.is_finished:
                        req_to_waiter[rids[idx]] = wid

                self._pool._submit_batch(slot_requests, _on_granted, _on_queued)

            for lid in releases:
                active_leases.discard(lid)
                self._pool._release_slot(lid)

        cancel_watcher: asyncio.Task[Any] | None = None
        if cancel_event is not None:
            if cancel_event.is_set():
                step_engine({"type": "cancel", "reason": "Graph cancelled", "timedOut": False, "timestamp": _now_iso()})
            else:
                async def _watch_ext_cancel() -> None:
                    await cancel_event.wait()
                    step_engine({"type": "cancel", "reason": "Graph cancelled", "timedOut": False, "timestamp": _now_iso()})

                cancel_watcher = asyncio.create_task(_watch_ext_cancel())

        graph_timeout_handle: asyncio.TimerHandle | None = None
        if timeout_ms is not None and timeout_ms > 0:
            graph_timeout_handle = ev_loop.call_later(
                timeout_ms / 1000.0,
                lambda: step_engine(
                    {
                        "type": "cancel",
                        "reason": f"Graph '{graph.id}' timed out after {timeout_ms}ms",
                        "timedOut": True,
                        "timestamp": _now_iso(),
                    }
                ),
            )

        step_engine({"type": "start", "timestamp": started_at})
        try:
            await done_event.wait()
        except asyncio.CancelledError:
            step_engine({"type": "cancel", "reason": "Graph task cancelled", "timedOut": False, "timestamp": _now_iso()})
            run_settled = True
            release_all_resources(cancel_all=True)
            for t in list(background_tasks):
                t.cancel()
            raise
        finally:
            if graph_timeout_handle is not None:
                graph_timeout_handle.cancel()
            if cancel_watcher is not None:
                cancel_watcher.cancel()
            release_all_resources()

        if background_tasks:
            await asyncio.gather(*list(background_tasks), return_exceptions=True)
        if checkpoint_tasks:
            await asyncio.gather(*checkpoint_tasks, return_exceptions=True)
        if event_tail is not None:
            await asyncio.gather(event_tail, return_exceptions=True)

        if checkpoint_error is not None:
            raise checkpoint_error

        if run_error is not None and on_failure == "fail-fast" and run_status == "failed":
            raise run_error

        final_snapshot = engine.snapshot()
        statuses: dict[str, NodeStatus] = engine.statuses()  # type: ignore[assignment]
        root_outputs = {
            n.id: outputs.get(f"{graph.id}/{n.id}")
            for n in graph.nodes
            if statuses.get(f"{graph.id}/{n.id}") == "completed"
        }
        return GraphRunResult(
            graph_id=graph.id,
            status=run_status,
            outputs=dict(outputs),
            root_outputs=root_outputs,
            statuses=statuses,
            context=context,
            started_at=started_at,
            finished_at=_now_iso(),
            checkpoint=final_snapshot,
            error=run_error,
        )


async def _mirror_event(src: asyncio.Event, dst: asyncio.Event) -> None:
    await src.wait()
    dst.set()


async def _safe_callback(fn: Callable[[dict[str, Any]], Any], payload: dict[str, Any]) -> None:
    try:
        await _maybe_await(fn(payload))
    except Exception:
        pass


__all__ = [
    "AgentTaskError",
    "BackoffKind",
    "BranchNode",
    "CheckpointAdapter",
    "ExpandNode",
    "FailurePolicy",
    "GraphCheckpoint",
    "GraphDefinition",
    "GraphError",
    "GraphLoopExhaustionError",
    "GraphNode",
    "GraphRunResult",
    "GraphRunStatus",
    "GraphTimeoutError",
    "LanePool",
    "LaneStats",
    "LoopNode",
    "MemoryCheckpointAdapter",
    "NodeDependency",
    "NodeKind",
    "NodeRef",
    "NodeStatus",
    "RetryPolicy",
    "RunWhen",
    "RunWhenMode",
    "Scheduler",
    "SlotLease",
    "TaskContext",
    "TaskNode",
    "agent_task",
    "branch",
    "chain",
    "define_graph",
    "evaluate_retry_decision",
    "expand",
    "for_each",
    "invalidate_checkpoint",
    "is_valid_segment",
    "loop",
    "plan_dag",
    "serialize_graph_definition",
    "serialize_node_def",
    "task",
    "validate_checkpoint",
]
