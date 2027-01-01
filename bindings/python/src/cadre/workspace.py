"""Idiomatic Python SDK for Copy-on-Write filesystems, seed caches, and Git workspace isolation (`cadre-workspace`)."""

from __future__ import annotations

import asyncio
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Literal

from cadre._native import (
    PyCancelToken,
    PyCowFs,
    PyGitWorkspace,
    PySeedCache,
    PyWorkspaceLease,
)
from cadre.errors import WorkspaceError, rethrow_cadre_error
from cadre.sandbox import CancelToken, PathLike, TimeoutPolicy

ReflinkMode = Literal["auto", "always"]
CheckoutStrategy = Literal["auto", "cow-seed", "git-worktree"]


@dataclass(frozen=True)
class CloneOptions:
    reflink_mode: ReflinkMode = "auto"
    timeout_ms: int | float | None = None
    no_timeout: bool = False

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {"reflinkMode": self.reflink_mode}
        if self.no_timeout:
            wire["noTimeout"] = True
        elif self.timeout_ms is not None:
            wire["timeoutMs"] = float(self.timeout_ms)
        return wire


@dataclass(frozen=True)
class CloneOutcome:
    used_cow: bool

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> CloneOutcome:
        return cls(used_cow=bool(wire.get("usedCow", False)))


@dataclass(frozen=True)
class SeedSpec:
    namespace: str
    key: str
    env_var: str | None = None
    strip_paths: tuple[str, ...] = ()

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {"namespace": self.namespace, "key": self.key}
        if self.env_var is not None:
            wire["envVar"] = self.env_var
        if self.strip_paths:
            wire["stripPaths"] = list(self.strip_paths)
        return wire

    @classmethod
    def from_wire(cls, wire: Mapping[str, Any]) -> SeedSpec:
        return cls(
            namespace=str(wire["namespace"]),
            key=str(wire["key"]),
            env_var=wire.get("envVar"),
            strip_paths=tuple(wire.get("stripPaths") or ()),
        )


@dataclass(frozen=True)
class CommitAuthor:
    name: str
    email: str

    def to_wire(self) -> dict[str, str]:
        return {"name": self.name, "email": self.email}


@dataclass(frozen=True)
class Detached:
    """Detached HEAD worktree checkout (optionally CoW-seeded)."""

    commit: str
    lease_id: str | None = None
    seed: SeedSpec | None = None

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {"mode": "detached", "commit": self.commit}
        if self.lease_id is not None:
            wire["leaseId"] = self.lease_id
        if self.seed is not None:
            wire["seed"] = self.seed.to_wire()
        return wire


@dataclass(frozen=True)
class Branch:
    """Named branch worktree checkout with optional resume."""

    name: str
    base_ref: str | None = None
    resume: bool = False
    worktree_path: PathLike | None = None
    seed: SeedSpec | None = None

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {"mode": "branch", "name": self.name, "resume": self.resume}
        if self.base_ref is not None:
            wire["baseRef"] = self.base_ref
        if self.worktree_path is not None:
            wire["worktreePath"] = str(self.worktree_path)
        if self.seed is not None:
            wire["seed"] = self.seed.to_wire()
        return wire


@dataclass(frozen=True)
class IsolatedCommit:
    """Isolated single-commit repository checkout with `.git` tamper detection."""

    commit: str
    seed: SeedSpec | None = None

    def to_wire(self) -> dict[str, Any]:
        wire: dict[str, Any] = {"mode": "isolatedCommit", "commit": self.commit}
        if self.seed is not None:
            wire["seed"] = self.seed.to_wire()
        return wire


CheckoutMode = Detached | Branch | IsolatedCommit


