"""Idiomatic Python SDK for OS/container confinement (`cadre-sandbox`)."""

from __future__ import annotations

import asyncio
import os
from collections.abc import AsyncIterator, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Literal

from cadre._native import (
    PyCancelToken,
    PyConfinedChild,
    PyDockerSandboxDriver,
    PyProcessGroup,
    PySandbox,
    resolve_sandbox_helper_path,
    toolchain_preset_combine,
    toolchain_preset_macos_sdk,
    toolchain_preset_node,
    toolchain_preset_rust_cargo_offline,
)
from cadre.errors import SandboxError, rethrow_cadre_error

PathLike = str | Path
SandboxMode = Literal["auto", "disabled"]
FsRuleKind = Literal["readOnly", "readWrite", "denyWrite", "defaultDenyParent"]


def _bundled_helper_path() -> Path | None:
    bin_name = "cadre-helper.exe" if os.name == "nt" else "cadre-helper"
    candidate = Path(__file__).resolve().parent / "_bin" / bin_name
    if candidate.is_file():
        return candidate
    return None


def resolve_helper_path(explicit: PathLike | None = None) -> Path:
    """Resolve `cadre-helper` following CADRE discovery order:
    1. Explicit path argument
    2. `CADRE_HELPER_PATH` environment variable
    3. Bundled `cadre/_bin/cadre-helper(.exe)` inside the installed wheel
    4. Rust `resolve_sandbox_helper_path()` (sibling binary / `PATH`)
    """
    if explicit is not None:
        try:
            return Path(resolve_sandbox_helper_path(str(explicit)))
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_HELPER_MISSING")

    env_path = os.environ.get("CADRE_HELPER_PATH", "").strip()
    if env_path:
        try:
            return Path(resolve_sandbox_helper_path(env_path))
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_HELPER_MISSING")

    bundled = _bundled_helper_path()
    if bundled is not None:
        return bundled

    try:
        return Path(resolve_sandbox_helper_path(None))
    except Exception as exc:
        rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_HELPER_MISSING")


class CancelToken:
    """Cooperative cancellation token bridged into Rust sandbox, workspace, and agent operations."""

    def __init__(self) -> None:
        self._native = PyCancelToken()

    def cancel(self, reason: str | None = None) -> None:
        self._native.cancel(reason)

    @property
    def is_cancelled(self) -> bool:
        return self._native.is_cancelled

    @property
    def reason(self) -> str | None:
        return self._native.reason


@dataclass(frozen=True)
class FsRule:
    kind: FsRuleKind
    path: str
    label: str | None = None

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {"kind": self.kind, "path": self.path}
        if self.label is not None:
            wire["label"] = self.label
        return wire


@dataclass(frozen=True)
class FsPolicy:
    """Immutable unified filesystem confinement policy."""

    rules: tuple[FsRule, ...] = ()

    def read_only(self, path: PathLike) -> FsPolicy:
        return FsPolicy((*self.rules, FsRule("readOnly", str(path))))

    def read_write(self, path: PathLike) -> FsPolicy:
        return FsPolicy((*self.rules, FsRule("readWrite", str(path))))

    def deny_write(self, path: PathLike, *, label: str | None = None) -> FsPolicy:
        return FsPolicy((*self.rules, FsRule("denyWrite", str(path), label=label)))

    def default_deny_parent(self, path: PathLike) -> FsPolicy:
        return FsPolicy((*self.rules, FsRule("defaultDenyParent", str(path))))

    def merge(self, other: FsPolicy) -> FsPolicy:
        return FsPolicy((*self.rules, *other.rules))

    def to_wire(self) -> dict[str, Any]:
        return {"rules": [r.to_wire() for r in self.rules]}


