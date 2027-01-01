"""Idiomatic Python SDK for the ACP-first agent runtime (`cadre-agent`)."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator, Callable, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Literal

from cadre._native import (
    PyAgentRunner,
    PyAgentStream,
    PyCancelToken,
    PyCostEstimator,
    PyFileAgentLogHandle,
    PyFileAgentLogSink,
    PyRateLimitGate,
    classify_agent_error,
    default_model_pricing_py,
    extract_mcp_loopback_ports_py,
    format_agent_event_py,
    parse_claude_json_envelope,
    parse_claude_stream_json_line,
    parse_retry_after_ms,
    prepare_agent_launch,
)
from cadre.errors import AgentError, rethrow_cadre_error
from cadre.sandbox import CancelToken, PathLike, Sandbox, TimeoutPolicy

AgentEffort = Literal["none", "minimal", "low", "medium", "high", "xhigh", "max"]
AgentAdapterKind = Literal["acp", "copilot", "antigravity", "deepseek", "claude"]
AgentErrorKind = Literal["rate-limit", "transport", "auth", "cli", "unknown"]
AgentRunStatus = Literal["completed", "failed", "timed-out", "cancelled"]
UsageStatus = Literal["complete", "partial", "estimated"]


def is_transient_error_kind(kind: str | None) -> bool:
    """Return `True` for transient error kinds (`rate-limit` or `transport`)."""
    return kind in ("rate-limit", "transport")


@dataclass(frozen=True)
class ToolPolicy:
    """Semantic tool/capability policy enforced natively by ACP permission gating & CLI adapters."""

    shell: bool | None = None
    write: bool | None = None
    delegate: bool | None = None
    allow: Sequence[str] | None = None
    deny: Sequence[str] | None = None

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {}
        if self.shell is not None:
            wire["shell"] = self.shell
        if self.write is not None:
            wire["write"] = self.write
        if self.delegate is not None:
            wire["delegate"] = self.delegate
        # Preserve empty list `[]` explicitly for fail-closed allowlist enforcement!
        if self.allow is not None:
            wire["allow"] = list(self.allow)
        if self.deny is not None:
            wire["deny"] = list(self.deny)
        return wire


@dataclass(frozen=True)
class McpServerSpec:
    """Normalized MCP server specification (`stdio` or `http`)."""

    transport: Literal["stdio", "http"]
    command: str | None = None
    args: Sequence[str] | None = None
    env: Mapping[str, str] | None = None
    cwd: PathLike | None = None
    url: str | None = None
    headers: Mapping[str, str] | None = None

    @classmethod
    def stdio(
        cls,
        command: str,
        *,
        args: Sequence[str] = (),
        env: Mapping[str, str] | None = None,
        cwd: PathLike | None = None,
    ) -> McpServerSpec:
        return cls(
            transport="stdio",
            command=command,
            args=tuple(args),
            env=dict(env) if env is not None else None,
            cwd=str(cwd) if cwd is not None else None,
        )

    @classmethod
    def http(
        cls,
        url: str,
        *,
        headers: Mapping[str, str] | None = None,
    ) -> McpServerSpec:
        return cls(
            transport="http",
            url=url,
            headers=dict(headers) if headers is not None else None,
        )

    def to_wire(self) -> dict[str, Any]:
        if self.transport == "stdio":
            wire: dict[str, Any] = {"transport": "stdio", "command": self.command or ""}
            if self.args is not None:
                wire["args"] = list(self.args)
            if self.env is not None:
                wire["env"] = dict(self.env)
            if self.cwd is not None:
                wire["cwd"] = str(self.cwd)
            return wire
        wire = {"transport": "http", "url": self.url or ""}
        if self.headers is not None:
            wire["headers"] = dict(self.headers)
        return wire


@dataclass(frozen=True)
class AgentFilesystemPolicy:
    writable_roots: Sequence[PathLike] | None = None
    readable_roots: Sequence[PathLike] | None = None
    add_dirs: Sequence[PathLike] | None = None

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {}
        if self.writable_roots is not None:
            wire["writableRoots"] = [str(p) for p in self.writable_roots]
        if self.readable_roots is not None:
            wire["readableRoots"] = [str(p) for p in self.readable_roots]
        if self.add_dirs is not None:
            wire["addDirs"] = [str(p) for p in self.add_dirs]
        return wire


@dataclass(frozen=True)
class ModelTokenCounts:
    input: int
    output: int
    cache_read: int | None = None
    cache_write: int | None = None
    thought: int | None = None

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> ModelTokenCounts:
        return cls(
            input=int(wire.get("input", 0)),
            output=int(wire.get("output", 0)),
            cache_read=int(wire["cacheRead"]) if wire.get("cacheRead") is not None else None,
            cache_write=int(wire["cacheWrite"]) if wire.get("cacheWrite") is not None else None,
            thought=int(wire["thought"]) if wire.get("thought") is not None else None,
        )

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {
            "input": self.input,
            "output": self.output,
        }
        if self.cache_read is not None:
            wire["cacheRead"] = self.cache_read
        if self.cache_write is not None:
            wire["cacheWrite"] = self.cache_write
        if self.thought is not None:
            wire["thought"] = self.thought
        return wire


@dataclass(frozen=True)
class TokenUsage:
    input: int
    output: int
    total: int
    model: str
    fresh_input: int | None = None
    cache_read: int | None = None
    cache_write: int | None = None
    thought: int | None = None
    observed_model: str | None = None
    by_model: dict[str, ModelTokenCounts] | None = None
    cost_usd: float | None = None
    status: UsageStatus | None = None
    structured_only: bool | None = None

    @property
    def thought_tokens(self) -> int | None:
        return self.thought

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any] | None) -> TokenUsage | None:
        if not wire:
            return None
        inp = int(wire.get("input", 0))
        out = int(wire.get("output", 0))
        by_model_raw = wire.get("byModel")
        by_model = (
            {k: ModelTokenCounts.from_wire(v) for k, v in by_model_raw.items()}
            if isinstance(by_model_raw, Mapping)
            else None
        )
        return cls(
            input=inp,
            output=out,
            total=int(wire.get("total", inp + out)),
            model=str(wire.get("model", "unknown")),
            fresh_input=int(wire["freshInput"]) if wire.get("freshInput") is not None else None,
            cache_read=int(wire["cacheRead"]) if wire.get("cacheRead") is not None else None,
            cache_write=int(wire["cacheWrite"]) if wire.get("cacheWrite") is not None else None,
            thought=int(wire["thought"]) if wire.get("thought") is not None else None,
            observed_model=wire.get("observedModel"),
            by_model=by_model,
            cost_usd=float(wire["costUsd"]) if wire.get("costUsd") is not None else None,
            status=wire.get("status"),
            structured_only=wire.get("structuredOnly"),
        )

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {
            "input": self.input,
            "output": self.output,
            "total": self.total,
            "model": self.model,
        }
        if self.fresh_input is not None:
            wire["freshInput"] = self.fresh_input
        if self.cache_read is not None:
            wire["cacheRead"] = self.cache_read
        if self.cache_write is not None:
            wire["cacheWrite"] = self.cache_write
        if self.thought is not None:
            wire["thought"] = self.thought
        if self.observed_model is not None:
            wire["observedModel"] = self.observed_model
        if self.by_model is not None:
            wire["byModel"] = {k: v.to_wire() for k, v in self.by_model.items()}
        if self.cost_usd is not None:
            wire["costUsd"] = self.cost_usd
        if self.status is not None:
            wire["status"] = self.status
        if self.structured_only is not None:
            wire["structuredOnly"] = self.structured_only
        return wire


@dataclass(frozen=True)
class AgentErrorDetail:
    message: str
    kind: AgentErrorKind
    retry_after_ms: int | None = None
    code: str | None = None

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> AgentErrorDetail:
        return cls(
            message=str(wire.get("message", "")),
            kind=wire.get("kind", "unknown"),
            retry_after_ms=(
                int(wire["retryAfterMs"]) if wire.get("retryAfterMs") is not None else None
            ),
            code=wire.get("code"),
        )


@dataclass(frozen=True)
class AgentEvent:
    """Normalized live agent stream event."""

    type: Literal["text", "thinking", "tool_start", "tool_end", "usage", "error", "raw"]
    text: str | None = None
    delta: bool | None = None
    message_id: str | None = None
    call_id: str | None = None
    name: str | None = None
    args: Any = None
    ok: bool | None = None
    error: str | None = None
    usage: TokenUsage | None = None
    message: str | None = None
    kind: AgentErrorKind | None = None
    retry_after_ms: int | None = None
    stream: Literal["stdout", "stderr"] | None = None
    raw: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> AgentEvent:
        ev_type = wire["type"]
        return cls(
            type=ev_type,
            text=wire.get("text"),
            delta=wire.get("delta"),
            message_id=wire.get("messageId"),
            call_id=wire.get("callId"),
            name=wire.get("name"),
            args=wire.get("args"),
            ok=wire.get("ok"),
            error=wire.get("error"),
            usage=TokenUsage.from_wire(wire.get("usage")),
            message=wire.get("message"),
            kind=wire.get("kind"),
            retry_after_ms=(
                int(wire["retryAfterMs"]) if wire.get("retryAfterMs") is not None else None
            ),
            stream=wire.get("stream"),
            raw=dict(wire),
        )

    def to_wire(self) -> dict[str, Any]:
        if self.raw:
            return dict(self.raw)
        wire: dict[str, Any] = {"type": self.type}
        if self.text is not None:
            wire["text"] = self.text
        if self.delta is not None:
            wire["delta"] = self.delta
        if self.message_id is not None:
            wire["messageId"] = self.message_id
        if self.call_id is not None:
            wire["callId"] = self.call_id
        if self.name is not None:
            wire["name"] = self.name
        if self.args is not None:
            wire["args"] = self.args
        if self.ok is not None:
            wire["ok"] = self.ok
        if self.error is not None:
            wire["error"] = self.error
        if self.usage is not None:
            wire["usage"] = self.usage.to_wire()
        if self.message is not None:
            wire["message"] = self.message
        if self.kind is not None:
            wire["kind"] = self.kind
        if self.retry_after_ms is not None:
            wire["retryAfterMs"] = self.retry_after_ms
        if self.stream is not None:
            wire["stream"] = self.stream
        return wire


@dataclass(frozen=True)
class AgentToolCallSummary:
    name: str
    ok: bool

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> AgentToolCallSummary:
        return cls(name=str(wire["name"]), ok=bool(wire["ok"]))


@dataclass(frozen=True)
class AgentRequest:
    """Request passed to `AgentRunner.run()` or `AgentRunner.stream()`."""

    prompt: str
    cwd: PathLike
    adapter: str | None = None
    invocation_id: str | None = None
    system_prompt: str | None = None
    model: str | None = None
    effort: AgentEffort | None = None
    tools: ToolPolicy | None = None
    mcp_servers: Mapping[str, McpServerSpec] | None = None
    filesystem: AgentFilesystemPolicy | None = None
    timeout: TimeoutPolicy | None = None
    env: Mapping[str, str | None] | None = None
    tags: Mapping[str, str] | None = None
    provider_options: Mapping[str, Any] | None = None
    structured_usage_only: bool | None = None
    on_event: Callable[[AgentEvent], Any] | None = None
    cancel_token: CancelToken | None = None

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {
            "prompt": self.prompt,
            "cwd": str(self.cwd),
        }
        if self.adapter is not None:
            wire["adapter"] = self.adapter
        if self.invocation_id is not None:
            wire["invocationId"] = self.invocation_id
        if self.system_prompt is not None:
            wire["systemPrompt"] = self.system_prompt
        if self.model is not None:
            wire["model"] = self.model
        if self.effort is not None:
            wire["effort"] = self.effort
        if self.tools is not None:
            wire["tools"] = self.tools.to_wire()
        if self.mcp_servers is not None:
            wire["mcpServers"] = {k: v.to_wire() for k, v in self.mcp_servers.items()}
        if self.filesystem is not None:
            wire["filesystem"] = self.filesystem.to_wire()
        if self.timeout is not None:
            wire["timeout"] = self.timeout.to_wire()
        if self.env is not None:
            wire["env"] = dict(self.env)
        if self.tags is not None:
            wire["tags"] = dict(self.tags)
        if self.provider_options is not None:
            wire["providerOptions"] = dict(self.provider_options)
        if self.structured_usage_only is not None:
            wire["structuredUsageOnly"] = self.structured_usage_only
        return wire


@dataclass(frozen=True)
class AgentResponse:
    """Terminal response from an agent invocation."""

    ok: bool
    status: AgentRunStatus
    adapter: str
    text: str
    exit_code: int | None
    duration_ms: int
    usage: TokenUsage | None
    tool_calls: tuple[AgentToolCallSummary, ...]
    stderr: str
    model: str | None = None
    queue_delay_ms: int | None = None
    timeout_axis: str | None = None
    cost_usd: float | None = None
    error: AgentErrorDetail | None = None
    raw_stdout: str | None = None
    provider_meta: dict[str, Any] | None = None
    raw: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> AgentResponse:
        raw_tc = wire.get("toolCalls") or ()
        return cls(
            ok=bool(wire["ok"]),
            status=wire["status"],
            adapter=str(wire["adapter"]),
            text=str(wire.get("text", "")),
            exit_code=int(wire["exitCode"]) if wire.get("exitCode") is not None else None,
            duration_ms=int(wire.get("durationMs", 0)),
            usage=TokenUsage.from_wire(wire.get("usage")),
            tool_calls=tuple(AgentToolCallSummary.from_wire(t) for t in raw_tc),
            stderr=str(wire.get("stderr", "")),
            model=wire.get("model"),
            queue_delay_ms=(
                int(wire["queueDelayMs"]) if wire.get("queueDelayMs") is not None else None
            ),
            timeout_axis=wire.get("timeoutAxis"),
            cost_usd=float(wire["costUsd"]) if wire.get("costUsd") is not None else None,
            error=AgentErrorDetail.from_wire(wire["error"]) if wire.get("error") else None,
            raw_stdout=wire.get("rawStdout"),
            provider_meta=(
                dict(wire["providerMeta"]) if isinstance(wire.get("providerMeta"), Mapping) else None
            ),
            raw=dict(wire),
        )


@dataclass(frozen=True)
class PreparedLaunch:
    """Redacted launch summary returned by `prepare_launch()`."""

    adapter: str
    command: str
    args: tuple[str, ...]
    cwd: str
    allowed_loopback_ports: tuple[int, ...]
    allow_local_loopback: bool
    env: dict[str, str | None]
    writable_roots: tuple[str, ...] | None = None
    readable_roots: tuple[str, ...] = ()

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> PreparedLaunch:
        wr = wire.get("writableRoots")
        return cls(
            adapter=str(wire["adapter"]),
            command=str(wire["command"]),
            args=tuple(wire.get("args", ())),
            cwd=str(wire["cwd"]),
            allowed_loopback_ports=tuple(int(p) for p in wire.get("allowedLoopbackPorts", ())),
            allow_local_loopback=bool(wire.get("allowLocalLoopback", False)),
            env=dict(wire.get("env", {})),
            writable_roots=tuple(wr) if wr is not None else None,
            readable_roots=tuple(wire.get("readableRoots", ())),
        )


@dataclass(frozen=True)
class AgentAdapter:
    """Declarative Rust-backed agent adapter specification."""

    name: str
    kind: AgentAdapterKind
    options: Mapping[str, Any] = field(default_factory=dict)
    default_model: str | None = None

    def to_wire(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "kind": self.kind,
            "options": dict(self.options),
        }

    async def prepare_launch(self, request: AgentRequest, *, confined: bool = True) -> PreparedLaunch:
        try:
            raw = await asyncio.to_thread(
                prepare_agent_launch,
                self.to_wire(),
                request.to_wire(),
                confined,
            )
            return PreparedLaunch.from_wire(raw)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")


# ============================================================================
# Adapter profile factories
# ============================================================================


def acp(
    command: str,
    *,
    args: Sequence[str] | None = None,
    name: str | None = None,
    model: str | None = None,
    effort: AgentEffort | None = None,
    timeout_ms: int | None = None,
    env: Mapping[str, str | None] | None = None,
    extra_readable_roots: Sequence[PathLike] | None = None,
    allow_local_loopback: bool | None = None,
    session_meta: Mapping[str, Any] | None = None,
    structured_usage_only: bool | None = None,
) -> AgentAdapter:
    """Create a generic ACP v1 adapter for any ACP-compliant command."""
    resolved_name = (name or "").strip() or "acp"
    opts: dict[str, Any] = {"name": resolved_name, "command": command}
    if args is not None:
        opts["args"] = list(args)
    if model is not None:
        opts["model"] = model
    if effort is not None:
        opts["effort"] = effort
    if timeout_ms is not None:
        opts["timeoutMs"] = timeout_ms
    if env is not None:
        opts["env"] = dict(env)
    if extra_readable_roots is not None:
        opts["extraReadableRoots"] = [str(p) for p in extra_readable_roots]
    if allow_local_loopback is not None:
        opts["allowLocalLoopback"] = allow_local_loopback
    if session_meta is not None:
        opts["sessionMeta"] = dict(session_meta)
    if structured_usage_only is not None:
        opts["structuredUsageOnly"] = structured_usage_only
    return AgentAdapter(name=resolved_name, kind="acp", options=opts, default_model=model)


def copilot(
    *,
    cli_command: str | None = None,
    model: str | None = None,
    effort: AgentEffort | None = None,
    context_tier: str | None = None,
    timeout_ms: int | None = None,
    no_custom_instructions: bool = False,
    disable_builtin_mcps: bool = False,
    tools: Sequence[str] | None = None,
    structured_usage_only: bool = False,
    extra_args: Sequence[str] | None = None,
    auth_token: str | None = None,
) -> AgentAdapter:
    """Create the built-in GitHub Copilot ACP adapter (`copilot --acp --stdio`)."""
    opts: dict[str, Any] = {}
    if cli_command is not None:
        opts["cliCommand"] = cli_command
    if model is not None:
        opts["model"] = model
    if effort is not None:
        opts["effort"] = effort
    if context_tier is not None:
        opts["contextTier"] = context_tier
    if timeout_ms is not None:
        opts["timeoutMs"] = timeout_ms
    if no_custom_instructions:
        opts["noCustomInstructions"] = True
    if disable_builtin_mcps:
        opts["disableBuiltinMcps"] = True
    if tools is not None:
        opts["tools"] = list(tools)
    if structured_usage_only:
        opts["structuredUsageOnly"] = True
    if extra_args is not None:
        opts["extraArgs"] = list(extra_args)
    if auth_token is not None:
        opts["authToken"] = auth_token
    return AgentAdapter(name="copilot", kind="copilot", options=opts, default_model=model)


def antigravity(
    *,
    cli_command: str | None = None,
    model: str | None = None,
    effort: AgentEffort | None = None,
    context_tier: str | None = None,
    timeout_ms: int | None = None,
    structured_usage_only: bool = False,
    extra_args: Sequence[str] | None = None,
    auth_seed: Mapping[str, Any] | None = None,
) -> AgentAdapter:
    """Create the built-in Google Antigravity ACP adapter (`agy acp --stdio`)."""
    opts: dict[str, Any] = {}
    if cli_command is not None:
        opts["cliCommand"] = cli_command
    if model is not None:
        opts["model"] = model
    if effort is not None:
        opts["effort"] = effort
    if context_tier is not None:
        opts["contextTier"] = context_tier
    if timeout_ms is not None:
        opts["timeoutMs"] = timeout_ms
    if structured_usage_only:
        opts["structuredUsageOnly"] = True
    if extra_args is not None:
        opts["extraArgs"] = list(extra_args)
    if auth_seed is not None:
        opts["authSeed"] = dict(auth_seed)
    return AgentAdapter(name="antigravity", kind="antigravity", options=opts, default_model=model)


def deepseek(
    *,
    cli_command: str | None = None,
    profile: str | None = None,
    patch_path: str | None = None,
    model: str | None = None,
    effort: AgentEffort | None = None,
    timeout_ms: int | None = None,
    structured_usage_only: bool = False,
    extra_args: Sequence[str] | None = None,
) -> AgentAdapter:
    """Create the built-in DeepSeek Harness ACP adapter (`dsh --profile acp`)."""
    opts: dict[str, Any] = {}
    if cli_command is not None:
        opts["cliCommand"] = cli_command
    if profile is not None:
        opts["profile"] = profile
    if patch_path is not None:
        opts["patchPath"] = patch_path
    if model is not None:
        opts["model"] = model
    if effort is not None:
        opts["effort"] = effort
    if timeout_ms is not None:
        opts["timeoutMs"] = timeout_ms
    if structured_usage_only:
        opts["structuredUsageOnly"] = True
    if extra_args is not None:
        opts["extraArgs"] = list(extra_args)
    return AgentAdapter(name="deepseek", kind="deepseek", options=opts, default_model=model)


def claude(
    *,
    cli_command: str | None = None,
    model: str | None = None,
    effort: AgentEffort | None = None,
    output_format: Literal["stream-json", "json"] | None = None,
    prompt_transport: Literal["stdin", "auto", "argv"] | None = None,
    timeout_ms: int | None = None,
    built_in_tools: Sequence[str] | None = None,
    allowed_tools: Sequence[str] | None = None,
    strict_mcp_config: bool | None = None,
    mcp_config_format: Literal["bare", "wrapped"] | None = None,
    structured_usage_only: bool = False,
    extra_args: Sequence[str] | None = None,
) -> AgentAdapter:
    """Create the built-in Claude CLI `stream-json` fallback adapter."""
    opts: dict[str, Any] = {}
    if cli_command is not None:
        opts["cliCommand"] = cli_command
    if model is not None:
        opts["model"] = model
    if effort is not None:
        opts["effort"] = effort
    if output_format is not None:
        opts["outputFormat"] = output_format
    if prompt_transport is not None:
        opts["promptTransport"] = prompt_transport
    if timeout_ms is not None:
        opts["timeoutMs"] = timeout_ms
    if built_in_tools is not None:
        opts["builtInTools"] = list(built_in_tools)
    if allowed_tools is not None:
        opts["allowedTools"] = list(allowed_tools)
    if strict_mcp_config is not None:
        opts["strictMcpConfig"] = strict_mcp_config
    if mcp_config_format is not None:
        opts["mcpConfigFormat"] = mcp_config_format
    if structured_usage_only:
        opts["structuredUsageOnly"] = True
    if extra_args is not None:
        opts["extraArgs"] = list(extra_args)
    return AgentAdapter(name="claude", kind="claude", options=opts, default_model=model)


# ============================================================================
# RateLimitGate, CostEstimator, FileAgentLogSink
# ============================================================================


class RateLimitGate:
    """Shared or per-adapter backoff pause coordinator backed by Rust `cadre-agent`."""

    def __init__(
        self,
        *,
        base_delay_ms: int | None = None,
        max_delay_ms: int | None = None,
        jitter_ratio: float | None = None,
        transport_base_delay_ms: int | None = None,
        transport_max_delay_ms: int | None = None,
        _native: PyRateLimitGate | None = None,
    ) -> None:
        if _native is not None:
            self._native = _native
            return
        opts: dict[str, Any] = {}
        if base_delay_ms is not None:
            opts["baseDelayMs"] = base_delay_ms
        if max_delay_ms is not None:
            opts["maxDelayMs"] = max_delay_ms
        if jitter_ratio is not None:
            opts["jitterRatio"] = jitter_ratio
        if transport_base_delay_ms is not None:
            opts["transportBaseDelayMs"] = transport_base_delay_ms
        if transport_max_delay_ms is not None:
            opts["transportMaxDelayMs"] = transport_max_delay_ms
        try:
            self._native = PyRateLimitGate(opts or None)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")

    async def wait_if_paused(self, *, cancel_token: CancelToken | None = None) -> int:
        token = cancel_token._native if cancel_token is not None else PyCancelToken()
        try:
            return await asyncio.to_thread(self._native.wait_if_paused, token)
        except asyncio.CancelledError:
            token.cancel("asyncio task cancelled")
            raise
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_CANCELLED")

    def record_rate_limit(self, retry_after_ms: int | float | None = None) -> int:
        try:
            return self._native.record_rate_limit(
                float(retry_after_ms) if retry_after_ms is not None else None
            )
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")

    def record_transport_failure(self, retry_after_ms: int | float | None = None) -> int:
        try:
            return self._native.record_transport_failure(
                float(retry_after_ms) if retry_after_ms is not None else None
            )
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")

    def record_success(self) -> None:
        self._native.record_success()

    def is_paused(self) -> bool:
        return self._native.is_paused()

    def remaining_pause_ms(self) -> int:
        return self._native.remaining_pause_ms()

    def state(self) -> dict[str, Any]:
        return self._native.state()

    def reset(self) -> None:
        self._native.reset()


@dataclass(frozen=True)
class CostEstimate:
    total_tokens: int
    input_tokens: int
    output_tokens: int
    input_cost: float
    output_cost: float
    total_cost: float
    model: str
    cached_input_tokens: int | None = None
    cache_write_input_tokens: int | None = None
    cache_savings: float | None = None

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> CostEstimate:
        return cls(
            total_tokens=int(wire["totalTokens"]),
            input_tokens=int(wire["inputTokens"]),
            output_tokens=int(wire["outputTokens"]),
            input_cost=float(wire["inputCost"]),
            output_cost=float(wire["outputCost"]),
            total_cost=float(wire["totalCost"]),
            model=str(wire["model"]),
            cached_input_tokens=(
                int(wire["cachedInputTokens"])
                if wire.get("cachedInputTokens") is not None
                else None
            ),
            cache_write_input_tokens=(
                int(wire["cacheWriteInputTokens"])
                if wire.get("cacheWriteInputTokens") is not None
                else None
            ),
            cache_savings=(
                float(wire["cacheSavings"])
                if wire.get("cacheSavings") is not None
                else None
            ),
        )


class CostEstimator:
    """Prompt-cache-aware token cost estimator backed by Rust `cadre-agent`."""

    def __init__(
        self,
        *,
        models: Mapping[str, Mapping[str, float]] | None = None,
        cost_overrides: Mapping[str, Mapping[str, float]] | None = None,
        pricing_unit: Literal["per1k", "per1m", "per-1k", "per-1m"] | None = None,
        cache_discount: float | None = None,
        cache_write_multiplier: float | None = None,
    ) -> None:
        cfg: dict[str, Any] = {}
        if models is not None:
            cfg["models"] = {k: dict(v) for k, v in models.items()}
        if cost_overrides is not None:
            cfg["costOverrides"] = {k: dict(v) for k, v in cost_overrides.items()}
        if pricing_unit is not None:
            unit_map = {"per-1k": "per1k", "per-1m": "per1m", "per1k": "per1k", "per1m": "per1m"}
            cfg["pricingUnit"] = unit_map.get(pricing_unit, pricing_unit)
        if cache_discount is not None:
            cfg["cacheDiscount"] = cache_discount
        if cache_write_multiplier is not None:
            cfg["cacheWriteMultiplier"] = cache_write_multiplier
        try:
            self._native = PyCostEstimator(cfg or None)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")

    def estimate(
        self,
        input_tokens: int,
        output_tokens: int,
        *,
        model: str | None = None,
        cached_input_tokens: int = 0,
        cache_write_tokens: int = 0,
    ) -> CostEstimate:
        try:
            raw = self._native.estimate(
                input_tokens,
                output_tokens,
                model,
                cached_input_tokens,
                cache_write_tokens,
            )
            return CostEstimate.from_wire(raw)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")

    def estimate_usage(self, usage: TokenUsage) -> CostEstimate:
        try:
            raw = self._native.estimate_usage(usage.to_wire())
            return CostEstimate.from_wire(raw)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")

    @staticmethod
    def format_usd(cost: float) -> str:
        return PyCostEstimator.format_usd(cost)

    @staticmethod
    def default_pricing() -> dict[str, Any]:
        return default_model_pricing_py()


class FileAgentLogHandle:
    """Active per-invocation log handle writing formatted `.log` and structured `.jsonl`."""

    def __init__(self, native_handle: PyFileAgentLogHandle) -> None:
        self._native = native_handle

    async def on_event(self, event: AgentEvent) -> None:
        try:
            await asyncio.to_thread(self._native.on_event, event.to_wire())
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")

    async def flush(self) -> None:
        try:
            await asyncio.to_thread(self._native.flush)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")

    async def close(
        self,
        *,
        response: AgentResponse | None = None,
        error: str | None = None,
    ) -> None:
        try:
            await asyncio.to_thread(
                self._native.close,
                response.raw if response is not None else None,
                error,
            )
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")


class FileAgentLogSink:
    """Async buffered JSONL & formatted-text file log sink backed by Rust `cadre-agent`."""

    def __init__(self, log_dir: PathLike) -> None:
        self._native = PyFileAgentLogSink(str(log_dir))

    @property
    def log_dir(self) -> Path:
        return Path(self._native.log_dir)

    async def start(
        self,
        invocation_id: str,
        adapter: str,
        *,
        model: str | None = None,
        tags: Mapping[str, str] | None = None,
    ) -> FileAgentLogHandle:
        try:
            handle = await asyncio.to_thread(
                self._native.start,
                invocation_id,
                adapter,
                model,
                dict(tags) if tags is not None else None,
            )
            return FileAgentLogHandle(handle)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")


# ============================================================================
# AgentRunStream & AgentRunner
# ============================================================================


class AgentRunStream:
    """Pull-based async-iterable agent stream with automatic cancellation on early break.

    Usage:
        stream = runner.stream(req)
        async for event in stream:
            ...
        response = await stream.result()

    Or as an async context manager for deterministic cleanup on early exit:
        async with runner.stream(req) as stream:
            async for event in stream:
                break
    """

    def __init__(
        self,
        native_stream: PyAgentStream,
        *,
        on_event: Callable[[AgentEvent], Any] | None = None,
    ) -> None:
        self._native = native_stream
        self._on_event = on_event
        self._iterated = False
        self._stream_ended = False
        self._result_future: asyncio.Task[AgentResponse] | None = None

    def cancel(self, reason: str | None = None) -> None:
        """Trigger cooperative cancellation (sends ACP `session/cancel` before SIGTERM)."""
        self._native.cancel(reason)

    async def result(self) -> AgentResponse:
        """Await the terminal `AgentResponse` (idempotent; cached after first resolution)."""
        if self._result_future is None:
            self._result_future = asyncio.create_task(self._consume_result())
        return await self._result_future

    async def _consume_result(self) -> AgentResponse:
        try:
            raw = await asyncio.to_thread(self._native.result)
            return AgentResponse.from_wire(raw)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_PROTOCOL_ERROR")

    def __aiter__(self) -> AsyncIterator[AgentEvent]:
        if self._iterated:
            raise AgentError("AgentRunStream can only be iterated once", code="AGENT_PROTOCOL_ERROR")
        self._iterated = True
        return self._iterate()

    async def _iterate(self) -> AsyncIterator[AgentEvent]:
        try:
            while True:
                try:
                    raw = await asyncio.to_thread(self._native.next_event)
                except asyncio.CancelledError:
                    self._native.cancel("Agent stream task cancelled")
                    raise
                except Exception as exc:
                    rethrow_cadre_error(
                        exc,
                        fallback_domain="agent",
                        fallback_code="AGENT_PROTOCOL_ERROR",
                    )
                if raw is None:
                    self._stream_ended = True
                    break
                event = AgentEvent.from_wire(raw)
                if self._on_event is not None:
                    maybe = self._on_event(event)
                    if asyncio.iscoroutine(maybe):
                        await maybe
                yield event
        finally:
            if not self._stream_ended:
                self._native.cancel("Agent stream aborted")
            if self._result_future is None:
                # Drain/reap the Rust background task without blocking early break callers.
                self._result_future = asyncio.create_task(self._consume_result())
                self._result_future.add_done_callback(_consume_background_exception)

    async def __aenter__(self) -> AgentRunStream:
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if not self._stream_ended:
            self._native.cancel("AgentRunStream context exited")
        if self._result_future is None:
            self._result_future = asyncio.create_task(self._consume_result())
        try:
            await self._result_future
        except AgentError:
            pass


def _consume_background_exception(task: asyncio.Task[Any]) -> None:
    if not task.cancelled():
        task.exception()


RateLimitPolicyArg = (
    Literal["per-adapter", "none"]
    | RateLimitGate
    | Mapping[str, RateLimitGate]
)


class AgentRunner:
    """Multi-adapter ACP-first agent runner backed by Rust `cadre-agent` + `cadre-sandbox`."""

    def __init__(
        self,
        adapters: Mapping[str, AgentAdapter],
        *,
        sandbox: Sandbox,
        default_adapter: str | None = None,
        rate_limit_gate: RateLimitPolicyArg = "per-adapter",
        invocation_delay_ms: int = 0,
        log_sink: FileAgentLogSink | None = None,
        cost_estimator: CostEstimator | None = None,
    ) -> None:
        if not adapters:
            raise AgentError("AgentRunner requires at least one adapter", code="AGENT_INVALID_CONFIG")

        resolved_default = default_adapter
        if resolved_default is not None:
            if resolved_default not in adapters:
                raise AgentError(
                    f'Unknown default_adapter "{resolved_default}"',
                    code="AGENT_INVALID_CONFIG",
                )
        elif len(adapters) == 1:
            resolved_default = next(iter(adapters.keys()))

        self._adapters = dict(adapters)
        self._default_adapter = resolved_default

        rust_policy: str = "per-adapter"
        native_shared_gate: PyRateLimitGate | None = None
        native_explicit_gates: dict[str, PyRateLimitGate] | None = None

        if isinstance(rate_limit_gate, RateLimitGate):
            native_shared_gate = rate_limit_gate._native
        elif rate_limit_gate == "none":
            rust_policy = "none"
        elif rate_limit_gate == "per-adapter":
            rust_policy = "per-adapter"
        elif isinstance(rate_limit_gate, Mapping):
            native_explicit_gates = {}
            for name, gate in rate_limit_gate.items():
                if not isinstance(gate, RateLimitGate):
                    raise AgentError(
                        f'Invalid RateLimitGate instance for adapter "{name}"',
                        code="AGENT_INVALID_CONFIG",
                    )
                native_explicit_gates[name] = gate._native
        else:
            raise AgentError(
                f"Unsupported rate_limit_gate value: {rate_limit_gate!r}",
                code="AGENT_INVALID_CONFIG",
            )

        wire_adapters = [
            {"name": name, "kind": adapter.kind, "options": dict(adapter.options)}
            for name, adapter in adapters.items()
        ]
        wire_cfg: dict[str, Any] = {
            "adapters": wire_adapters,
            "rateLimitPolicy": rust_policy,
            "invocationDelayMs": invocation_delay_ms,
        }
        if resolved_default is not None:
            wire_cfg["defaultAdapter"] = resolved_default

        try:
            self._native = PyAgentRunner(
                wire_cfg,
                sandbox._native,
                native_shared_gate,
                log_sink._native if log_sink is not None else None,
                cost_estimator._native if cost_estimator is not None else None,
                native_explicit_gates,
            )
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")

    def list_adapters(self) -> list[str]:
        return self._native.list_adapters()

    def rate_limit_gate(self, adapter_name: str | None = None) -> RateLimitGate | None:
        native_gate = self._native.rate_limit_gate(adapter_name)
        return RateLimitGate(_native=native_gate) if native_gate is not None else None

    async def prepare_launch(self, request: AgentRequest) -> PreparedLaunch:
        try:
            raw = await asyncio.to_thread(self._native.prepare_launch, request.to_wire())
            return PreparedLaunch.from_wire(raw)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")

    def stream(
        self,
        request: AgentRequest,
        *,
        cancel_token: CancelToken | None = None,
    ) -> AgentRunStream:
        effective_tok = cancel_token or request.cancel_token
        try:
            native_stream = self._native.stream(
                request.to_wire(),
                effective_tok._native if effective_tok is not None else None,
            )
            return AgentRunStream(native_stream, on_event=request.on_event)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_PROTOCOL_ERROR")

    async def run(
        self,
        request: AgentRequest,
        *,
        cancel_token: CancelToken | None = None,
    ) -> AgentResponse:
        if request.on_event is not None:
            async with self.stream(request, cancel_token=cancel_token) as run_stream:
                async for _ in run_stream:
                    pass
                return await run_stream.result()

        effective_tok = cancel_token or request.cancel_token
        native_tok = effective_tok._native if effective_tok is not None else PyCancelToken()
        try:
            raw = await asyncio.to_thread(self._native.run, request.to_wire(), native_tok)
            return AgentResponse.from_wire(raw)
        except asyncio.CancelledError:
            native_tok.cancel("asyncio task cancelled")
            raise
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_PROTOCOL_ERROR")


def extract_mcp_loopback_ports(mcp_servers: Mapping[str, McpServerSpec]) -> list[int]:
    try:
        return extract_mcp_loopback_ports_py({k: v.to_wire() for k, v in mcp_servers.items()})
    except Exception as exc:
        rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")


def format_agent_event(event: AgentEvent) -> str | None:
    try:
        return format_agent_event_py(event.to_wire())
    except Exception as exc:
        rethrow_cadre_error(exc, fallback_domain="agent", fallback_code="AGENT_INVALID_CONFIG")


__all__ = [
    "AgentAdapter",
    "AgentAdapterKind",
    "AgentEffort",
    "AgentError",
    "AgentErrorDetail",
    "AgentErrorKind",
    "AgentEvent",
    "AgentFilesystemPolicy",
    "AgentRequest",
    "AgentResponse",
    "AgentRunStatus",
    "AgentRunStream",
    "AgentRunner",
    "AgentToolCallSummary",
    "CostEstimate",
    "CostEstimator",
    "FileAgentLogHandle",
    "FileAgentLogSink",
    "McpServerSpec",
    "ModelTokenCounts",
    "PreparedLaunch",
    "RateLimitGate",
    "RateLimitPolicyArg",
    "TokenUsage",
    "ToolPolicy",
    "UsageStatus",
    "acp",
    "antigravity",
    "classify_agent_error",
    "claude",
    "copilot",
    "deepseek",
    "extract_mcp_loopback_ports",
    "format_agent_event",
    "is_transient_error_kind",
    "parse_claude_json_envelope",
    "parse_claude_stream_json_line",
    "parse_retry_after_ms",
]
