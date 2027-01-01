"""Parity tests for `cadre.workspace` (`CowFs`, `SeedCache`, `GitWorkspace`, `WorkspaceLease`)."""

from __future__ import annotations

import asyncio
import os
import shutil
import stat
import subprocess
import sys
from pathlib import Path

import pytest

from cadre.errors import WorkspaceError
from cadre.sandbox import CancelToken
from cadre.workspace import (
    Branch,
    CloneOptions,
    CommitAuthor,
    CowFs,
    Detached,
    GitWorkspace,
    IsolatedCommit,
    SeedCache,
    SeedSpec,
)


def _git(cwd: Path, *args: str) -> str:
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "CADRE Test",
        "GIT_AUTHOR_EMAIL": "cadre-test@example.com",
        "GIT_COMMITTER_NAME": "CADRE Test",
        "GIT_COMMITTER_EMAIL": "cadre-test@example.com",
    }
    res = subprocess.run(
        ["git", *args],
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return res.stdout.strip()


def _init_repo(repo_dir: Path) -> str:
    repo_dir.mkdir(parents=True, exist_ok=True)
    _git(repo_dir, "init", "-b", "main")
    (repo_dir / "README.md").write_text("# CADRE Python Test Repo\n", encoding="utf-8")
    (repo_dir / "src").mkdir()
    (repo_dir / "src" / "app.py").write_text("print('v1')\n", encoding="utf-8")
    _git(repo_dir, "add", "-A")
    _git(repo_dir, "commit", "-m", "initial commit")
    return _git(repo_dir, "rev-parse", "HEAD")


@pytest.mark.asyncio
async def test_cowfs_clone_dir_file_removable_and_lockfile_keys(tmp_path: Path) -> None:
    src = tmp_path / "src_tree"
    (src / "sub").mkdir(parents=True)
    (src / "hello.txt").write_text("hello-cow", encoding="utf-8")
    (src / "sub" / "Cargo.lock").write_text("lock-v1", encoding="utf-8")
    (src / "package-lock.json").write_text("npm-v1", encoding="utf-8")

    dest = tmp_path / "cloned_tree"
    outcome = await CowFs.clone_dir(src, dest, options=CloneOptions(reflink_mode="auto"))
    assert (dest / "hello.txt").read_text(encoding="utf-8") == "hello-cow"
    if sys.platform == "darwin":
        assert outcome.used_cow is True

    # Mutating clone does not affect source
    (dest / "hello.txt").write_text("mutated", encoding="utf-8")
    assert (src / "hello.txt").read_text(encoding="utf-8") == "hello-cow"

    # clone_file
    cloned_file = tmp_path / "single.txt"
    await CowFs.clone_file(src / "hello.txt", cloned_file)
    assert cloned_file.read_text(encoding="utf-8") == "hello-cow"

    # make_tree_removable restores write permissions on read-only trees
    ro_tree = tmp_path / "ro_tree"
    (ro_tree / "nested").mkdir(parents=True)
    ro_file = ro_tree / "nested" / "locked.txt"
    ro_file.write_text("readonly", encoding="utf-8")
    if os.name != "nt":
        os.chmod(ro_file, stat.S_IRUSR)
        os.chmod(ro_tree / "nested", stat.S_IRUSR | stat.S_IXUSR)
        os.chmod(ro_tree, stat.S_IRUSR | stat.S_IXUSR)
    await CowFs.make_tree_removable(ro_tree)
    shutil.rmtree(ro_tree)
    assert not ro_tree.exists()

    # hash_lockfiles + deterministic cache seed key regardless of dict order
    hashes = await CowFs.hash_lockfiles(src, ["sub/Cargo.lock", "package-lock.json"])
    assert set(hashes.keys()) == {"sub/Cargo.lock", "package-lock.json"}
    assert all(len(v) == 64 for v in hashes.values())

    k1 = CowFs.compute_cache_seed_key(
        "rustc-1.88",
        {"a": "111", "b": "222"},
        "release",
    )
    k2 = CowFs.compute_cache_seed_key(
        "rustc-1.88",
        {"b": "222", "a": "111"},
        "release",
    )
    assert k1 == k2
    assert len(k1) == 64


@pytest.mark.asyncio
async def test_seed_cache_promote_apply_and_sanitization(tmp_path: Path) -> None:
    cache = SeedCache(tmp_path / "seeds", locks_dir=tmp_path / "locks")
    assert cache.root_dir == tmp_path / "seeds"
    assert cache.locks_dir == tmp_path / "locks"

    good_src = tmp_path / "good_seed"
    (good_src / "deps").mkdir(parents=True)
    (good_src / "deps" / "artifact.bin").write_bytes(b"\x00\x01\x02artifact")

    assert await cache.has_seed("rust", "key-01") is False
    promoted = await cache.promote_seed("rust", "key-01", good_src)
    assert promoted is True
    assert await cache.has_seed("rust", "key-01") is True

    hydrated = tmp_path / "hydrated"
    hydrated.mkdir()
    (hydrated / "keep.txt").write_text("preserve-me", encoding="utf-8")
    applied = await cache.apply_seed("rust", "key-01", hydrated)
    assert applied is True
    assert (hydrated / "deps" / "artifact.bin").read_bytes() == b"\x00\x01\x02artifact"
    assert (hydrated / "keep.txt").read_text(encoding="utf-8") == "preserve-me"

    # Reject `.GIT` (case-insensitive) entries in seed tree
    bad_git = tmp_path / "bad_git_seed"
    (bad_git / ".GIT").mkdir(parents=True)
    (bad_git / ".GIT" / "HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")
    assert await SeedCache.has_disallowed_seed_entries(bad_git) is True
    with pytest.raises(WorkspaceError) as git_exc:
        await SeedCache.sanitize_cloned_seed_tree(bad_git)
    assert git_exc.value.code == "WORKSPACE_SEED_UNSAFE"

    # Reject escaping symlinks in seed tree (Unix)
    if os.name != "nt":
        bad_sym = tmp_path / "bad_sym_seed"
        bad_sym.mkdir()
        outside_target = tmp_path / "outside_secret.txt"
        outside_target.write_text("secret", encoding="utf-8")
        os.symlink(outside_target, bad_sym / "escape_link")
        assert await SeedCache.has_disallowed_seed_entries(bad_sym) is True
        with pytest.raises(WorkspaceError) as sym_exc:
            await cache.promote_seed("rust", "bad-sym", bad_sym)
        assert sym_exc.value.code == "WORKSPACE_SEED_UNSAFE"


@pytest.mark.asyncio
async def test_git_workspace_detached_branch_commit_prune_and_async_with(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    head_sha = _init_repo(repo)
    state_dir = tmp_path / "state"
    build_seeds = tmp_path / "build_seeds"

    # Pre-seed a build cache entry to test seed hydration + env injection
    seed_cache = SeedCache(build_seeds, locks_dir=state_dir / "locks")
    seed_src = tmp_path / "seed_src"
    seed_src.mkdir()
    (seed_src / "cached.dat").write_text("warm", encoding="utf-8")
    await seed_cache.promote_seed("py", "seed-key", seed_src)

    ws = GitWorkspace(
        repo,
        state_dir,
        run_id="run-py-1",
        build_seed_cache_root=build_seeds,
        default_author=CommitAuthor(name="CADRE Bot", email="bot@cadre.dev"),
    )

    # 1. Detached checkout with `async with` + seed hydration
    async with await ws.checkout(
        Detached(
            commit=head_sha,
            seed=SeedSpec(namespace="py", key="seed-key", env_var="CADRE_BUILD_CACHE"),
        )
    ) as lease:
        assert lease.base_commit == head_sha
        assert isinstance(lease.mode, Detached)
        assert (lease.path / "README.md").is_file()
        assert lease.cache_dir is not None
        assert (lease.cache_dir / "cached.dat").read_text(encoding="utf-8") == "warm"
        assert lease.env.get("CADRE_BUILD_CACHE") == str(lease.cache_dir)
        await lease.validate()
        detached_path = lease.path

    assert lease.is_released is True
    assert not detached_path.exists()

    # 2. Branch checkout + commit_changes + persist + resume
    branch_lease = await ws.checkout(Branch(name="feat/python-sdk", base_ref=head_sha))
    assert isinstance(branch_lease.mode, Branch)
    (branch_lease.path / "feature.py").write_text("VALUE = 42\n", encoding="utf-8")
    (branch_lease.path / "ignored.tmp").write_text("skip-me\n", encoding="utf-8")

    commit_sha = await branch_lease.commit_changes(
        "feat: add python feature",
        exclude_paths=["ignored.tmp"],
    )
    assert commit_sha is not None and len(commit_sha) == 40
    # Verify ignored.tmp was excluded from the commit
    committed_files = _git(branch_lease.path, "show", "--name-only", "--pretty=format:", commit_sha)
    assert "feature.py" in committed_files.splitlines()
    assert "ignored.tmp" not in committed_files.splitlines()

    persisted_path = branch_lease.persist()
    assert persisted_path.exists()
    assert branch_lease.is_released is True

    # Resume existing branch worktree
    resumed = await ws.checkout(Branch(name="feat/python-sdk", resume=True))
    assert (resumed.path / "feature.py").read_text(encoding="utf-8") == "VALUE = 42\n"
    await resumed.release()

    # 3. Prune orphans removes stray directories while preserving active leases
    active_lease = await ws.checkout(Detached(commit=head_sha))
    orphan_dir = ws.worktrees_root / "orphan-stale-dir"
    orphan_dir.mkdir(parents=True, exist_ok=True)
    (orphan_dir / "junk.txt").write_text("old", encoding="utf-8")

    pruned = await ws.prune_orphans()
    assert any(p.name == "orphan-stale-dir" for p in pruned)
    assert not orphan_dir.exists()
    assert active_lease.path.exists()
    await active_lease.release()

    await ws.dispose(remove_seeds=True)


@pytest.mark.asyncio
async def test_isolated_commit_detects_git_tampering(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    head_sha = _init_repo(repo)
    ws = GitWorkspace(repo, tmp_path / "state", run_id="run-isolated")

    async with await ws.checkout(IsolatedCommit(commit=head_sha)) as lease:
        assert isinstance(lease.mode, IsolatedCommit)
        assert lease.base_commit == head_sha
        await lease.validate()

        # Tamper with `.git` pointer file to point back to the host repo's `.git`
        git_marker = lease.path / ".git"
        git_marker.write_text(f"gitdir: {repo / '.git'}\n", encoding="utf-8")

        with pytest.raises(WorkspaceError) as exc_info:
            await lease.validate()
        assert exc_info.value.code == "WORKSPACE_TAMPER_DETECTED"


@pytest.mark.asyncio
async def test_cowfs_and_seed_cache_bridge_asyncio_cancellation(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    src = tmp_path / "src"
    src.mkdir()
    (src / "a.txt").write_text("hello", encoding="utf-8")

    # 1. Pre-cancelled CancelToken aborts native operations with WORKSPACE_CANCELLED
    pre_tok = CancelToken()
    pre_tok.cancel("already cancelled")
    with pytest.raises(WorkspaceError) as cow_exc:
        await CowFs.clone_dir(src, tmp_path / "dest_cancelled", cancel_token=pre_tok)
    assert cow_exc.value.code == "WORKSPACE_CANCELLED"

    cache = SeedCache(tmp_path / "seeds", locks_dir=tmp_path / "locks")
    with pytest.raises(WorkspaceError) as seed_exc:
        await cache.promote_seed("ns", "k", src, cancel_token=pre_tok)
    assert seed_exc.value.code == "WORKSPACE_CANCELLED"

    # 2. Cancelling an asyncio.Task bridges CancelledError into the native PyCancelToken
    # for CowFs.clone_dir, CowFs.clone_file, SeedCache.promote_seed, and SeedCache.apply_seed
    seen_tokens: list[Any] = []
    entered = asyncio.Event()

    async def _blocking_to_thread(fn: Any, *args: Any, **kwargs: Any) -> Any:
        seen_tokens.append(args[-1])
        entered.set()
        await asyncio.Future()

    monkeypatch.setattr(asyncio, "to_thread", _blocking_to_thread)

    calls = [
        lambda tok: CowFs.clone_dir(src, tmp_path / "d1", cancel_token=tok),
        lambda tok: CowFs.clone_file(src / "a.txt", tmp_path / "f1", cancel_token=tok),
        lambda tok: cache.promote_seed("ns", "k1", src, cancel_token=tok),
        lambda tok: cache.apply_seed("ns", "k1", tmp_path / "h1", cancel_token=tok),
    ]

    for make_coro in calls:
        # With explicit CancelToken
        tok = CancelToken()
        entered.clear()
        task_obj = asyncio.create_task(make_coro(tok))
        await entered.wait()
        task_obj.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task_obj
        assert tok.is_cancelled is True
        assert seen_tokens[-1].is_cancelled is True

        # With default (None) CancelToken -> auto-created PyCancelToken is cancelled
        entered.clear()
        task_obj = asyncio.create_task(make_coro(None))
        await entered.wait()
        task_obj.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task_obj
        assert seen_tokens[-1] is not None
        assert seen_tokens[-1].is_cancelled is True