def _checkout_mode_from_wire(wire: Mapping[str, Any]) -> CheckoutMode:
    mode = str(wire.get("mode", ""))
    seed = SeedSpec.from_wire(wire["seed"]) if wire.get("seed") else None
    if mode == "detached":
        return Detached(
            commit=str(wire["commit"]),
            lease_id=wire.get("leaseId"),
            seed=seed,
        )
    if mode == "branch":
        return Branch(
            name=str(wire["name"]),
            base_ref=wire.get("baseRef"),
            resume=bool(wire.get("resume", False)),
            worktree_path=wire.get("worktreePath"),
            seed=seed,
        )
    return IsolatedCommit(commit=str(wire["commit"]), seed=seed)


class CowFs:
    """Native Copy-on-Write filesystem primitives (`clonefile(2)` / `FICLONE` / fallback)."""

    @staticmethod
    async def clone_dir(
        src: PathLike,
        dest: PathLike,
        *,
        options: CloneOptions | None = None,
        cancel_token: CancelToken | None = None,
    ) -> CloneOutcome:
        token = cancel_token._native if cancel_token is not None else PyCancelToken()
        try:
            raw = await asyncio.to_thread(
                PyCowFs.clone_dir,
                str(src),
                str(dest),
                options.to_wire() if options else None,
                token,
            )
            return CloneOutcome.from_wire(raw)
        except asyncio.CancelledError:
            token.cancel("asyncio task cancelled")
            raise
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_COW_FAILED")

    @staticmethod
    async def clone_file(
        src: PathLike,
        dest: PathLike,
        *,
        options: CloneOptions | None = None,
        cancel_token: CancelToken | None = None,
    ) -> CloneOutcome:
        token = cancel_token._native if cancel_token is not None else PyCancelToken()
        try:
            raw = await asyncio.to_thread(
                PyCowFs.clone_file,
                str(src),
                str(dest),
                options.to_wire() if options else None,
                token,
            )
            return CloneOutcome.from_wire(raw)
        except asyncio.CancelledError:
            token.cancel("asyncio task cancelled")
            raise
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_COW_FAILED")

    @staticmethod
    async def make_tree_removable(root: PathLike) -> None:
        await asyncio.to_thread(PyCowFs.make_tree_removable, str(root))

    @staticmethod
    async def hash_lockfiles(
        worktree_dir: PathLike,
        lockfiles: Sequence[str],
    ) -> dict[str, str]:
        try:
            return await asyncio.to_thread(
                PyCowFs.hash_lockfiles,
                str(worktree_dir),
                list(lockfiles),
            )
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_IO_ERROR")

    @staticmethod
    def compute_cache_seed_key(
        toolchain_version: str,
        lockfile_hashes: Mapping[str, str],
        build_profile: str,
    ) -> str:
        return PyCowFs.compute_cache_seed_key(
            toolchain_version,
            dict(lockfile_hashes),
            build_profile,
        )


