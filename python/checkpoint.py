from __future__ import annotations

import json
import math
from collections.abc import Awaitable, Callable
from copy import deepcopy
from dataclasses import dataclass
from typing import TYPE_CHECKING, Protocol
from uuid import uuid4

import wire

if TYPE_CHECKING:
    from cadre import Task


@dataclass(frozen=True)
class VerificationLoop:
    body: Task[wire.Verification]
    repair: Task[object]
    max_iterations: int


class CheckpointStore(Protocol):
    async def load(self, run_key: str) -> wire.Snapshot | None: ...
    async def save(self, run_key: str, expected_revision: int, snapshot: wire.Snapshot) -> int: ...


@dataclass(frozen=True)
class Durability:
    workflow_id: str
    version: str
    run_key: str
    store: CheckpointStore
    replay_safe: tuple[str, ...] = ()
    recovery: wire.Recovery | None = None
    loops: tuple[VerificationLoop, ...] = ()

    async def load(self) -> wire.Durable:
        snapshot = await self.store.load(self.run_key)
        # Allow the enclosing snapshot and outputs/metadata maps.
        portable(snapshot, max_depth=50)
        portable(self.recovery, max_depth=49)
        if any(loop.repair.dependencies for loop in self.loops):
            raise ValueError("Repair callbacks inherit the body's dependencies")
        return {
            "workflowId": self.workflow_id, "version": self.version, "runKey": self.run_key,
            "writer": str(uuid4()), "replaySafe": list(self.replay_safe),
            "snapshot": snapshot, "recovery": self.recovery,
            "loops": [{"body": loop.body.id, "repair": loop.repair.id, "maxIterations": loop.max_iterations}
                      for loop in self.loops],
        }


class UncertainAttempt(RuntimeError):
    def __init__(self, attempt: wire.Attempt, revision: int, metadata: dict[str, object]):
        super().__init__(f"Reconcile {attempt['task']} ({attempt['attemptId']}) at revision {revision}")
        self.attempt = attempt
        self.revision = revision
        self.metadata = metadata


class PersistenceError(RuntimeError):
    pass


def portable(value: object, *, max_depth: int = 48) -> None:
    stack: set[int] = set()

    def visit(item: object) -> None:
        if item is None or type(item) is bool:
            return
        if type(item) is str:
            item.encode()
            return
        if type(item) in (int, float) and isinstance(item, (float, int)):
            if abs(item) <= 2**53 - 1 and (item != 0 or math.copysign(1, item) > 0):
                return
            raise ValueError("Non-portable JSON number")
        if id(item) in stack or len(stack) >= max_depth:
            raise ValueError("Expected acyclic portable JSON")
        stack.add(id(item))
        if type(item) is dict:
            for key, child in item.items():
                if type(key) is not str:
                    raise TypeError("Expected a JSON string key")
                visit(key)
                visit(child)
        elif type(item) is list:
            for child in item:
                visit(child)
        else:
            raise TypeError("Expected portable JSON")
        stack.remove(id(item))

    visit(value)


class Checkpoint:
    def __init__(self, data: wire.Context, flush: Callable[[dict[str, object]], Awaitable[int]]):
        self.attempt = data["attempt"]
        self.iteration = data["iteration"]
        self.failures = data["failures"]
        self.revision = data["revision"]
        self._metadata = data["metadata"]
        self._changes: dict[str, object] = {}
        self._flush = flush

    def get_metadata(self, key: str, default: object = None) -> object:
        return deepcopy(self._changes.get(key, self._metadata.get(key, default)))

    def set_metadata(self, key: str, value: object) -> None:
        if type(key) is not str:
            raise TypeError("Expected a metadata string key")
        key.encode()
        portable(value)
        self._changes[key] = deepcopy(value)

    async def flush(self) -> None:
        self.revision = await self._flush(self._changes)

    def completion(self, value: object) -> wire.Completion:
        portable(value)
        output: wire.Completion = {"value": deepcopy(value), "changes": self._changes}
        if len(json.dumps(output, ensure_ascii=False, separators=(",", ":")).encode()) > 24 * 1024:
            raise ValueError("Durable result too large")
        return output