@dataclass(frozen=True)
class ToolchainPreset:
    name: str
    extra_read_roots: tuple[str, ...] = ()
    extra_path: tuple[str, ...] = ()
    env: Mapping[str, str] = field(default_factory=dict)
    cargo_offline_registry: bool = False

    def to_wire(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "extraReadRoots": list(self.extra_read_roots),
            "extraPath": list(self.extra_path),
            "env": dict(self.env),
            "cargoOfflineRegistry": self.cargo_offline_registry,
        }

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> ToolchainPreset:
        return cls(
            name=str(wire.get("name", "")),
            extra_read_roots=tuple(wire.get("extraReadRoots", ())),
            extra_path=tuple(wire.get("extraPath", ())),
            env=dict(wire.get("env", {})),
            cargo_offline_registry=bool(wire.get("cargoOfflineRegistry", False)),
        )


class ToolchainPresets:
    """Opt-in, composable toolchain presets (never applied implicitly)."""

    @staticmethod
    def macos_sdk() -> ToolchainPreset:
        return ToolchainPreset.from_wire(toolchain_preset_macos_sdk())

    @staticmethod
    def rust_cargo_offline() -> ToolchainPreset:
        return ToolchainPreset.from_wire(toolchain_preset_rust_cargo_offline())

    @staticmethod
    def node() -> ToolchainPreset:
        return ToolchainPreset.from_wire(toolchain_preset_node())

    @staticmethod
    def combine(presets: Sequence[ToolchainPreset]) -> ToolchainPreset:
        try:
            merged = toolchain_preset_combine([p.to_wire() for p in presets])
            return ToolchainPreset.from_wire(merged)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_POLICY_DENIED")


@dataclass(frozen=True)
class LoopbackListener:
    name: str
    host: str | None = None

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {"name": self.name}
        if self.host is not None:
            wire["host"] = self.host
        return wire


@dataclass(frozen=True)
class NetworkPolicy:
    """Orthogonal network confinement policy (`none`, `loopback`, or `online`)."""

    mode: Literal["none", "loopback", "online"] = "none"
    listeners: tuple[LoopbackListener, ...] = ()
    forward_host_ports: tuple[int, ...] = ()
    allowed_loopback_ports: tuple[int, ...] = ()
    allow_local_loopback: bool = False

    @classmethod
    def none(cls, *, listeners: Sequence[LoopbackListener] = ()) -> NetworkPolicy:
        return cls(mode="none", listeners=tuple(listeners))

    @classmethod
    def loopback(cls, *, forward_host_ports: Sequence[int] = ()) -> NetworkPolicy:
        return cls(mode="loopback", forward_host_ports=tuple(forward_host_ports))

    @classmethod
    def online(
        cls,
        *,
        allowed_loopback_ports: Sequence[int] = (),
        allow_local_loopback: bool = False,
        listeners: Sequence[LoopbackListener] = (),
    ) -> NetworkPolicy:
        return cls(
            mode="online",
            allowed_loopback_ports=tuple(allowed_loopback_ports),
            allow_local_loopback=allow_local_loopback,
            listeners=tuple(listeners),
        )

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {"mode": self.mode}
        if self.listeners:
            wire["listeners"] = [l.to_wire() for l in self.listeners]
        if self.forward_host_ports:
            wire["forwardHostPorts"] = list(self.forward_host_ports)
        if self.allowed_loopback_ports:
            wire["allowedLoopbackPorts"] = list(self.allowed_loopback_ports)
        if self.allow_local_loopback:
            wire["allowLocalLoopback"] = True
        return wire


@dataclass(frozen=True)
class TimeoutPolicy:
    """Three-axis monotonic timeout configuration (milliseconds)."""

    total_ms: int | float | None = None
    inactivity_ms: int | float | None = None
    progress_ms: int | float | None = None

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {}
        if self.total_ms is not None:
            wire["totalMs"] = float(self.total_ms)
        if self.inactivity_ms is not None:
            wire["inactivityMs"] = float(self.inactivity_ms)
        if self.progress_ms is not None:
            wire["progressMs"] = float(self.progress_ms)
        return wire


@dataclass(frozen=True)
class ScratchFile:
    relative_path: str
    content: str

    def to_wire(self) -> dict[str, str]:
        return {"relativePath": self.relative_path, "content": self.content}