class SeedCache:
    """Content-addressed Copy-on-Write seed cache guarded by cross-process OS file locks."""

    def __init__(self, root_dir: PathLike, *, locks_dir: PathLike | None = None) -> None:
        self._native = PySeedCache(str(root_dir), str(locks_dir) if locks_dir is not None else None)

    @property
    def root_dir(self) -> Path:
        return Path(self._native.root_dir)

    @property
    def locks_dir(self) -> Path:
        return Path(self._native.locks_dir)

    def get_seed_path(self, namespace: str, key: str) -> Path:
        try:
            return Path(self._native.get_seed_path(namespace, key))
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_SEED_UNSAFE")

    @staticmethod
    async def has_disallowed_seed_entries(root: PathLike) -> bool:
        return await asyncio.to_thread(PySeedCache.has_disallowed_seed_entries, str(root))

    @staticmethod
    async def sanitize_cloned_seed_tree(root: PathLike) -> None:
        try:
            await asyncio.to_thread(PySeedCache.sanitize_cloned_seed_tree, str(root))
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_SEED_UNSAFE")

    async def has_seed(self, namespace: str, key: str) -> bool:
        try:
            return await asyncio.to_thread(self._native.has_seed, namespace, key)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_IO_ERROR")

    async def promote_seed(
        self,
        namespace: str,
        key: str,
        source_dir: PathLike,
        *,
        strip_paths: Sequence[str] | None = None,
        skip_sanitize: bool = False,
        clone_options: CloneOptions | None = None,
        lock_timeout_ms: int | float | None = None,
        cancel_token: CancelToken | None = None,
    ) -> bool:
        opts: dict[str, Any] = {"skipSanitize": skip_sanitize}
        if strip_paths is not None:
            opts["stripPaths"] = list(strip_paths)
        if clone_options is not None:
            opts["cloneOptions"] = clone_options.to_wire()
        if lock_timeout_ms is not None:
            opts["lockTimeoutMs"] = float(lock_timeout_ms)
        token = cancel_token._native if cancel_token is not None else PyCancelToken()
        try:
            return await asyncio.to_thread(
                self._native.promote_seed,
                namespace,
                key,
                str(source_dir),
                opts,
                token,
            )
        except asyncio.CancelledError:
            token.cancel("asyncio task cancelled")
            raise
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_SEED_UNSAFE")

    async def apply_seed(
        self,
        namespace: str,
        key: str,
        dest_dir: PathLike,
        *,
        strip_paths: Sequence[str] | None = None,
        skip_validation: bool = False,
        clone_options: CloneOptions | None = None,
        lock_timeout_ms: int | float | None = None,
        cancel_token: CancelToken | None = None,
    ) -> bool:
        opts: dict[str, Any] = {"skipValidation": skip_validation}
        if strip_paths is not None:
            opts["stripPaths"] = list(strip_paths)
        if clone_options is not None:
            opts["cloneOptions"] = clone_options.to_wire()
        if lock_timeout_ms is not None:
            opts["lockTimeoutMs"] = float(lock_timeout_ms)
        token = cancel_token._native if cancel_token is not None else PyCancelToken()
        try:
            return await asyncio.to_thread(
                self._native.apply_seed,
                namespace,
                key,
                str(dest_dir),
                opts,
                token,
            )
        except asyncio.CancelledError:
            token.cancel("asyncio task cancelled")
            raise
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_SEED_UNSAFE")


class WorkspaceLease:
    """RAII handle owning a checked-out Git worktree or isolated single-commit repo.

    Supports `async with await workspace.checkout(...) as lease:` to release automatically.
    """

    def __init__(self, native_lease: PyWorkspaceLease) -> None:
        self._native = native_lease

    @property
    def lease_id(self) -> str:
        return self._native.lease_id

    @property
    def path(self) -> Path:
        return Path(self._native.path)

    @property
    def lease_root(self) -> Path:
        return Path(self._native.lease_root)

    @property
    def mode(self) -> CheckoutMode:
        return _checkout_mode_from_wire(self._native.mode)

    @property
    def base_commit(self) -> str:
        return self._native.base_commit

    @property
    def used_cow_checkout(self) -> bool:
        return self._native.used_cow_checkout

    @property
    def cache_dir(self) -> Path | None:
        raw = self._native.cache_dir
        return Path(raw) if raw is not None else None

    @property
    def env(self) -> dict[str, str]:
        return self._native.env

    @property
    def is_released(self) -> bool:
        return self._native.is_released

    async def validate(self) -> None:
        try:
            await asyncio.to_thread(self._native.validate)
        except Exception as exc:
            rethrow_cadre_error(
                exc,
                fallback_domain="workspace",
                fallback_code="WORKSPACE_TAMPER_DETECTED",
            )

    async def commit_changes(
        self,
        message: str,
        *,
        author: CommitAuthor | None = None,
        exclude_paths: Sequence[str] | None = None,
    ) -> str | None:
        try:
            return await asyncio.to_thread(
                self._native.commit_changes,
                message,
                author.to_wire() if author is not None else None,
                list(exclude_paths) if exclude_paths is not None else None,
            )
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_GIT_FAILED")

    def persist(self) -> Path:
        try:
            return Path(self._native.persist())
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_INVALID_REF")

    async def release(self) -> None:
        try:
            await asyncio.to_thread(self._native.release)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_IO_ERROR")

    async def __aenter__(self) -> WorkspaceLease:
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if not self.is_released:
            await self.release()


