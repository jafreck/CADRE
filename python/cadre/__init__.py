from __future__ import annotations

import asyncio
import base64
from collections.abc import Awaitable, Callable, Sequence
from pathlib import Path

from . import wire
from .portable import portable
from .run import (AgentError, AgentResult, Attempt, BranchResult, Checkout, CompletedAttempt, Context,
                  Execution, ExecutionCancelled, Leased, LeasedContext, LoopResult, LoopState, Outputs,
                  Run, SettledAttempt, Task, VerificationError, VerificationLoop, Workspace,
                  WorkspaceCancelled, _lower, agent_task, branch, chain, command_task, expand, loop, map, task)
from .runtime import resolve_runtime
from .transport import RuntimeFailure, Transport, _LIMIT, _shield
from .wire import Agent, Launch, Limits, Policy, Tool, Verification

__all__ = [
    "Agent", "AgentError", "AgentResult", "Attempt", "BranchResult", "Checkout", "CompletedAttempt", "Context",
    "Execution", "ExecutionCancelled", "Launch", "Leased", "LeasedContext", "LoopResult", "LoopState", "Outputs",
    "Limits", "Policy", "Run", "RuntimeFailure", "Session", "SettledAttempt", "Task", "Tool",
    "Verification", "VerificationError", "VerificationLoop", "Workspace", "WorkspaceCancelled",
    "agent_task", "branch", "chain", "command_task", "expand", "loop", "map", "task",
]

_PROTOCOL = 5


def _definition(tasks: Sequence[Task[object]], loops: Sequence[VerificationLoop]) -> tuple[list[wire.Task], list[wire.VerificationLoop]]:
    return _lower(tasks), [{"body": loop.body.id, "repair": loop.repair_id,
                            "maxIterations": loop.max_iterations, "repairLane": loop.repair_lane} for loop in loops]


class Session(Transport):
    def __init__(self, *, runtime: str | None = None, policy: wire.Policy | None = None, repository: str | None = None,
                 lanes: dict[str, int] | None = None, limits: Limits | None = None,
                 on_before_attempt: Callable[[Attempt], Awaitable[None]] | None = None,
                 on_attempt_completed: Callable[[CompletedAttempt], Awaitable[None]] | None = None,
                 on_attempt_settled: Callable[[SettledAttempt], None] | None = None) -> None:
        super().__init__()
        if runtime is None:
            runtime = resolve_runtime()
        if not Path(runtime).is_absolute():
            raise ValueError("Expected an absolute runtime path")
        self._runtime = runtime
        self._policy = policy
        self._repository = repository
        self._lanes = lanes
        self._session_limits = limits
        self._before = on_before_attempt
        self._completed = on_attempt_completed
        self._settled = on_attempt_settled
        self._settlements = False
        self.workspace = Workspace(self, None)

    async def __aenter__(self) -> Session:
        await self._connect(self._runtime)
        try:
            async with asyncio.timeout(5):
                portable(self._lanes)
                request: wire.Request = {
                    "kind": "request", "id": next(self._ids), "method": "runtime.hello",
                    "params": {"protocolVersion": _PROTOCOL, "policy": self._policy, "repository": self._repository,
                               "lanes": self._lanes},
                }
                if self._session_limits is not None:
                    portable(self._session_limits)
                    request["params"]["limits"] = self._session_limits
                hello = await self._send(request)
            if (hello.get("protocolVersion") != _PROTOCOL or hello.get("maxFrameBytes") != _LIMIT
                    or "tasks" not in hello.get("capabilities", [])
                    or "controlFlow" not in hello.get("capabilities", [])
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
                                  and 0 < bounds["defaultTimeoutMs"] <= bounds["maxTimeoutMs"] <= 0xffffffff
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

    async def plan(self, tasks: Sequence[Task[object]], *, loops: Sequence[VerificationLoop] = ()) -> wire.GraphPlan:
        definitions, policies = _definition(tasks, loops)
        response = await self._settle({
            "kind": "request", "id": next(self._ids), "method": "graph.plan",
            "params": {"tasks": definitions, "loops": policies},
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
        definitions, policies = _definition(tasks, loops)
        request: wire.Request = {
            "kind": "request", "id": next(self._ids), "method": "graph.start",
            "params": {"tasks": definitions, "priority": priority, "awaitCompletion": self._completed is not None,
                       "loops": policies},
        }
        if self._settlements:
            request["params"]["observeAttempts"] = True
        started = await self._admit(request, run)
        _, cancelled = await _shield(started)
        if cancelled:
            await run.cancel()
            raise cancelled
        return run
