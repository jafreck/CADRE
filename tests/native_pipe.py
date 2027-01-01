"""Pipe ordering and exit handling without either SDK."""
import fcntl
import json
import subprocess
import tempfile
import time
from pathlib import Path


def check(root: Path, kill: bool) -> None:
    with subprocess.Popen(["target/debug/cadre-runtime", "serve"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as child:
        assert child.stdin and child.stdout
        policy = {"root": str(root), "writable": True, "tool": str(Path("tests/acp_peer.py").resolve())}
        for i, (method, params) in enumerate([
            ("runtime.hello", {"protocolVersion": 1, "policy": policy}),
            ("agent.run", {"launch": {"program": "/tool", "args": ["ignore"]},
                           "agent": {"prompt": "test"}, "stream": True}),
        ], 1):
            print(json.dumps({"kind": "request", "id": i, "method": method, "params": params}),
                  file=child.stdin, flush=True)
        assert json.loads(child.stdout.readline())["kind"] == "ok"
        ready = json.loads(child.stdout.readline())
        assert ready["id"] == 2 and ready["seq"] == 1 and ready["data"]["update"]["text"] == "ready"
        with (root / "alive").open() as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                pass
            else:
                raise AssertionError("peer was not holding the lock")
            if kill:
                child.kill()
            else:
                child.stdin.close()
            assert child.wait(timeout=5) == (-9 if kill else 0)
            deadline = time.monotonic() + 3
            while True:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    if time.monotonic() > deadline:
                        raise AssertionError("descendant survived runtime loss")


for force in (False, True):
    with tempfile.TemporaryDirectory() as directory:
        check(Path(directory), force)
