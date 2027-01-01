"""Structured CADRE error hierarchy decoded from Rust `CADRE_ERROR:<json>` payloads."""

from __future__ import annotations

import json
from typing import Any, NoReturn

CADRE_ERROR_PREFIX = "CADRE_ERROR:"


class CadreError(Exception):
    """Base exception for all CADRE errors with a stable machine-readable `.code`."""

    code: str
    domain: str
    meta: dict[str, Any] | None

    def __init__(
        self,
        message: str,
        *,
        code: str = "CADRE_ERROR",
        domain: str = "cadre",
        meta: dict[str, Any] | None = None,
    ) -> None:
        super().__init__(message)
        self.code = code
        self.domain = domain
        self.meta = meta


class SandboxError(CadreError):
    """Error raised by OS/container sandbox policy, helper discovery, or process lifecycle."""

    def __init__(
        self,
        message: str,
        *,
        code: str = "SANDBOX_PROCESS_FAILED",
        meta: dict[str, Any] | None = None,
    ) -> None:
        super().__init__(message, code=code, domain="sandbox", meta=meta)


class WorkspaceError(CadreError):
    """Error raised by CoW filesystem, seed cache, or Git worktree isolation."""

    def __init__(
        self,
        message: str,
        *,
        code: str = "WORKSPACE_IO_ERROR",
        meta: dict[str, Any] | None = None,
    ) -> None:
        super().__init__(message, code=code, domain="workspace", meta=meta)

    @property
    def command(self) -> str | None:
        return self.meta.get("command") if self.meta else None

    @property
    def exit_code(self) -> int | None:
        return self.meta.get("exitCode") if self.meta else None

    @property
    def stderr(self) -> str | None:
        return self.meta.get("stderr") if self.meta else None


class GraphError(CadreError):
    """Error raised by DAG planning, lane pool, checkpoint validation, or graph execution."""

    graph_id: str | None
    node_id: str | None
    execution_path: str | None
    causes: tuple[GraphError, ...]

    def __init__(
        self,
        message: str,
        *,
        code: str = "GRAPH_NODE_FAILED",
        meta: dict[str, Any] | None = None,
        graph_id: str | None = None,
        node_id: str | None = None,
        execution_path: str | None = None,
        causes: tuple[GraphError, ...] = (),
    ) -> None:
        super().__init__(message, code=code, domain="graph", meta=meta)
        self.graph_id = graph_id
        self.node_id = node_id
        self.execution_path = execution_path
        self.causes = causes


class GraphTimeoutError(GraphError):
    """Graph or task execution exceeded its configured timeout."""

    def __init__(
        self,
        message: str,
        *,
        graph_id: str | None = None,
        node_id: str | None = None,
        execution_path: str | None = None,
        causes: tuple[GraphError, ...] = (),
    ) -> None:
        super().__init__(
            message,
            code="GRAPH_TIMEOUT",
            graph_id=graph_id,
            node_id=node_id,
            execution_path=execution_path,
            causes=causes,
        )


class GraphLoopExhaustionError(GraphError):
    """Loop node reached `max_iterations` without satisfying convergence."""

    def __init__(
        self,
        message: str,
        *,
        graph_id: str | None = None,
        node_id: str | None = None,
        execution_path: str | None = None,
        causes: tuple[GraphError, ...] = (),
    ) -> None:
        super().__init__(
            message,
            code="GRAPH_CONVERGENCE_FAILED",
            graph_id=graph_id,
            node_id=node_id,
            execution_path=execution_path,
            causes=causes,
        )


class AgentError(CadreError):
    """Error raised by the ACP-first agent runtime, rate limit gate, or adapters."""

    def __init__(
        self,
        message: str,
        *,
        code: str = "AGENT_PROTOCOL_ERROR",
        meta: dict[str, Any] | None = None,
    ) -> None:
        super().__init__(message, code=code, domain="agent", meta=meta)

    @property
    def retry_after_ms(self) -> int | None:
        if self.meta and isinstance(self.meta.get("retryAfterMs"), (int, float)):
            return int(self.meta["retryAfterMs"])
        return None


def decode_cadre_error(
    exc: BaseException,
    *,
    fallback_domain: str = "cadre",
    fallback_code: str = "CADRE_ERROR",
) -> CadreError:
    """Decode a Rust `CADRE_ERROR:<json>` exception into a typed `CadreError` subclass."""
    if isinstance(exc, CadreError):
        return exc

    raw = str(exc)
    idx = raw.find(CADRE_ERROR_PREFIX)
    if idx != -1:
        payload_str = raw[idx + len(CADRE_ERROR_PREFIX) :]
        try:
            payload = json.loads(payload_str)
        except json.JSONDecodeError:
            payload = None
        if isinstance(payload, dict):
            domain = str(payload.get("domain", fallback_domain))
            code = str(payload.get("code", fallback_code))
            message = str(payload.get("message", raw))
            meta = payload.get("meta")
            meta_dict = meta if isinstance(meta, dict) else None
            return _construct_error(domain, code, message, meta_dict)

    return _construct_error(fallback_domain, fallback_code, raw, None)


def _construct_error(
    domain: str,
    code: str,
    message: str,
    meta: dict[str, Any] | None,
) -> CadreError:
    if domain == "sandbox":
        return SandboxError(message, code=code, meta=meta)
    if domain == "workspace":
        return WorkspaceError(message, code=code, meta=meta)
    if domain == "graph":
        if code == "GRAPH_TIMEOUT":
            return GraphTimeoutError(message)
        if code == "GRAPH_CONVERGENCE_FAILED":
            return GraphLoopExhaustionError(message)
        return GraphError(message, code=code, meta=meta)
    if domain == "agent":
        return AgentError(message, code=code, meta=meta)
    return CadreError(message, code=code, domain=domain, meta=meta)


def rethrow_cadre_error(
    exc: BaseException,
    *,
    fallback_domain: str = "cadre",
    fallback_code: str = "CADRE_ERROR",
) -> NoReturn:
    """Decode and raise a typed `CadreError` subclass chaining from `exc`."""
    decoded = decode_cadre_error(
        exc,
        fallback_domain=fallback_domain,
        fallback_code=fallback_code,
    )
    raise decoded from exc


__all__ = [
    "CADRE_ERROR_PREFIX",
    "AgentError",
    "CadreError",
    "GraphError",
    "GraphLoopExhaustionError",
    "GraphTimeoutError",
    "SandboxError",
    "WorkspaceError",
    "decode_cadre_error",
    "rethrow_cadre_error",
]
