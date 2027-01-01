"""Parity tests for `cadre.sandbox` including real OS confinement probes."""

from __future__ import annotations

import asyncio
import os
import sys
from pathlib import Path

import pytest

from cadre.errors import CadreError, SandboxError
from cadre.sandbox import (
    CancelToken,
    DockerResourceLimits,
    DockerSandboxDriver,
    DockerUlimit,
    FsPolicy,
    NetworkPolicy,
    ProcessGroup,
    Sandbox,
    ScratchFile,
    TimeoutPolicy,
    ToolchainPresets,
    resolve_helper_path,
)

REQUIRE_CONFINEMENT = os.environ.get("CADRE_REQUIRE_CONFINEMENT") == "1"
PYTHON_BIN = os.path.realpath(sys.executable)


def _python_read_roots() -> list[Path]:
    """Explicitly grant the Python runtime prefix(es) read-only inside confinement."""
    roots: list[Path] = []
    for raw in (sys.prefix, sys.base_prefix, os.path.dirname(PYTHON_BIN)):
        p = Path(raw).resolve()
        if p.exists() and p not in roots:
            roots.append(p)
    return roots


def _make_sandbox(
    tmp_path: Path,
    *,
    fs_policy: FsPolicy | None = None,
    mode: str = "auto",
    process_group: ProcessGroup | None = None,
) -> Sandbox:
    scratch = tmp_path / "scratch"
    scratch.mkdir(parents=True, exist_ok=True)
    return Sandbox(
        scratch,
        mode=mode,  # type: ignore[arg-type]
        fs_policy=fs_policy,
        extra_read_roots=_python_read_roots(),
        process_group=process_group,
    )


@pytest.mark.asyncio
async def test_verify_and_check_health_real_confinement(tmp_path: Path) -> None:
    sb = _make_sandbox(tmp_path)
    if REQUIRE_CONFINEMENT:
        assert sb.confined is True
        assert sb.mechanism in ("seatbelt", "bwrap", "appcontainer")

    result = await sb.verify()
    assert result.ok is True
    assert result.confined == sb.confined
    assert result.mechanism == sb.mechanism

    health = await sb.check_health()
    assert health.ok is True
    assert health.mechanism == sb.mechanism


@pytest.mark.asyncio
async def test_confinement_write_allowed_write_denied_and_git_protection(tmp_path: Path) -> None:
    work = tmp_path / "work"
    work.mkdir()
    # A `.git` worktree marker file inside `work` is automatically protected read-only by CADRE.
    git_marker = work / ".git"
    git_marker.write_text("gitdir: /tmp/fake-repo/.git/worktrees/wt1\n", encoding="utf-8")

    outside = tmp_path / "outside"
    outside.mkdir()

    sb = _make_sandbox(tmp_path, fs_policy=FsPolicy().read_only(outside))
    if not sb.confined:
        if REQUIRE_CONFINEMENT:
            pytest.fail("Expected active OS confinement under CADRE_REQUIRE_CONFINEMENT=1")
        pytest.skip("OS confinement driver unavailable")

    # 1. Write inside allowed workspace succeeds.
    allowed_file = work / "allowed.txt"
    res_ok = await sb.exec(
        sys.executable,
        args=["-c", f"open({str(allowed_file)!r}, 'w').write('ok')"],
        cwd=work,
        writable_roots=[work],
        network=NetworkPolicy.none(),
    )
    assert res_ok.exit_code == 0, res_ok.stderr
    assert allowed_file.read_text(encoding="utf-8") == "ok"

    # 2. Write outside writable_roots is denied by the OS kernel.
    denied_file = outside / "blocked.txt"
    res_denied = await sb.exec(
        sys.executable,
        args=["-c", f"open({str(denied_file)!r}, 'w').write('nope')"],
        cwd=work,
        writable_roots=[work],
        network=NetworkPolicy.none(),
    )
    assert res_denied.exit_code != 0
    assert not denied_file.exists()

    # 3. Overwriting `.git` worktree marker inside writable_roots is blocked by OS confinement.
    res_git = await sb.exec(
        sys.executable,
        args=["-c", f"open({str(git_marker)!r}, 'w').write('tampered')"],
        cwd=work,
        writable_roots=[work],
        network=NetworkPolicy.none(),
    )
    assert res_git.exit_code != 0
    assert "gitdir:" in git_marker.read_text(encoding="utf-8")

    # 4. Overlapping FsPolicy.deny_write with writable_roots fails fast with SANDBOX_POLICY_DENIED.
    protected = work / "secret_dir"
    protected.mkdir()
    sb_protected = sb.derive(fs_policy=FsPolicy().deny_write(protected, label="protected"))
    with pytest.raises(SandboxError) as exc_info:
        await sb_protected.exec(
            sys.executable,
            args=["-c", "print('never')"],
            cwd=work,
            writable_roots=[work],
            network=NetworkPolicy.none(),
        )
    assert exc_info.value.code == "SANDBOX_POLICY_DENIED"


