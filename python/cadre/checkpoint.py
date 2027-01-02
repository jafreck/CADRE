from __future__ import annotations

import asyncio
import math
from collections.abc import Awaitable, Callable
from copy import deepcopy
from dataclasses import dataclass
from typing import TYPE_CHECKING, Protocol
from uuid import uuid4

from . import wire

if TYPE_CHECKING:
    from . import Task

_DEPTH = 48


class CheckpointStore(Protocol):
    async def load(self, run_key: str) -> wire.Snapshot | None: ...
    async def save(self, run_key: str, expected_revision: int, snapshot: wire.Snapshot) -> int: ...


@dataclass(frozen=True)
class Recovery:
    _decision: wire.Recovery

    @staticmethod
    def invalidate(task: Task[object], revision: int) -> Recovery:
        return Recovery({"action": "invalidate", "task": task.id, "revision": revision})

    @staticmethod
    def retry(error: UncertainAttempt) -> Recovery:
        return Recovery({"action": "retry", "attemptId": error.attempt["attemptId"], "revision": error.revision})

    @staticmethod
    def complete(error: UncertainAttempt, value: object) -> Recovery:
        return Recovery({"action": "complete", "attemptId": error.attempt["attemptId"],
                         "revision": error.revision, "value": value})


@dataclass(frozen=True)
class Durability:
    workflow_id: str
    version: str
    run_key: str
    store: CheckpointStore
    replay_safe: tuple[Task[object], ...] = ()
    recovery: Recovery | None = None

    async def load(self) -> wire.Durable:
        snapshot = await self.store.load(self.run_key)
        if snapshot is not None:
            # Validate the entire host object before reading its fields. A schema in
            # expansions[i].tasks[j].outputSchema has five enclosing containers.
            portable(snapshot, max_depth=_DEPTH + 5)
            for values in (snapshot["outputs"], snapshot["metadata"]):
                for value in values.values():
                    portable(value)
            for definition in (snapshot["fingerprint"], *snapshot.get("expansions", [])):
                for task in definition["tasks"]:
                    portable(task.get("outputSchema"))
        recovery = self.recovery._decision if self.recovery else None
        portable(recovery, max_depth=_DEPTH + 1)
        return {
            "workflowId": self.workflow_id, "version": self.version, "runKey": self.run_key,
            "writer": str(uuid4()), "replaySafe": [task.id for task in self.replay_safe],
            "snapshot": snapshot, "recovery": recovery,
        }


class UncertainAttempt(RuntimeError):
    def __init__(self, attempt: wire.Attempt, revision: int, metadata: dict[str, object]):
        super().__init__(f"Reconcile {attempt['task']} ({attempt['attemptId']}) at revision {revision}")
        self.attempt = attempt
        self.revision = revision
        self.metadata = metadata


class PersistenceError(RuntimeError):
    pass


def portable(value: object, *, max_depth: int = _DEPTH) -> object:
    """Return a JSON tree, copying repeated containers independently as on the wire."""
    stack: set[int] = set()

    def visit(item: object) -> object:
        if item is None or type(item) is bool:
            return item
        if type(item) is str:
            item.encode()
            return item
        if type(item) in (int, float) and isinstance(item, (float, int)):
            if abs(item) <= 2**53 - 1 and (item != 0 or math.copysign(1, item) > 0):
                return item
            raise ValueError("Non-portable JSON number")
        if id(item) in stack or len(stack) >= max_depth:
            raise ValueError("Expected acyclic portable JSON")
        stack.add(id(item))
        result: object
        if type(item) is dict:
            result = {}
            for key, child in item.items():
                if type(key) is not str:
                    raise TypeError("Expected a JSON string key")
                key.encode()
                result[key] = visit(child)
        elif type(item) is list:
            result = [visit(child) for child in item]
        else:
            raise TypeError("Expected portable JSON")
        stack.remove(id(item))
        return result

    return visit(value)


class Checkpoint:
    def __init__(self, data: wire.Context,
                 flush: Callable[[dict[str, object]], Awaitable[tuple[int, asyncio.CancelledError | None]]]):
        self.attempt = data["attempt"]
        self.revision = data["revision"]
        self._metadata = data["metadata"]
        self._changes: dict[str, object] = {}
        self._flush = flush

    def get_metadata(self, key: str, default: object = None) -> object:
        return deepcopy(self._metadata.get(key, default))

    def set_metadata(self, key: str, value: object) -> None:
        if type(key) is not str:
            raise TypeError("Expected a metadata string key")
        key.encode()
        self._metadata[key] = self._changes[key] = portable(value)

    async def flush(self) -> None:
        # Completion must not reapply flushed keys over a sibling's later writes.
        batch, self._changes = self._changes, {}
        try:
            self.revision, cancelled = await self._flush(batch)
        except BaseException:
            self._changes = batch | self._changes
            raise
        if cancelled:
            raise cancelled

    def completion(self, value: object) -> wire.Completion:
        return {"value": portable(value), "changes": self._changes}
