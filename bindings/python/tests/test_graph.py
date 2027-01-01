"""Parity tests for `cadre.graph` (`plan_dag`, `LanePool`, `Scheduler`, DSL, checkpoints, `agent_task`)."""

from __future__ import annotations

import asyncio
import copy
import os
import sys
from pathlib import Path
from typing import Any

import pytest

from cadre.agent import AgentRequest, AgentRunner, acp
from cadre.errors import GraphError, GraphLoopExhaustionError, GraphTimeoutError
from cadre.graph import (
    LanePool,
    MemoryCheckpointAdapter,
    RetryPolicy,
    Scheduler,
    agent_task,
    branch,
    chain,
    define_graph,
    evaluate_retry_decision,
    expand,
    for_each,
    invalidate_checkpoint,
    is_valid_segment,
    loop,
    plan_dag,
    serialize_node_def,
    task,
    validate_checkpoint,
)
from cadre.sandbox import Sandbox


def _python_read_roots() -> list[Path]:
    roots: list[Path] = []
    for raw in (sys.prefix, sys.base_prefix, os.path.dirname(os.path.realpath(sys.executable))):
        p = Path(raw).resolve()
        if p.exists() and p not in roots:
            roots.append(p)
    return roots


def test_plan_dag_scientific_notation_cycles_and_segments() -> None:
    assert is_valid_segment("valid-node_1") is True
    assert is_valid_segment("..") is False
    assert is_valid_segment("__proto__") is False

    # Exact-decimal critical path with scientific notation & IEEE-754 edge weights
    plan = plan_dag(
        [
            {"id": "small_a", "weight": 1e-20},
            {"id": "small_b", "dependsOn": ["small_a"], "weight": 2e-20},
            {"id": "big", "weight": 1e20},
        ]
    )
    assert plan["readyOrder"][0] == "big"
    assert plan["nodes"]["small_a"]["downstreamCount"] == 1

    # Exact 0.1 + 0.2 == 0.3
    dec_plan = plan_dag(
        [
            {"id": "a", "weight": 0.1},
            {"id": "b", "dependsOn": ["a"], "weight": 0.2},
        ]
    )
    assert dec_plan["nodes"]["a"]["criticalPathTail"] == 0.3

    # Cycle detection surfaces GRAPH_CYCLE
    with pytest.raises(GraphError) as cyc_exc:
        plan_dag(
            [
                {"id": "a", "dependsOn": ["b"]},
                {"id": "b", "dependsOn": ["a"]},
            ]
        )
    assert cyc_exc.value.code == "GRAPH_CYCLE"

    # Non-finite weight surfaces GRAPH_NON_FINITE_VALUE
    with pytest.raises(GraphError) as nan_exc:
        plan_dag([{"id": "bad", "weight": float("nan")}])
    assert nan_exc.value.code == "GRAPH_NON_FINITE_VALUE"


@pytest.mark.asyncio
async def test_task_branch_loop_catch_and_arbitrary_python_objects() -> None:
    class CustomArtifact:
        def __init__(self, label: str, tags: set[str]) -> None:
            self.label = label
            self.tags = tags

    t_init = task("init", lambda ctx: CustomArtifact("seed", {"alpha", "beta"}))

    b_route = branch(
        "route",
        depends_on=[t_init],
        select=lambda ctx: "fast" if "alpha" in ctx.output(t_init).tags else "slow",
        cases={
            "fast": [task("f1", lambda ctx: f"fast:{ctx.output(t_init).label}")],
            "slow": [task("s1", lambda ctx: "slow")],
        },
    )

    counter = {"n": 0}
    l_refine = loop(
        "refine",
        depends_on=[b_route],
        max_iterations=5,
        while_=lambda ctx, i: i < 3,
        until=lambda ctx, i: counter["n"] >= 2,
        body=[
            task(
                "step",
                lambda ctx: (
                    counter.__setitem__("n", counter["n"] + 1) or f"iter-{counter['n']}"
                ),
            )
        ],
    )

    # Loop that fails and recovers via `catch`
    l_catch = loop(
        "recoverable",
        depends_on=[l_refine],
        max_iterations=1,
        require_convergence=True,
        until=lambda ctx, i: False,
        body=[task("work", lambda ctx: "not-converged")],
        catch=lambda ctx, err: [
            task(
                "recover",
                lambda c: {
                    "recovered": isinstance(err, GraphLoopExhaustionError),
                    "code": err.code,
                },
            )
        ],
    )

    graph = define_graph("control-flow", [t_init, b_route, l_refine, l_catch])
    sched = Scheduler(concurrency=4)
    result = await sched.run(graph, {"env": "test"})

    assert result.status == "completed"
    # Arbitrary Python object preserved natively!
    art = result.root_outputs["init"]
    assert isinstance(art, CustomArtifact)
    assert art.tags == {"alpha", "beta"}
    assert result.root_outputs["route"]["branch"] == "fast"
    assert result.root_outputs["route"]["outputs"] == {"f1": "fast:seed"}
    assert result.root_outputs["refine"]["iterations"] == 2
    assert result.root_outputs["recoverable"]["recover"] == {
        "recovered": True,
        "code": "GRAPH_CONVERGENCE_FAILED",
    }