@pytest.mark.asyncio
async def test_offline_network_blocked(tmp_path: Path) -> None:
    work = tmp_path / "work"
    work.mkdir()
    sb = _make_sandbox(tmp_path)
    if not sb.confined:
        if REQUIRE_CONFINEMENT:
            pytest.fail("Expected active OS confinement under CADRE_REQUIRE_CONFINEMENT=1")
        pytest.skip("OS confinement driver unavailable")

    script = (
        "import socket, sys\n"
        "s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\n"
        "s.settimeout(1.0)\n"
        "try:\n"
        "    s.connect(('1.1.1.1', 80))\n"
        "    sys.exit(0)\n"
        "except OSError:\n"
        "    sys.exit(42)\n"
    )
    res = await sb.exec(
        sys.executable,
        args=["-c", script],
        cwd=work,
        writable_roots=[work],
        network=NetworkPolicy.none(),
    )
    assert res.exit_code == 42


@pytest.mark.asyncio
async def test_sandbox_derive_is_immutable_and_supports_scratch_files(tmp_path: Path) -> None:
    work = tmp_path / "work"
    work.mkdir()
    extra = tmp_path / "extra_ro"
    extra.mkdir()
    secret_file = extra / "info.txt"
    secret_file.write_text("from-derived", encoding="utf-8")

    parent = _make_sandbox(tmp_path)
    child_sb = parent.derive(
        fs_policy=FsPolicy().read_only(extra),
        extra_read_roots=[extra],
    )
    assert child_sb.mechanism == parent.mechanism
    assert child_sb.confined == parent.confined

    res = await child_sb.exec(
        sys.executable,
        args=[
            "-c",
            (
                "import os, pathlib; "
                "p = pathlib.Path(os.environ['HOME']) / 'seeded.txt'; "
                f"print(p.read_text() + '|' + pathlib.Path({str(secret_file)!r}).read_text())"
            ),
        ],
        cwd=work,
        writable_roots=[work],
        scratch_files=[ScratchFile("seeded.txt", "hello-scratch")],
    )
    assert res.exit_code == 0, res.stderr
    assert res.stdout.strip() == "hello-scratch|from-derived"


