"""Native M0 probes; run from the repository root on the target OS."""

import errno
import os
from pathlib import Path
import platform
import signal
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

HERE = Path(__file__).resolve().parent

SEATBELT = """(version 1)
(deny default)
(allow process-exec process-fork sysctl-read file-read-metadata)
(allow file-read* (literal "/") (literal (param "INPUT")))
(allow file-read* file-map-executable
    (subpath "/System") (subpath "/usr/lib") (literal (param "EXE")))
(allow file-read* file-write* (subpath (param "OUT")))
(deny network*)
(allow system-socket (socket-domain AF_UNIX))
(allow network-outbound (remote unix-socket (literal (param "ORACLE"))))
"""


def macos(root: Path) -> None:
    exe = root / "probe"
    subprocess.run(["cc", "-Wall", "-Wextra", "-Werror", HERE / "macos.c", "-o", exe], check=True)
    print(f"Launcher uid: {os.geteuid()}", flush=True)
    subprocess.run(["codesign", "--display", "--verbose=2", exe], check=False)
    oracle = root / "oracle"
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(oracle))
        listener.listen()
        listener.settimeout(8)
        child = subprocess.Popen(
            ["/usr/bin/sandbox-exec", "-D", f"EXE={exe}", "-D", f"INPUT={root / 'input'}",
             "-D", f"OUT={root / 'out'}", "-D", f"ORACLE={oracle}", "-p", SEATBELT, exe, oracle],
            start_new_session=True, cwd=root, env={},
        )
        pids: set[int] = set()
        try:
            for _ in range(2):
                peer, _ = listener.accept()
                with peer, peer.makefile("rb") as response:
                    peer.settimeout(3)
                    peer.sendall(b"Q")
                    answer, pid = response.readline(32).split()
                    if answer != b"A":
                        raise RuntimeError("incorrect local service reply")
                    pids.add(int(pid))
            if len(pids) != 2 or child.pid not in pids or any(os.getpgid(p) != child.pid for p in pids):
                raise RuntimeError(f"expected two live processes in group {child.pid}, got {pids}")
            print(f"Seatbelt: both processes {pids} reached the Unix socket and observed write denial")
        finally:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            status = child.wait(timeout=5)
        if status != -signal.SIGKILL:
            raise RuntimeError(f"unexpected Seatbelt child status {status}")
        wait_for_group_exit(child.pid)


def wait_for_group_exit(pgid: int) -> None:
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        try:
            os.killpg(pgid, 0)
        except ProcessLookupError:
            return
        except PermissionError as error:
            # Darwin can find a group but skip all its exiting members.
            if error.errno != errno.EPERM:
                raise
        time.sleep(0.05)
    raise RuntimeError(f"process group {pgid} survived teardown")


def windows(root: Path) -> None:
    subprocess.run(["cl", "/nologo", "/W4", "/EHsc", "/MT", HERE / "windows.cpp",
                    "/Fe:probe.exe", "userenv.lib", "advapi32.lib"], cwd=root, check=True)
    subprocess.run(["icacls", "out", "/setintegritylevel", "(OI)(CI)L"], cwd=root, check=True)
    subprocess.run([root / "probe.exe", "fixture"], cwd=root, check=True, timeout=60)


def main() -> None:
    print(platform.platform(), platform.machine(), flush=True)
    Path("target").mkdir(exist_ok=True)
    with TemporaryDirectory(prefix="m0-", dir="target") as folder:
        root = Path(folder).resolve()
        (root / "input").write_bytes(b"x")
        (root / "out").mkdir()
        if sys.platform == "darwin":
            macos(root)
        elif sys.platform == "win32":
            windows(root)
        else:
            raise SystemExit("native feasibility requires macOS or Windows")
        if (root / "input").read_bytes() != b"x":
            raise RuntimeError("read-only fixture changed")
        for role in ("child", "descendant"):
            if (root / "out" / role).read_bytes() != b"ok":
                raise RuntimeError(f"missing allowed write: {role}")
    print("Both allowed writes verified, input unchanged, child and descendant gone")


if __name__ == "__main__":
    main()