class GitWorkspace:
    """Unified Git workspace manager backed by OS file locks and CoW seeds."""

    def __init__(
        self,
        repo_root: PathLike,
        state_dir: PathLike,
        *,
        worktrees_root: PathLike | None = None,
        run_id: str | None = None,
        checkout_strategy: CheckoutStrategy = "auto",
        build_seed_cache_root: PathLike | None = None,
        default_author: CommitAuthor | None = None,
        git_timeout: TimeoutPolicy | None = None,
        cow_timeout_ms: int | float | None = None,
        cancel_token: CancelToken | None = None,
    ) -> None:
        cfg: dict[str, Any] = {
            "repoRoot": str(repo_root),
            "stateDir": str(state_dir),
            "checkoutStrategy": checkout_strategy,
        }
        if worktrees_root is not None:
            cfg["worktreesRoot"] = str(worktrees_root)
        if run_id is not None:
            cfg["runId"] = run_id
        if build_seed_cache_root is not None:
            cfg["buildSeedCacheRoot"] = str(build_seed_cache_root)
        if default_author is not None:
            cfg["defaultAuthor"] = default_author.to_wire()
        if git_timeout is not None:
            cfg["gitTimeout"] = git_timeout.to_wire()
        if cow_timeout_ms is not None:
            cfg["cowTimeoutMs"] = float(cow_timeout_ms)

        try:
            self._native = PyGitWorkspace(
                cfg,
                cancel_token._native if cancel_token is not None else None,
            )
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_INVALID_REF")

    @property
    def repo_root(self) -> Path:
        return Path(self._native.repo_root)

    @property
    def state_dir(self) -> Path:
        return Path(self._native.state_dir)

    @property
    def worktrees_root(self) -> Path:
        return Path(self._native.worktrees_root)

    @property
    def run_id(self) -> str:
        return self._native.run_id

    @property
    def strategy(self) -> str:
        return self._native.strategy

    async def checkout(self, mode: CheckoutMode) -> WorkspaceLease:
        try:
            native_lease = await asyncio.to_thread(self._native.checkout, mode.to_wire())
            return WorkspaceLease(native_lease)
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_GIT_FAILED")

    async def remove_worktree(self, worktree_path: PathLike) -> None:
        try:
            await asyncio.to_thread(self._native.remove_worktree, str(worktree_path))
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_GIT_FAILED")

    async def prune_orphans(
        self,
        *,
        include_branches: bool = False,
        max_age_ms: int | float | None = None,
    ) -> list[Path]:
        opts: dict[str, Any] = {"includeBranches": include_branches}
        if max_age_ms is not None:
            opts["maxAgeMs"] = float(max_age_ms)
        try:
            pruned = await asyncio.to_thread(self._native.prune_orphans, opts)
            return [Path(p) for p in pruned]
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_IO_ERROR")

    async def dispose(self, *, remove_seeds: bool = False) -> None:
        try:
            await asyncio.to_thread(self._native.dispose, {"removeSeeds": remove_seeds})
        except Exception as exc:
            rethrow_cadre_error(exc, fallback_domain="workspace", fallback_code="WORKSPACE_IO_ERROR")


__all__ = [
    "Branch",
    "CheckoutMode",
    "CheckoutStrategy",
    "CloneOptions",
    "CloneOutcome",
    "CommitAuthor",
    "CowFs",
    "Detached",
    "GitWorkspace",
    "IsolatedCommit",
    "ReflinkMode",
    "SeedCache",
    "SeedSpec",
    "WorkspaceError",
    "WorkspaceLease",
]
