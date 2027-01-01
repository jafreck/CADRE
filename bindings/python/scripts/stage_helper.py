#!/usr/bin/env python3
"""Build and stage the native `cadre-helper` binary into `bindings/python/src/cadre/_bin/`.

Supports both local development (`python bindings/python/scripts/stage_helper.py`)
and CI wheel builds (with `--target <triple>` or `--helper <prebuilt-path>`).
"""

from __future__ import annotations

import argparse
import os
import shutil
import stat
import subprocess
import sys
from pathlib import Path


def helper_filename(target: str | None) -> str:
    if target is not None:
        return "cadre-helper.exe" if "windows" in target else "cadre-helper"
    return "cadre-helper.exe" if os.name == "nt" else "cadre-helper"


def stage_helper(
    *,
    repo_root: Path,
    dest_dir: Path,
    profile: str = "helper-release",
    target: str | None = None,
    prebuilt: Path | None = None,
    use_zigbuild: bool = False,
) -> Path:
    bin_name = helper_filename(target)

    if prebuilt is not None:
        src = prebuilt.resolve()
        if not src.is_file():
            raise FileNotFoundError(f"Prebuilt cadre-helper binary not found at: {src}")
    else:
        cargo_cmd = ["cargo", "zigbuild" if use_zigbuild else "build"]
        if profile == "dev":
            pass
        elif profile == "release":
            cargo_cmd.append("--release")
        else:
            cargo_cmd.extend(["--profile", profile])
        cargo_cmd.extend(["-p", "cadre-helper"])
        if target:
            cargo_cmd.extend(["--target", target])

        subprocess.run(cargo_cmd, cwd=repo_root, check=True)

        profile_dir = "debug" if profile == "dev" else profile
        if target:
            src = repo_root / "target" / target / profile_dir / bin_name
        else:
            src = repo_root / "target" / profile_dir / bin_name
        if not src.is_file():
            raise FileNotFoundError(f"Expected built cadre-helper at: {src}")

    dest_dir.mkdir(parents=True, exist_ok=True)
    # Remove any stale helper binaries for other platforms in _bin/ before staging.
    for stale in ("cadre-helper", "cadre-helper.exe"):
        stale_path = dest_dir / stale
        if stale_path.exists() and stale != bin_name:
            stale_path.unlink()

    dest = dest_dir / bin_name
    shutil.copy2(src, dest)
    if os.name != "nt" and not bin_name.endswith(".exe"):
        mode = dest.stat().st_mode
        dest.chmod(mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    size_kb = dest.stat().st_size / 1024.0
    print(f"Staged {dest} ({size_kb:.1f} KiB)")
    return dest


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Build and stage cadre-helper for Python bindings")
    parser.add_argument(
        "--profile",
        default="helper-release",
        help="Cargo profile used to build cadre-helper (default: helper-release)",
    )
    parser.add_argument(
        "--target",
        default=None,
        help="Optional Rust target triple (e.g. x86_64-unknown-linux-musl)",
    )
    parser.add_argument(
        "--helper",
        default=None,
        help="Optional path to an already-built cadre-helper binary to copy directly",
    )
    parser.add_argument(
        "--zigbuild",
        action="store_true",
        help="Use `cargo zigbuild` instead of `cargo build`",
    )
    args = parser.parse_args(argv)

    script_path = Path(__file__).resolve()
    python_binding_dir = script_path.parent.parent
    repo_root = python_binding_dir.parent.parent
    dest_dir = python_binding_dir / "src" / "cadre" / "_bin"

    stage_helper(
        repo_root=repo_root,
        dest_dir=dest_dir,
        profile=args.profile,
        target=args.target,
        prebuilt=Path(args.helper) if args.helper else None,
        use_zigbuild=args.zigbuild,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
