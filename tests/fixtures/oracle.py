"""A private socket oracle and its client, run in separate offline sandboxes."""
import fcntl
import signal
import socket
import sys
from pathlib import Path

address = "/services/oracle/socket"
assert not any(row.split()[0] != "lo" for row in Path("/proc/net/route").read_text().splitlines()[1:])
mode = sys.argv[1]
if Path("service.lock").exists():
    lock = open("service.lock" if mode == "serve" else "client.lock", "rb")
    fcntl.flock(lock, fcntl.LOCK_EX)
with socket.socket(socket.AF_UNIX) as sock:
    if mode == "serve":
        sock.bind(address)
        sock.listen()
        print("READY", flush=True)
        while True:
            peer, _ = sock.accept()
            with peer:
                request = peer.recv(64)
                if request == b"fail":
                    sys.exit(9)
                if request:
                    peer.sendall(b"REFERENCE_END")
    else:
        sock.connect(address)
        sock.sendall(mode.encode())
        result = sock.recv(64)
        if mode in ("fail", "hold"):
            signal.pause()
        assert result == b"REFERENCE_END"
        print("x" * 70000 + result.decode())
        sys.exit(7)
