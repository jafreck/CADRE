"""Pipe ordering and exit handling without either SDK."""
import fcntl
import json
import subprocess
import tempfile
import time
from pathlib import Path


def check(root: Path, mode: str) -> dict:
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
            if mode == "runtime-death":
                child.kill()
            elif mode == "cancel":
                print(json.dumps({"kind": "request", "id": 3, "method": "runtime.stop",
                                  "params": {"requestId": 2}}), file=child.stdin, flush=True)
                assert json.loads(child.stdout.readline())["id"] == 3
                for frame in child.stdout:
                    reply = json.loads(frame)
                    if reply["kind"] == "ok":
                        assert reply["id"] == 2 and reply["result"]["execution"]["status"] == "cancelled"
                        break
                else:
                    raise AssertionError("missing process settlement")
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                child.stdin.close()
            else:
                child.stdin.close()
            assert child.wait(timeout=5) == (-9 if mode == "runtime-death" else 0)
            deadline = time.monotonic() + 3
            while True:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    if time.monotonic() > deadline:
                        raise AssertionError("descendant survived runtime loss")
            return {"mode": mode, "runtimePid": child.pid, "namespace": json.loads((root / "tree.json").read_text()),
                    "descendantLockReleased": True}


records = []
for scenario in ("cancel", "stdin-eof", "runtime-death"):
    with tempfile.TemporaryDirectory() as directory:
        records.append(check(Path(directory), scenario))
Path("target/process-tree.json").write_text(json.dumps(records, indent=2) + "\n")
