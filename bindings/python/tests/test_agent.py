"""Parity tests for `cadre.agent` (fake ACP server, streaming & early-break cancel, ToolPolicy,
Copilot `_meta` usage enrichment, RateLimitGate, CostEstimator, FileAgentLogSink, and Claude fallback).
"""

from __future__ import annotations

import json
import os
import stat
import sys
from pathlib import Path

import pytest

from cadre.agent import (
    AgentEvent,
    AgentRequest,
    AgentResponse,
    AgentRunner,
    CostEstimator,
    FileAgentLogSink,
    McpServerSpec,
    ModelTokenCounts,
    RateLimitGate,
    TokenUsage,
    ToolPolicy,
    acp,
    classify_agent_error,
    claude,
    copilot,
    deepseek,
    extract_mcp_loopback_ports,
    format_agent_event,
    parse_claude_json_envelope,
    parse_claude_stream_json_line,
    parse_retry_after_ms,
)
from cadre.errors import AgentError
from cadre.sandbox import Sandbox


def _python_read_roots() -> list[Path]:
    roots: list[Path] = []
    for raw in (sys.prefix, sys.base_prefix, os.path.dirname(os.path.realpath(sys.executable))):
        p = Path(raw).resolve()
        if p.exists() and p not in roots:
            roots.append(p)
    return roots


def _make_sandbox(tmp_path: Path) -> Sandbox:
    scratch = tmp_path / "scratch"
    scratch.mkdir(parents=True, exist_ok=True)
    return Sandbox(
        scratch,
        extra_read_roots=[*_python_read_roots(), tmp_path],
    )


FAKE_ACP_PYTHON = r"""
import json
import os
import sys

mode = os.environ.get("FAKE_ACP_MODE", "normal")
config_calls = 0


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def read_msg():
    for raw in sys.stdin:
        line = raw.strip()
        if not line:
            continue
        return json.loads(line)
    return None


while True:
    msg = read_msg()
    if msg is None:
        break
    mid = msg.get("id")
    method = msg.get("method")

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "fake-py-acp", "version": "1.0.0"},
                "agentCapabilities": {"mcpCapabilities": {"http": True}, "sessionCapabilities": {}},
            },
        })
    elif method == "session/new":
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "sessionId": "sess-py-1",
                "configOptions": [
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "gpt-5",
                        "options": [{"value": "gpt-5", "name": "GPT-5"}],
                    },
                    {
                        "id": "reasoning_effort",
                        "name": "Reasoning Effort",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": "medium",
                        "options": [
                            {"value": "medium", "name": "Medium"},
                            {"value": "high", "name": "High"},
                        ],
                    },
                ],
            },
        })
    elif method == "session/set_config_option":
        config_calls += 1
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "configOptions": [
                    {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "gpt-5", "options": []},
                    {"id": "reasoning_effort", "name": "Reasoning Effort", "category": "thought_level", "type": "select", "currentValue": msg["params"]["value"], "options": []},
                ],
            },
        })
    elif method == "session/prompt":
        sid = msg["params"]["sessionId"]
        if mode == "cancel_on_break":
            # Emit one chunk then wait for session/cancel from the client!
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "waiting-for-cancel"}},
                },
            })
            while True:
                follow = read_msg()
                if follow is None:
                    break
                if follow.get("method") == "session/cancel":
                    send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "cancelled"}})
                    break
            continue

        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Analyzing request."}},
            },
        })

        tc_kind = "execute" if mode == "deny_shell" else "read"
        tc_title = "Run bash" if mode == "deny_shell" else "Read README.md"
        send({
            "jsonrpc": "2.0",
            "id": 701,
            "method": "session/request_permission",
            "params": {
                "sessionId": sid,
                "toolCall": {"toolCallId": "tc-1", "title": tc_title, "kind": tc_kind, "rawInput": {"path": "README.md"}},
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                ],
            },
        })

        decision = None
        while True:
            reply = read_msg()
            if reply is None:
                break
            if reply.get("id") == 701:
                decision = (reply.get("result") or {}).get("outcome", {}).get("optionId")
                break

        if decision == "allow_once":
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {"sessionUpdate": "tool_call", "toolCallId": "tc-1", "title": tc_title, "kind": tc_kind, "status": "in_progress"},
                },
            })
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {"sessionUpdate": "tool_call_update", "toolCallId": "tc-1", "status": "completed"},
                },
            })

        prompt_text = msg["params"]["prompt"][0]["text"]
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {
                        "type": "text",
                        "text": json.dumps({"prompt": prompt_text, "decision": decision, "configCalls": config_calls}),
                    },
                },
            },
        })

        result_payload = {
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 400,
                "outputTokens": 60,
                "cachedReadTokens": 100,
                "cachedWriteTokens": 20,
                "thoughtTokens": 15,
                "totalTokens": 460,
            },
        }
        if mode != "no_provider_cost":
            result_payload["_meta"] = {
                "github.com/copilot": {
                    "premiumRequests": 1,
                    "assistant.usage": {"model": "gpt-5", "cost": 0.0055},
                }
            }
        send({"jsonrpc": "2.0", "id": mid, "result": result_payload})
"""