@pytest.mark.asyncio
async def test_unified_expand_discover_build_and_checkpoint_resume() -> None:
    cp_adapter = MemoryCheckpointAdapter()
    discover_calls = 0
    fail_item_b = True

    def discover_fn(ctx: Any) -> list[str]:
        nonlocal discover_calls
        discover_calls += 1
        return ["a", "b"]

    def build_fn(manifest: list[str], ctx: Any) -> list[Any]:
        nodes = []
        for item in manifest:
            def _run(c: Any, name: str = item) -> str:
                if name == "b" and fail_item_b:
                    raise RuntimeError("transient-b-failure")
                return f"done-{name}"

            nodes.append(task(f"item-{item}", _run))
        return nodes

    graph = define_graph(
        "expand-resume",
        [
            expand("fanout", discover=discover_fn, build=build_fn),
            for_each(
                "summary",
                depends_on=["fanout"],
                items=["final"],
                build=lambda it, idx, ctx: task(
                    f"sum-{it}",
                    lambda c: sorted(c.output("fanout").values()),
                ),
            ),
        ],
    )

    sched = Scheduler(concurrency=2)
    with pytest.raises(GraphError) as first_err:
        await sched.run(graph, {}, checkpoint=cp_adapter)
    assert first_err.value.code == "GRAPH_NODE_FAILED"
    assert discover_calls == 1

    # Resume with failure resolved: `discover` is NOT re-executed; `item-a` is reused!
    fail_item_b = False
    resumed = await sched.run(graph, {}, checkpoint=cp_adapter)
    assert resumed.status == "completed"
    assert discover_calls == 1
    assert resumed.root_outputs["summary"] == {"sum-final": ["done-a", "done-b"]}
    assert resumed.checkpoint["schemaVersion"] == 1

    # Structural checkpoint mismatch raises GRAPH_CHECKPOINT_MISMATCH
    bad_snap = copy.deepcopy(resumed.checkpoint)
    bad_snap["schemaVersion"] = 999
    with pytest.raises(GraphError) as mismatch_exc:
        validate_checkpoint(graph, bad_snap)
    assert mismatch_exc.value.code == "GRAPH_CHECKPOINT_MISMATCH"

    # Invalidate `fanout` and re-run cleanly
    pruned = invalidate_checkpoint(resumed.checkpoint, ["fanout"], force_reset_status=True)
    rerun = await sched.resume(graph, pruned, {})
    assert rerun.status == "completed"
    assert discover_calls == 2


@pytest.mark.asyncio
async def test_fail_fast_vs_continue_and_multi_slot_reservation() -> None:
    # 1. continue policy lets independent branches finish
    g_cont = define_graph(
        "continue-policy",
        [
            task("boom", lambda ctx: (_ for _ in ()).throw(ValueError("bad"))),
            task("survivor", lambda ctx: "alive"),
        ],
    )
    sched = Scheduler(concurrency=2)
    res = await sched.run(g_cont, {}, on_failure="continue")
    assert res.status == "failed"
    assert res.error is not None
    assert res.root_outputs["survivor"] == "alive"
    assert res.statuses["continue-policy/boom"] == "failed"

    # 2. Multi-slot reservation on a 2-slot lane: a 2-slot task never overlaps a 1-slot task
    pool = LanePool(lanes={"gpu": 2})
    sched_gpu = Scheduler(pool=pool)
    active = 0
    max_active_slots = 0

    async def _heavy(ctx: Any, slots: int) -> int:
        nonlocal active, max_active_slots
        active += slots
        max_active_slots = max(max_active_slots, active)
        await asyncio.sleep(0.03)
        active -= slots
        return slots

    g_slots = define_graph(
        "multi-slot",
        [
            task("big", lambda ctx: _heavy(ctx, 2), lane="gpu", slots=2, weight=10),
            task("small1", lambda ctx: _heavy(ctx, 1), lane="gpu", slots=1, weight=1),
            task("small2", lambda ctx: _heavy(ctx, 1), lane="gpu", slots=1, weight=1),
        ],
    )
    slot_res = await sched_gpu.run(g_slots, {})
    assert slot_res.status == "completed"
    assert max_active_slots <= 2
    stats = pool.get_lane_stats("gpu")
    assert stats.active_slots == 0
    assert stats.queued == 0