@pytest.mark.asyncio
async def test_spawn_streaming_stdout_stderr_stdin_and_cancel(tmp_path: Path) -> None:
    work = tmp_path / "work"
    work.mkdir()
    sb = _make_sandbox(tmp_path)

    # Interactive stdin -> stdout & stderr streaming
    script = (
        "import sys\n"
        "for line in sys.stdin:\n"
        "    sys.stdout.write('OUT:' + line)\n"
        "    sys.stdout.flush()\n"
        "    sys.stderr.write('ERR:' + line)\n"
        "    sys.stderr.flush()\n"
    )
    async with await sb.spawn(
        sys.executable,
        args=["-u", "-c", script],
        cwd=work,
        writable_roots=[work],
    ) as child:
        assert child.pid is not None and child.pid > 1
        child.note_progress()

        async def _collect(stream: object) -> bytes:
            chunks: list[bytes] = []
            async for chunk in stream:  # type: ignore[attr-defined]
                chunks.append(chunk)
            return b"".join(chunks)

        out_task = asyncio.create_task(_collect(child.stdout))
        err_task = asyncio.create_task(_collect(child.stderr))

        await child.write_stdin(b"line1\n")
        await child.write_stdin("line2\n")
        await child.close_stdin()

        stdout_bytes, stderr_bytes, exec_res = await asyncio.gather(
            out_task, err_task, child.wait()
        )
        assert exec_res.exit_code == 0
        assert stdout_bytes == b"OUT:line1\nOUT:line2\n"
        assert stderr_bytes == b"ERR:line1\nERR:line2\n"

    # Cancellation via CancelToken & asyncio
    token = CancelToken()
    sleeper = await sb.spawn(
        sys.executable,
        args=["-c", "import time; time.sleep(30)"],
        cwd=work,
        writable_roots=[work],
        cancel_token=token,
    )
    await asyncio.sleep(0.05)
    token.cancel("stop-now")
    cancelled_res = await sleeper.wait()
    assert cancelled_res.cancelled is True
    assert cancelled_res.cancel_reason == "stop-now"

    # Direct asyncio task cancellation on exec() cancels the child cleanly
    exec_task = asyncio.create_task(
        sb.exec(
            sys.executable,
            args=["-c", "import time; time.sleep(30)"],
            cwd=work,
            writable_roots=[work],
            timeout=TimeoutPolicy(total_ms=30_000),
        )
    )
    await asyncio.sleep(0.1)
    exec_task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await exec_task


def test_process_group_validation_and_context_manager() -> None:
    with ProcessGroup() as pg:
        assert pg.tracked_count == 0
        for bad_pid in (0, 1, -5, os.getpid()):
            with pytest.raises(SandboxError) as exc_info:
                pg.track_pid(bad_pid)
            assert isinstance(exc_info.value, CadreError)
            assert exc_info.value.code == "SANDBOX_POLICY_DENIED"

        # Track and untrack an unused high PID (untracked before exit so nothing is killed)
        pg.track_pid(999_999)
        assert pg.tracked_count == 1
        assert pg.untrack_pid(999_999) is True
        assert pg.tracked_count == 0
        assert pg.untrack_pid(999_999) is False


def test_docker_driver_validation_and_presets_and_helper_path(tmp_path: Path) -> None:
    # Empty/whitespace image rejected with SANDBOX_POLICY_DENIED
    with pytest.raises(SandboxError) as exc_info:
        DockerSandboxDriver("   ")
    assert exc_info.value.code == "SANDBOX_POLICY_DENIED"

    driver = DockerSandboxDriver(
        "node:26-slim",
        docker_command="docker",
        resources=DockerResourceLimits(
            cpu_shares=512,
            memory_mb=1024,
            pids_limit=128,
            ulimits=(DockerUlimit(type="nofile", soft=1024, hard=2048),),
        ),
        extra_run_args=["--read-only"],
        probe_runtime="sh",
    )
    assert driver.image == "node:26-slim"
    driver.validate()

    # Toolchain presets combine cleanly
    combined = ToolchainPresets.combine(
        [
            ToolchainPresets.macos_sdk(),
            ToolchainPresets.rust_cargo_offline(),
            ToolchainPresets.node(),
        ]
    )
    assert combined.cargo_offline_registry is True
    assert "rust_cargo_offline" in combined.name

    # Bundled helper path resolves cleanly; nonexistent explicit path raises SANDBOX_HELPER_MISSING
    helper = resolve_helper_path()
    assert helper.is_file()

    with pytest.raises(SandboxError) as missing_exc:
        resolve_helper_path(tmp_path / "does-not-exist-helper")
    assert missing_exc.value.code == "SANDBOX_HELPER_MISSING"
