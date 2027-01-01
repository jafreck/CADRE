"""CADRE Python SDK backed by Rust core crates via PyO3 (`abi3-py310`)."""

from __future__ import annotations

from cadre import agent, graph, sandbox, workspace
from cadre._native import VERSION, native_info
from cadre.errors import (
    AgentError,
    CadreError,
    GraphError,
    GraphLoopExhaustionError,
    GraphTimeoutError,
    SandboxError,
    WorkspaceError,
)

__version__ = VERSION

__all__ = [
    "VERSION",
    "__version__",
    "AgentError",
    "CadreError",
    "GraphError",
    "GraphLoopExhaustionError",
    "GraphTimeoutError",
    "SandboxError",
    "WorkspaceError",
    "agent",
    "graph",
    "native_info",
    "sandbox",
    "workspace",
]