@dataclass(frozen=True)
class DockerUlimit:
    type: str
    soft: int
    hard: int

    def to_wire(self) -> dict[str, Any]:
        return {"type": self.type, "soft": float(self.soft), "hard": float(self.hard)}


@dataclass(frozen=True)
class DockerResourceLimits:
    cpu_shares: int | None = None
    memory_mb: int | None = None
    pids_limit: int | None = None
    ulimits: tuple[DockerUlimit, ...] = ()

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {}
        if self.cpu_shares is not None:
            wire["cpuShares"] = float(self.cpu_shares)
        if self.memory_mb is not None:
            wire["memoryMb"] = float(self.memory_mb)
        if self.pids_limit is not None:
            wire["pidsLimit"] = float(self.pids_limit)
        if self.ulimits:
            wire["ulimits"] = [u.to_wire() for u in self.ulimits]
        return wire


class DockerSandboxDriver:
    """Eagerly validated Docker container confinement driver configuration."""

    def __init__(
        self,
        image: str,
        *,
        docker_command: str | None = None,
        resources: DockerResourceLimits | None = None,
        extra_run_args: Sequence[str] | None = None,
        probe_runtime: str | None = None,
    ) -> None:
        wire: dict[str, Any] = {"image": image}
        if docker_command is not None:
            wire["dockerCommand"] = docker_command
        if resources is not None:
            wire["resources"] = resources.to_wire()
        if extra_run_args is not None:
            wire["extraRunArgs"] = list(extra_run_args)
        if probe_runtime is not None:
            wire["probeRuntime"] = probe_runtime
        try:
            self._native = PyDockerSandboxDriver(wire)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_POLICY_DENIED")

    @property
    def image(self) -> str:
        return self._native.image

    def validate(self) -> None:
        try:
            self._native.validate()
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_POLICY_DENIED")

    def to_wire(self) -> dict[str, Any]:
        return self._native.to_options()


@dataclass(frozen=True)
class SandboxCapabilities:
    loopback: bool
    forward_host_ports: bool
    loopback_listeners: bool

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> SandboxCapabilities:
        return cls(
            loopback=bool(wire.get("loopback", False)),
            forward_host_ports=bool(wire.get("forwardHostPorts", False)),
            loopback_listeners=bool(wire.get("loopbackListeners", False)),
        )


@dataclass(frozen=True)
class ConfinementCheckResult:
    ok: bool
    confined: bool
    platform: str
    mechanism: str
    capabilities: SandboxCapabilities
    reason: str | None = None

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> ConfinementCheckResult:
        return cls(
            ok=bool(wire["ok"]),
            confined=bool(wire["confined"]),
            platform=str(wire["platform"]),
            mechanism=str(wire["mechanism"]),
            capabilities=SandboxCapabilities.from_wire(wire["capabilities"]),
            reason=wire.get("reason"),
        )


@dataclass(frozen=True)
class ExecResult:
    exit_code: int
    stdout: str
    stderr: str
    duration_ms: int
    timed_out: bool
    timeout_axis: str | None = None
    cancelled: bool = False
    cancel_reason: str | None = None
    signal: str | None = None

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> ExecResult:
        return cls(
            exit_code=int(wire["exitCode"]),
            stdout=str(wire["stdout"]),
            stderr=str(wire["stderr"]),
            duration_ms=int(wire["durationMs"]),
            timed_out=bool(wire["timedOut"]),
            timeout_axis=wire.get("timeoutAxis"),
            cancelled=bool(wire["cancelled"]),
            cancel_reason=wire.get("cancelReason"),
            signal=wire.get("signal"),
        )


