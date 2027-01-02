import os
import platform
import sys
from pathlib import Path


def _target() -> str:
    machine = platform.machine().lower()
    if sys.platform == "linux" and machine == "x86_64":
        try:
            libc = os.confstr("CS_GNU_LIBC_VERSION") or ""
        except (AttributeError, ValueError, OSError):
            libc = ""
        if libc.startswith("glibc ") and tuple(map(int, libc[6:].split("."))) >= (2, 39):
            return "linux-x64-gnu"
        raise RuntimeError("Cadre requires glibc 2.39 or newer on Linux x64")
    if sys.platform == "darwin" and machine in ("arm64", "x86_64"):
        return "darwin-arm64" if machine == "arm64" else "darwin-x64"
    if sys.platform == "win32" and machine in ("amd64", "x86_64"):
        return "win32-x64"
    raise RuntimeError(f"Unsupported Cadre runtime platform: {sys.platform}-{machine}")


def resolve_runtime() -> str:
    target = _target()
    binary = Path(__file__).with_name("cadre-runtime.exe" if sys.platform == "win32" else "cadre-runtime")
    marker = binary.with_name("runtime-target")
    if not marker.is_file() or marker.read_text().strip() != target or not binary.is_file() or not os.access(binary, os.X_OK):
        raise RuntimeError(f"Install the Cadre wheel for {target} or pass an absolute runtime path")
    return str(binary)