@pytest.mark.asyncio
async def test_retry_budgets_and_cancellation_draining() -> None:
    # Pure synchronous retry decision check
    policy = RetryPolicy(max_attempts=2, max_infra_retries=2, backoff="fixed", base_delay_ms=10)
    dec = evaluate_retry_decision(
        policy,
        logical_attempts_completed=0,
        infra_retries_used=0,
        is_transient=True,
        should_retry_logical=True,
        retry_after_ms=25,
    )
    assert dec["decision"] == "retryAfter"
    assert dec["infra"] is True
    assert dec["delayMs"] == 25

    # End-to-end retry with separate transient vs logical budgets
    attempts = {"count": 0}
    retry_events: list[dict[str, Any]] = []

    def _flaky(ctx: Any) -> str:
        attempts["count"] += 1
        if attempts["count"] == 1:
            raise ConnectionError("503 transient")
        if attempts["count"] == 2:
            raise ValueError("logical retryable")
        return "recovered"

    g_retry = define_graph(
        "retry-graph",
        chain(
            [
                task(
                    "flaky",
                    _flaky,
                    retry=RetryPolicy(
                        max_attempts=2,
                        max_infra_retries=2,
                        backoff="fixed",
                        base_delay_ms=5,
                        is_transient=lambda e: isinstance(e, ConnectionError),
                        on_retry=lambda info: retry_events.append(info),
                    ),
                ),
                task("after", lambda ctx: f"ok:{ctx.output('flaky')}"),
            ]
        ),
    )
    sched = Scheduler(concurrency=2)
    r = await sched.run(g_retry, {})
    assert r.status == "completed"
    assert r.root_outputs["after"] == "ok:recovered"
    assert attempts["count"] == 3
    assert len(retry_events) == 2
    assert retry_events[0]["infra"] is True
    assert retry_events[1]["infra"] is False

    # Cancellation draining releases all slots cleanly
    cancel_ev = asyncio.Event()
    started_ev = asyncio.Event()

    async def _slow(ctx: Any) -> str:
        started_ev.set()
        await ctx.cancelled.wait()
        raise asyncio.CancelledError("cancelled by test")

    g_cancel = define_graph("cancel-graph", [task("slow", _slow)])
    run_task = asyncio.create_task(sched.run(g_cancel, {}, cancel_event=cancel_ev))
    await started_ev.wait()
    cancel_ev.set()
    cancel_res = await run_task
    assert cancel_res.status == "cancelled"
    assert sched.get_lane_stats("default").active_slots == 0


@pytest.mark.asyncio
async def test_agent_task_combinator_with_fake_acp(tmp_path: Path) -> None:
    work = tmp_path / "work"
    work.mkdir()
    scratch = tmp_path / "scratch"
    scratch.mkdir()

    fake_acp = tmp_path / "fake_acp_graph.py"
    fake_acp.write_text(
        """import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1, "agentInfo": {"name": "fake", "version": "1.0"}, "agentCapabilities": {}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": "sess-1", "configOptions": []}})
    elif method == "session/prompt":
        prompt_text = msg["params"]["prompt"][0]["text"]
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "sess-1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"ECHO:{prompt_text}"}}}})
        send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 10, "outputTokens": 5, "totalTokens": 15}}})
""",
        encoding="utf-8",
    )

    sb = Sandbox(scratch, extra_read_roots=[*_python_read_roots(), tmp_path])
    runner = AgentRunner(
        {"fake": acp(sys.executable, args=["-u", str(fake_acp)], name="fake")},
        sandbox=sb,
    )

    g = define_graph(
        "agent-graph",
        [
            agent_task(
                "ask",
                runner=runner,
                request=AgentRequest(prompt="hello-graph", cwd=work),
                map_result=lambda resp, ctx: resp.text,
            )
        ],
    )
    sched = Scheduler(concurrency=2)
    res = await sched.run(g, {})
    assert res.status == "completed"
    assert res.root_outputs["ask"] == "ECHO:hello-graph"