class ProcessGroup:
    """Scoped process group tracking sandbox children and explicit external PIDs.

    Supports `with ProcessGroup() as pg:` to terminate all tracked processes on exit.
    """

    def __init__(self) -> None:
        self._native = PyProcessGroup()

    def track_pid(self, pid: int) -> None:
        try:
            self._native.track_pid(pid)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_POLICY_DENIED")

    def untrack_pid(self, pid: int) -> bool:
        return self._native.untrack_pid(pid)

    @property
    def tracked_count(self) -> int:
        return self._native.tracked_count

    def kill_all(self, reason: str | None = None) -> None:
        self._native.kill_all(reason)

    def __enter__(self) -> ProcessGroup:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.kill_all("ProcessGroup context exited")


class _PipeAsyncIterable:
    def __init__(self, reader: Any) -> None:
        self._reader = reader

    def __aiter__(self) -> AsyncIterator[bytes]:
        return self._iterate()

    async def _iterate(self) -> AsyncIterator[bytes]:
        while True:
            try:
                chunk = await asyncio.to_thread(self._reader)
            except Exception as exc:
                rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_PROCESS_FAILED")
            if chunk is None:
                return
            yield chunk


class ConfinedChild:
    """Live streaming handle to a confined subprocess spawned via `Sandbox.spawn()`."""

    def __init__(self, native_child: PyConfinedChild) -> None:
        self._native = native_child
        self._waited = False

    @property
    def pid(self) -> int | None:
        return self._native.pid

    @property
    def stdout(self) -> AsyncIterator[bytes]:
        """Async iterator yielding raw `stdout` byte chunks until EOF."""
        return _PipeAsyncIterable(self._native.read_stdout_chunk).__aiter__()

    @property
    def stderr(self) -> AsyncIterator[bytes]:
        """Async iterator yielding raw `stderr` byte chunks until EOF."""
        return _PipeAsyncIterable(self._native.read_stderr_chunk).__aiter__()

    async def write_stdin(self, data: bytes | str) -> None:
        payload = data.encode("utf-8") if isinstance(data, str) else bytes(data)
        try:
            await asyncio.to_thread(self._native.write_stdin, payload)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_PROCESS_FAILED")

    async def close_stdin(self) -> None:
        await asyncio.to_thread(self._native.close_stdin)

    def note_progress(self) -> None:
        self._native.note_progress()

    def note_activity(self) -> None:
        self._native.note_activity()

    def cancel(self, reason: str | None = None) -> None:
        self._native.cancel(reason)

    async def wait(self) -> ExecResult:
        try:
            raw = await asyncio.to_thread(self._native.wait)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_PROCESS_FAILED")
        self._waited = True
        return ExecResult.from_wire(raw)

    async def __aenter__(self) -> ConfinedChild:
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if not self._waited:
            self.cancel("ConfinedChild context exited")
            try:
                await self.wait()
            except SandboxError:
                pass


def _build_spawn_wire(
    *,
    command: str,
    args: Sequence[str] | None,
    shell: bool | str | None,
    cwd: PathLike,
    network: NetworkPolicy | None,
    writable_roots: Sequence[PathLike] | None,
    readable_roots: Sequence[PathLike] | None,
    unix_socket_dir: PathLike | None,
    env: Mapping[str, str | None] | None,
    scratch_files: Sequence[ScratchFile] | None,
    timeout: TimeoutPolicy | None,
    kill_grace_ms: int | float | None,
) -> dict[str, Any]:
    wire: dict[str, Any] = {
        "command": command,
        "cwd": str(cwd),
    }
    if args is not None:
        wire["args"] = list(args)
    if isinstance(shell, str):
        wire["shellPath"] = shell
    elif shell:
        wire["shell"] = True
    if network is not None:
        wire["network"] = network.to_wire()
    if writable_roots is not None:
        wire["writableRoots"] = [str(p) for p in writable_roots]
    if readable_roots is not None:
        wire["readableRoots"] = [str(p) for p in readable_roots]
    if unix_socket_dir is not None:
        wire["unixSocketDir"] = str(unix_socket_dir)
    if env is not None:
        wire["env"] = dict(env)
    if scratch_files is not None:
        wire["scratchFiles"] = [f.to_wire() for f in scratch_files]
    if timeout is not None:
        wire["timeout"] = timeout.to_wire()
    if kill_grace_ms is not None:
        wire["killGraceMs"] = float(kill_grace_ms)
    return wire