FAKE_CLAUDE_PYTHON = r"""
import json
import sys

prompt = sys.stdin.read().strip()

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

emit({"type": "system", "subtype": "init", "model": "claude-sonnet-4-5"})
emit({
    "type": "assistant",
    "message": {
        "id": "msg_1",
        "model": "claude-sonnet-4-5",
        "content": [
            {"type": "thinking", "thinking": "Checking prompt"},
            {"type": "text", "text": f"CLAUDE:{prompt}"},
        ],
    },
})
emit({
    "type": "result",
    "subtype": "success",
    "is_error": False,
    "result": f"CLAUDE:{prompt}",
    "total_cost_usd": 0.0042,
    "usage": {
        "input_tokens": 120,
        "output_tokens": 30,
        "cache_read_input_tokens": 50,
        "cache_creation_input_tokens": 10,
    },
})
"""


def _write_fake_acp(tmp_path: Path) -> Path:
    script = tmp_path / "fake_acp.py"
    script.write_text(FAKE_ACP_PYTHON, encoding="utf-8")
    return script


def _write_fake_claude_cli(tmp_path: Path) -> Path:
    py_script = tmp_path / "fake_claude_impl.py"
    py_script.write_text(FAKE_CLAUDE_PYTHON, encoding="utf-8")

    if os.name == "nt":
        wrapper = tmp_path / "fake-claude.cmd"
        wrapper.write_text(
            f'@echo off\r\n"{sys.executable}" -u "{py_script}" %*\r\n',
            encoding="utf-8",
        )
        return wrapper

    wrapper = tmp_path / "fake-claude"
    wrapper.write_text(
        f'#!/bin/sh\nexec "{sys.executable}" -u "{py_script}" "$@"\n',
        encoding="utf-8",
    )
    wrapper.chmod(wrapper.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return wrapper


@pytest.mark.asyncio
async def test_acp_run_stream_usage_copilot_meta_and_early_break_cancel(tmp_path: Path) -> None:
    work = tmp_path / "work"
    work.mkdir()
    fake_acp = _write_fake_acp(tmp_path)
    sb = _make_sandbox(tmp_path)
    log_dir = tmp_path / "logs"
    log_sink = FileAgentLogSink(log_dir)

    runner = AgentRunner(
        {"fake": acp(sys.executable, args=["-u", str(fake_acp)], name="fake", model="gpt-5")},
        sandbox=sb,
        log_sink=log_sink,
    )
    assert runner.list_adapters() == ["fake"]

    # 1. Full run() with PromptResponse.usage + Copilot `_meta` cost/model enrichment + FileAgentLogSink
    resp = await runner.run(
        AgentRequest(
            prompt="hello-acp",
            cwd=work,
            effort="high",
            invocation_id="inv-py-1",
            tags={"suite": "pytest"},
        )
    )
    assert resp.ok is True
    assert resp.status == "completed"
    parsed = json.loads(resp.text)
    assert parsed["prompt"] == "hello-acp"
    assert parsed["decision"] == "allow_once"
    assert parsed["configCalls"] >= 1
    assert resp.usage is not None
    assert resp.usage.input == 400
    assert resp.usage.output == 60
    assert resp.usage.cache_read == 100
    assert resp.usage.cache_write == 20
    assert resp.usage.thought == 15
    assert resp.usage.thought_tokens == 15
    assert resp.usage.total == 460
    assert resp.cost_usd == pytest.approx(0.0055, abs=1e-6)
    assert resp.model == "gpt-5"

    # Verify FileAgentLogSink wrote log artifacts
    written_files = list(log_dir.iterdir())
    assert any(p.suffix == ".jsonl" for p in written_files)

    # 2. Live streaming via `async for event in stream:`
    events: list[AgentEvent] = []
    async with runner.stream(AgentRequest(prompt="stream-me", cwd=work)) as stream:
        async for ev in stream:
            events.append(ev)
        stream_resp = await stream.result()

    assert stream_resp.ok is True
    ev_types = [e.type for e in events]
    assert "thinking" in ev_types
    assert "tool_start" in ev_types
    assert "tool_end" in ev_types
    assert "text" in ev_types

    # 3. Early `break` cancels the ACP session cleanly via `session/cancel`!
    seen_before_break: list[AgentEvent] = []
    async with runner.stream(
        AgentRequest(
            prompt="cancel-me",
            cwd=work,
            env={"FAKE_ACP_MODE": "cancel_on_break"},
        )
    ) as cancel_stream:
        async for ev in cancel_stream:
            seen_before_break.append(ev)
            break
    cancel_resp = await cancel_stream.result()
    assert len(seen_before_break) == 1
    assert seen_before_break[0].type == "thinking"
    assert cancel_resp.status == "cancelled"
    assert cancel_resp.ok is False


@pytest.mark.asyncio
async def test_acp_tool_policy_deny_shell_and_fail_closed_empty_allowlist(tmp_path: Path) -> None:
    work = tmp_path / "work"
    work.mkdir()
    fake_acp = _write_fake_acp(tmp_path)
    sb = _make_sandbox(tmp_path)

    runner = AgentRunner(
        {"fake": acp(sys.executable, args=["-u", str(fake_acp)], name="fake")},
        sandbox=sb,
    )

    # 1. `shell=False` rejects execute permission request
    resp_shell = await runner.run(
        AgentRequest(
            prompt="try-shell",
            cwd=work,
            tools=ToolPolicy(shell=False),
            env={"FAKE_ACP_MODE": "deny_shell"},
        )
    )
    assert resp_shell.ok is True
    assert json.loads(resp_shell.text)["decision"] == "reject_once"

    # 2. Fail-closed `allow=[]` denies even read tool permission requests!
    resp_empty = await runner.run(
        AgentRequest(
            prompt="try-read",
            cwd=work,
            tools=ToolPolicy(allow=[]),
        )
    )
    assert resp_empty.ok is True
    assert json.loads(resp_empty.text)["decision"] == "reject_once"

    # 3. Explicit `deny` list denies matching tool title
    resp_deny = await runner.run(
        AgentRequest(
            prompt="try-read-denied",
            cwd=work,
            tools=ToolPolicy(deny=["Read README.md"]),
        )
    )
    assert resp_deny.ok is True
    assert json.loads(resp_deny.text)["decision"] == "reject_once"


@pytest.mark.asyncio
async def test_rate_limit_gate_shared_explicit_map_cost_estimator_and_redacted_launch(
    tmp_path: Path,
) -> None:
    work = tmp_path / "work"
    work.mkdir()
    fake_acp = _write_fake_acp(tmp_path)
    sb = _make_sandbox(tmp_path)

    # 1. Shared RateLimitGate
    shared = RateLimitGate(base_delay_ms=15, max_delay_ms=100, jitter_ratio=0.0)
    r_shared = AgentRunner(
        {
            "a": acp(sys.executable, args=["-u", str(fake_acp)], name="a"),
            "b": acp(sys.executable, args=["-u", str(fake_acp)], name="b"),
        },
        sandbox=sb,
        default_adapter="a",
        rate_limit_gate=shared,
    )
    applied_ms = shared.record_rate_limit(20)
    assert applied_ms >= 20
    assert shared.is_paused() is True
    gate_b = r_shared.rate_limit_gate("b")
    assert gate_b is not None
    assert gate_b.is_paused() is True
    waited = await gate_b.wait_if_paused()
    assert waited >= 0
    shared.record_success()
    shared.reset()
    assert shared.is_paused() is False

    # 2. Explicit per-adapter RateLimitGate map
    gate_1 = RateLimitGate(base_delay_ms=10, max_delay_ms=50, jitter_ratio=0.0)
    gate_2 = RateLimitGate(base_delay_ms=10, max_delay_ms=50, jitter_ratio=0.0)
    r_map = AgentRunner(
        {
            "one": acp(sys.executable, args=["-u", str(fake_acp)], name="one"),
            "two": acp(sys.executable, args=["-u", str(fake_acp)], name="two"),
        },
        sandbox=sb,
        default_adapter="one",
        rate_limit_gate={"one": gate_1, "two": gate_2},
    )
    gate_1.record_rate_limit(500)
    assert r_map.rate_limit_gate("one").is_paused() is True  # type: ignore[union-attr]
    assert r_map.rate_limit_gate("two").is_paused() is False  # type: ignore[union-attr]
    gate_1.reset()

    # 3. CostEstimator populates cost_usd when provider omits cost
    estimator = CostEstimator(
        cost_overrides={"gpt-5": {"input": 0.01, "output": 0.03}},
        pricing_unit="per-1k",
    )
    est = estimator.estimate(1000, 500, model="gpt-5")
    assert est.model == "gpt-5"
    assert est.total_tokens == 1500
    assert est.total_cost == pytest.approx(0.025, abs=1e-6)
    assert CostEstimator.format_usd(est.total_cost) == "$0.0250"

    est_usage = estimator.estimate_usage(TokenUsage(input=1000, output=500, total=1500, model="gpt-5"))
    assert est_usage.total_cost == pytest.approx(0.025, abs=1e-6)

    r_cost = AgentRunner(
        {"fake": acp(sys.executable, args=["-u", str(fake_acp)], name="fake", model="gpt-5")},
        sandbox=sb,
        cost_estimator=estimator,
    )
    resp_cost = await r_cost.run(
        AgentRequest(
            prompt="estimate-me",
            cwd=work,
            env={"FAKE_ACP_MODE": "no_provider_cost"},
        )
    )
    assert resp_cost.ok is True
    assert resp_cost.cost_usd is not None and resp_cost.cost_usd > 0

    # 4. prepare_launch redacts sensitive env values!
    cop = copilot(auth_token="gho_super_secret_token", model="gpt-5")
    ds = deepseek(model="deepseek-reasoner")
    r_red = AgentRunner({"copilot": cop, "deepseek": ds}, sandbox=sb, default_adapter="copilot")
    prepared = await r_red.prepare_launch(
        AgentRequest(
            prompt="test",
            cwd=work,
            env={"DEEPSEEK_API_KEY": "sk-top-secret", "RUST_LOG": "info"},
        )
    )
    assert prepared.env.get("COPILOT_GITHUB_TOKEN") == "[REDACTED]"
    assert prepared.env.get("DEEPSEEK_API_KEY") == "[REDACTED]"
    assert prepared.env.get("RUST_LOG") == "info"

    # Invalid runner config raises AgentError with AGENT_INVALID_CONFIG
    with pytest.raises(AgentError) as cfg_exc:
        AgentRunner({}, sandbox=sb)
    assert cfg_exc.value.code == "AGENT_INVALID_CONFIG"


@pytest.mark.asyncio
async def test_fake_claude_stream_json_fallback_and_helpers(tmp_path: Path) -> None:
    work = tmp_path / "work"
    work.mkdir()
    fake_claude = _write_fake_claude_cli(tmp_path)
    sb = _make_sandbox(tmp_path)

    runner = AgentRunner(
        {"claude": claude(cli_command=str(fake_claude), model="claude-sonnet-4-5")},
        sandbox=sb,
    )

    events: list[AgentEvent] = []
    async with runner.stream(AgentRequest(prompt="hello-claude", cwd=work)) as stream:
        async for ev in stream:
            events.append(ev)
        resp = await stream.result()

    assert resp.ok is True
    assert resp.status == "completed"
    assert resp.text == "CLAUDE:hello-claude"
    assert resp.cost_usd == pytest.approx(0.0042, abs=1e-6)
    assert resp.usage is not None
    assert resp.usage.output == 30
    assert any(e.type == "thinking" for e in events)
    assert any(e.type == "text" for e in events)

    # Pure helper parity checks
    line_events = parse_claude_stream_json_line(
        json.dumps({"type": "assistant", "message": {"content": [{"type": "text", "text": "hi"}]}}),
        "claude-sonnet-4-5",
    )
    assert len(line_events) == 1
    assert line_events[0]["type"] == "text"

    env_parsed = parse_claude_json_envelope(
        json.dumps({"type": "result", "result": "ok", "total_cost_usd": 0.01}),
        "claude-sonnet-4-5",
    )
    assert env_parsed is not None

    classified = classify_agent_error("HTTP 429 Too Many Requests; Retry-After: 5")
    assert classified["kind"] == "rate-limit"
    assert parse_retry_after_ms("Retry-After: 5") == 5000

    ports = extract_mcp_loopback_ports(
        {
            "local": McpServerSpec.http("http://127.0.0.1:4321/mcp"),
            "remote": McpServerSpec.http("https://example.com/mcp"),
        }
    )
    assert ports == [4321]

    formatted = format_agent_event(AgentEvent.from_wire({"type": "text", "text": "hello"}))
    assert formatted is not None


@pytest.mark.asyncio
async def test_multi_model_cost_estimation_and_direct_agent_event_logging(tmp_path: Path) -> None:
    # 1. Multi-model TokenUsage.to_wire() preserves `byModel` for CostEstimator.estimate_usage()
    estimator = CostEstimator(
        models={
            "model-a": {"input": 0.01, "output": 0.02},
            "model-b": {"input": 0.05, "output": 0.10},
        },
        pricing_unit="per-1k",
        cache_discount=0.9,
    )
    usage = TokenUsage(
        input=3000,
        output=1500,
        total=4500,
        model="mixed",
        by_model={
            "model-a": ModelTokenCounts(input=1000, output=500),
            "model-b": ModelTokenCounts(input=2000, output=1000, cache_read=1000),
        },
    )
    wire = usage.to_wire()
    assert wire["byModel"] == {
        "model-a": {"input": 1000, "output": 500},
        "model-b": {"input": 2000, "output": 1000, "cacheRead": 1000},
    }
    est = estimator.estimate_usage(usage)
    # model-a: 1*0.01 + 0.5*0.02 = 0.02
    # model-b: (1*0.05 + 1*0.05*0.1) + 1*0.10 = 0.055 + 0.10 = 0.155
    # total: input_cost=0.065, output_cost=0.11, total_cost=0.175
    assert est.input_cost == pytest.approx(0.065, abs=1e-6)
    assert est.output_cost == pytest.approx(0.11, abs=1e-6)
    assert est.total_cost == pytest.approx(0.175, abs=1e-6)

    # 2. Directly constructed AgentEvent works with both format_agent_event() and FileAgentLogSink
    direct_text = AgentEvent(type="text", text="hello")
    formatted_direct = format_agent_event(direct_text)
    assert formatted_direct is not None
    assert "hello" in formatted_direct

    log_dir = tmp_path / "direct_logs"
    sink = FileAgentLogSink(log_dir)
    handle = await sink.start("inv-direct", "fake", model="model-a", tags={"test": "direct"})
    await handle.on_event(direct_text)
    await handle.on_event(
        AgentEvent(type="tool_start", call_id="c-1", name="read_file", args={"path": "README.md"})
    )
    await handle.on_event(AgentEvent(type="usage", usage=usage))
    await handle.flush()

    # 3. FileAgentLogHandle errors surface as typed AgentError with `.code` (never raw RuntimeError)
    with pytest.raises(AgentError) as bad_ev_exc:
        await handle.on_event(AgentEvent(type="text"))  # missing required `text`
    assert bad_ev_exc.value.code == "AGENT_INVALID_CONFIG"

    bad_resp = AgentResponse(
        ok=True,
        status="completed",
        adapter="fake",
        text="",
        exit_code=0,
        duration_ms=0,
        usage=None,
        tool_calls=(),
        stderr="",
        raw={"broken": True},
    )
    with pytest.raises(AgentError) as bad_close_exc:
        await handle.close(response=bad_resp)
    assert bad_close_exc.value.code == "AGENT_INVALID_CONFIG"

    await handle.close()

    jsonl_files = [p for p in log_dir.iterdir() if p.suffix == ".jsonl"]
    assert len(jsonl_files) == 1
    jsonl_text = jsonl_files[0].read_text(encoding="utf-8")
    assert '"hello"' in jsonl_text
    assert '"read_file"' in jsonl_text