@pytest.mark.asyncio
async def test_task_timeout_ms_with_catch_and_validation() -> None:
    # Validation: reject bool, non-finite, and negative timeout_ms
    with pytest.raises(GraphError) as bool_exc:
        serialize_node_def(task("bad-bool", lambda ctx: 1, timeout_ms=True))  # type: ignore[arg-type]
    assert bool_exc.value.code == "GRAPH_INVALID_DEFINITION"

    with pytest.raises(GraphError) as nan_exc:
        serialize_node_def(task("bad-nan", lambda ctx: 1, timeout_ms=float("nan")))
    assert nan_exc.value.code == "GRAPH_NON_FINITE_VALUE"

    with pytest.raises(GraphError) as inf_exc:
        serialize_node_def(task("bad-inf", lambda ctx: 1, timeout_ms=float("inf")))
    assert inf_exc.value.code == "GRAPH_NON_FINITE_VALUE"

    with pytest.raises(GraphError) as neg_exc:
        serialize_node_def(task("bad-neg", lambda ctx: 1, timeout_ms=-5))
    assert neg_exc.value.code == "GRAPH_INVALID_DEFINITION"

    # Integer (and finite float) timeout_ms serializes as an exact JSON int
    wire = serialize_node_def(task("ok-float", lambda ctx: 1, timeout_ms=40.0))
    assert wire["timeoutMs"] == 40
    assert type(wire["timeoutMs"]) is int

    # End-to-end TaskNode(timeout_ms=...) triggers GraphTimeoutError, recovers via catch, and leaks 0 slots
    captured: dict[str, Any] = {}

    async def _hang(ctx: Any) -> str:
        await asyncio.sleep(5.0)
        return "never"

    def _catch(ctx: Any, err: GraphError) -> list[Any]:
        captured["is_timeout"] = isinstance(err, GraphTimeoutError)
        captured["code"] = err.code
        return [task("fallback", lambda c: f"recovered:{err.code}")]

    g = define_graph(
        "timeout-catch",
        [
            task("slow", _hang, timeout_ms=35, catch=_catch),
            task("downstream", lambda ctx: f"after:{ctx.output('slow')['fallback']}", depends_on=["slow"]),
        ],
    )
    pool = LanePool(concurrency=2)
    sched = Scheduler(pool=pool)
    res = await sched.run(g, {})

    assert res.status == "completed"
    assert captured == {"is_timeout": True, "code": "GRAPH_TIMEOUT"}
    assert res.root_outputs["slow"] == {"fallback": "recovered:GRAPH_TIMEOUT"}
    assert res.root_outputs["downstream"] == "after:recovered:GRAPH_TIMEOUT"
    stats = pool.get_lane_stats("default")
    assert stats.active_slots == 0
    assert stats.queued == 0


@pytest.mark.asyncio
async def test_async_on_event_ordered_and_task_cancel_releases_slots() -> None:
    # 1. Async `on_event` callbacks are chained sequentially: `node-start` always completes
    # before `node-complete` starts, even when `node-start` awaits a longer sleep.
    observed: list[tuple[str, str]] = []

    async def _on_event(ev: dict[str, Any]) -> None:
        if ev["type"] == "node-start":
            await asyncio.sleep(0.03)
        observed.append((ev["nodeId"], ev["type"]))

    g_ev = define_graph("event-order", [task("fast", lambda ctx: "done")])
    sched = Scheduler(concurrency=2)
    res = await sched.run(g_ev, {}, on_event=_on_event)
    assert res.status == "completed"
    assert observed == [("fast", "node-start"), ("fast", "node-complete")]

    # 2. Cancelling the outer asyncio.Task running `sched.run()` marks run settled before
    # releasing resources, preventing queued waiters from re-acquiring leaked slots.
    pool = LanePool(concurrency=1)
    sched_single = Scheduler(pool=pool)
    first_started = asyncio.Event()

    async def _blocker(ctx: Any) -> str:
        first_started.set()
        await asyncio.sleep(5.0)
        return "done"

    g_block = define_graph(
        "outer-cancel",
        [
            task("first", _blocker),
            task("queued", _blocker),
        ],
    )
    run_task = asyncio.create_task(sched_single.run(g_block, {}))
    await first_started.wait()
    await asyncio.sleep(0.01)
    run_task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await run_task

    stats = pool.get_lane_stats("default")
    assert stats.active_slots == 0
    assert stats.queued == 0