class Sandbox:
    """Immutable OS/container confinement coordinator backed by Rust `cadre-sandbox`."""

    def __init__(
        self,
        scratch_base_dir: PathLike,
        *,
        mode: SandboxMode = "auto",
        docker: DockerSandboxDriver | None = None,
        fs_policy: FsPolicy | None = None,
        allowed_loopback_ports: Sequence[int] | None = None,
        extra_read_roots: Sequence[PathLike] | None = None,
        extra_path: Sequence[PathLike] | None = None,
        presets: Sequence[ToolchainPreset] | None = None,
        helper_path: PathLike | None = None,
        process_group: ProcessGroup | None = None,
        _native: PySandbox | None = None,
    ) -> None:
        if _native is not None:
            self._native = _native
            return

        effective_helper: str | None = None
        if helper_path is not None:
            effective_helper = str(helper_path)
        elif not os.environ.get("CADRE_HELPER_PATH", "").strip():
            bundled = _bundled_helper_path()
            if bundled is not None:
                effective_helper = str(bundled)

        opts: dict[str, Any] = {
            "mode": mode,
            "scratchBaseDir": str(scratch_base_dir),
        }
        if docker is not None:
            opts["docker"] = docker.to_wire()
        if fs_policy is not None:
            opts["fsPolicy"] = fs_policy.to_wire()
        if allowed_loopback_ports is not None:
            opts["allowedLoopbackPorts"] = list(allowed_loopback_ports)
        if extra_read_roots is not None:
            opts["extraReadRoots"] = [str(p) for p in extra_read_roots]
        if extra_path is not None:
            opts["extraPath"] = [str(p) for p in extra_path]
        if presets is not None:
            opts["presets"] = [p.to_wire() for p in presets]
        if effective_helper is not None:
            opts["helperPath"] = effective_helper

        try:
            self._native = PySandbox(
                opts,
                process_group._native if process_group is not None else None,
            )
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_POLICY_DENIED")

    def derive(
        self,
        *,
        fs_policy: FsPolicy | None = None,
        allowed_loopback_ports: Sequence[int] | None = None,
        extra_read_roots: Sequence[PathLike] | None = None,
        extra_path: Sequence[PathLike] | None = None,
        presets: Sequence[ToolchainPreset] | None = None,
        helper_path: PathLike | None = None,
        process_group: ProcessGroup | None = None,
    ) -> Sandbox:
        """Return a derived immutable `Sandbox` with incremental overrides sharing the driver."""
        overrides: dict[str, Any] = {}
        if fs_policy is not None:
            overrides["fsPolicy"] = fs_policy.to_wire()
        if allowed_loopback_ports is not None:
            overrides["allowedLoopbackPorts"] = list(allowed_loopback_ports)
        if extra_read_roots is not None:
            overrides["extraReadRoots"] = [str(p) for p in extra_read_roots]
        if extra_path is not None:
            overrides["extraPath"] = [str(p) for p in extra_path]
        if presets is not None:
            overrides["presets"] = [p.to_wire() for p in presets]
        if helper_path is not None:
            overrides["helperPath"] = str(helper_path)
        try:
            derived = self._native.derive(
                overrides,
                process_group._native if process_group is not None else None,
            )
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_POLICY_DENIED")
        return Sandbox("", _native=derived)

    @property
    def mechanism(self) -> str:
        return self._native.mechanism

    @property
    def confined(self) -> bool:
        return self._native.confined

    @property
    def capabilities(self) -> SandboxCapabilities:
        return SandboxCapabilities.from_wire(self._native.capabilities)

    def resolve_helper_path(self) -> Path:
        try:
            return Path(self._native.resolve_helper_path())
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_HELPER_MISSING")

    async def verify(self) -> ConfinementCheckResult:
        try:
            raw = await asyncio.to_thread(self._native.verify)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_DRIVER_UNAVAILABLE")
        return ConfinementCheckResult.from_wire(raw)

    async def check_health(self) -> ConfinementCheckResult:
        raw = await asyncio.to_thread(self._native.check_health)
        return ConfinementCheckResult.from_wire(raw)

    async def spawn(
        self,
        command: str,
        *,
        args: Sequence[str] | None = None,
        shell: bool | str | None = None,
        cwd: PathLike,
        network: NetworkPolicy | None = None,
        writable_roots: Sequence[PathLike] | None = None,
        readable_roots: Sequence[PathLike] | None = None,
        unix_socket_dir: PathLike | None = None,
        env: Mapping[str, str | None] | None = None,
        scratch_files: Sequence[ScratchFile] | None = None,
        timeout: TimeoutPolicy | None = None,
        kill_grace_ms: int | float | None = None,
        cancel_token: CancelToken | None = None,
    ) -> ConfinedChild:
        wire = _build_spawn_wire(
            command=command,
            args=args,
            shell=shell,
            cwd=cwd,
            network=network,
            writable_roots=writable_roots,
            readable_roots=readable_roots,
            unix_socket_dir=unix_socket_dir,
            env=env,
            scratch_files=scratch_files,
            timeout=timeout,
            kill_grace_ms=kill_grace_ms,
        )
        token = cancel_token._native if cancel_token is not None else PyCancelToken()
        try:
            native_child = await asyncio.to_thread(self._native.spawn, wire, token)
            return ConfinedChild(native_child)
        except asyncio.CancelledError:
            token.cancel("asyncio task cancelled")
            raise
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_PROCESS_FAILED")

    async def exec(
        self,
        command: str,
        *,
        args: Sequence[str] | None = None,
        shell: bool | str | None = None,
        cwd: PathLike,
        network: NetworkPolicy | None = None,
        writable_roots: Sequence[PathLike] | None = None,
        readable_roots: Sequence[PathLike] | None = None,
        unix_socket_dir: PathLike | None = None,
        env: Mapping[str, str | None] | None = None,
        scratch_files: Sequence[ScratchFile] | None = None,
        timeout: TimeoutPolicy | None = None,
        kill_grace_ms: int | float | None = None,
        stdin: bytes | str | None = None,
        max_buffer: int | None = None,
        cancel_token: CancelToken | None = None,
    ) -> ExecResult:
        wire = _build_spawn_wire(
            command=command,
            args=args,
            shell=shell,
            cwd=cwd,
            network=network,
            writable_roots=writable_roots,
            readable_roots=readable_roots,
            unix_socket_dir=unix_socket_dir,
            env=env,
            scratch_files=scratch_files,
            timeout=timeout,
            kill_grace_ms=kill_grace_ms,
        )
        stdin_bytes: bytes | None = None
        if isinstance(stdin, str):
            stdin_bytes = stdin.encode("utf-8")
        elif stdin is not None:
            stdin_bytes = bytes(stdin)

        token = cancel_token._native if cancel_token is not None else PyCancelToken()
        try:
            raw = await asyncio.to_thread(
                self._native.exec,
                wire,
                stdin_bytes,
                max_buffer,
                token,
            )
            return ExecResult.from_wire(raw)
        except asyncio.CancelledError:
            token.cancel("asyncio task cancelled")
            raise
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="sandbox", fallback_code="SANDBOX_PROCESS_FAILED")


__all__ = [
    "CancelToken",
    "ConfinedChild",
    "ConfinementCheckResult",
    "DockerResourceLimits",
    "DockerSandboxDriver",
    "DockerUlimit",
    "ExecResult",
    "FsPolicy",
    "FsRule",
    "LoopbackListener",
    "NetworkPolicy",
    "ProcessGroup",
    "Sandbox",
    "SandboxCapabilities",
    "SandboxError",
    "ScratchFile",
    "TimeoutPolicy",
    "ToolchainPreset",
    "ToolchainPresets",
    "resolve_helper_path",
]
