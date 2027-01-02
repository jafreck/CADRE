"""Pipe ordering and exit handling without either SDK."""
import base64
import errno
import fcntl
import json
import resource
import signal
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

from tests.transcript import channels


def request(child: subprocess.Popen[str], index: int, method: str, **params: object) -> None:
    assert child.stdin
    print(json.dumps({"kind": "request", "id": index, "method": method, "params": params}),
          file=child.stdin, flush=True)


def policy(root: Path, logs: Path) -> dict:
    return {"root": str(root), "writable": True, "tool": str(Path("tests/fixtures/acp_peer.py").resolve()),
            "transcriptDirectory": str(logs)}


def check(root: Path, logs: Path, mode: str) -> dict:
    with ExitStack() as files, subprocess.Popen(["target/debug/cadre-runtime", "serve"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE if mode == "stall" else None,
                          text=True) as child:
        assert child.stdin and child.stdout
        fcntl.fcntl(child.stdout, fcntl.F_SETPIPE_SZ, 4096)
        request(child, 1, "runtime.hello", protocolVersion=4, policy=policy(root, logs))
        request(child, 2, "agent.run", launch={"program": "/tool", "args": ["ignore"]},
                agent={"prompt": "test", "transcript": mode})
        assert json.loads(child.stdout.readline())["kind"] == "ok"
        deadline = time.monotonic() + 5
        while not (root / "ready").exists():
            assert time.monotonic() < deadline and child.poll() is None
            time.sleep(.005)
        with (root / "alive").open() as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                pass
            else:
                raise AssertionError("peer was not holding the lock")
            partial = logs / f"{mode}.partial"
            stalled = files.enter_context(partial.open("rb"))
            assert stalled.read(6) == b"CADRE\x01"
            if mode in ("pressure", "stall"):
                # Fill the OS pipe and exceed the old 256-frame queue without reading.
                for i in range(3, 603):
                    request(child, i, "runtime.cancel", handleId=99)
                if mode == "pressure":
                    request(child, 603, "runtime.stop", requestId=2)
                    deadline = time.monotonic() + 4
                    while True:
                        try:
                            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                            break
                        except BlockingIOError:
                            assert time.monotonic() < deadline
                            time.sleep(.005)
                    assert child.poll() is None
                    replies = [json.loads(child.stdout.readline()) for _ in range(602)]
                    assert [r["id"] for r in replies] == [*range(3, 604), 2]
                    assert replies[-1]["result"]["execution"]["status"] == "cancelled"
                    child.stdin.close()
                else:
                    assert child.wait(timeout=9) == 1
                    assert child.stderr and "stdout stalled" in child.stderr.read()
            elif mode == "runtime-death":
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
            assert child.wait(timeout=5) == {"runtime-death": -9, "stall": 1}.get(mode, 0)
            if mode == "runtime-death":
                assert partial.exists() and not (logs / f"{mode}.transcript").exists()
            else:
                traffic = channels(logs / f"{mode}.transcript")
                assert stalled.tell() == 6 and stalled.read() == (logs / f"{mode}.transcript").read_bytes()[6:]
                assert b"session/cancel" in traffic[1] and b"ready" in traffic[2]
                assert traffic[3] == b"x" * 200000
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


def overlapping_checks(root: Path, logs: Path) -> None:
    with subprocess.Popen(["target/debug/cadre-runtime", "serve"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as child:
        assert child.stdin and child.stdout

        stdout = child.stdout

        def read() -> dict:
            return json.loads(stdout.readline())

        request(child, 1, "runtime.hello", protocolVersion=4, policy=policy(root, logs), lanes={"default": 2})
        assert read()["kind"] == "ok"
        active = []
        for i in (2, 3):
            request(child, i, "graph.start", priority=0, tasks=[{"id": "verify", "dependencies": []}],
                    loops=[{"body": "verify", "repair": "repair", "maxIterations": 2}])
            handle = read()["result"]["handleId"]
            event = read()
            assert event["handleId"] == handle and event["event"]["callback"] == "verify"
            active.append((handle, event["event"]["invocation"]))
        for i, ((_, invocation), program) in enumerate(zip(active, ("true", "false")), 4):
            request(child, i, "sandbox.check", invocation=invocation, commands=[{"program": f"/usr/bin/{program}"}])
        outcomes = {r["id"]: r["result"]["verification"] for r in (read(), read())}
        assert outcomes[4]["failures"] == [] and outcomes[5]["failures"][0]["reason"] == "exit 1"
        request(child, 6, "sandbox.check", invocation=active[0][1], commands=[{"program": "/usr/bin/true"}])
        assert read()["error"]["code"] == "DUPLICATE_CHECK"
        for i, (handle, invocation) in enumerate(active, 7):
            request(child, i, "graph.respond", handleId=handle, invocation=invocation)
            assert read()["kind"] == "ok"
            event = read()
            assert event["handleId"] == handle
            if i == 7:
                assert event["event"]["outcome"]["status"] == "completed"
            else:
                assert event["event"]["callback"] == "repair"
                assert event["event"]["failures"] == outcomes[5]["failures"]
        child.stdin.close()
        assert child.wait(timeout=5) == 0


def scoped_bulk_before_finish(root: Path) -> None:
    with subprocess.Popen(["target/debug/cadre-runtime", "serve"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as child:
        assert child.stdin and child.stdout
        request(child, 1, "runtime.hello", protocolVersion=4, policy={"root": str(root), "writable": True})
        assert json.loads(child.stdout.readline())["kind"] == "ok"
        request(child, 2, "graph.start", priority=0, tasks=[{"id": "early", "dependencies": []}])
        handle = json.loads(child.stdout.readline())["result"]["handleId"]
        invocation = json.loads(child.stdout.readline())["event"]["invocation"]
        request(child, 3, "sandbox.exec", invocation=invocation, launch={
            "program": "/usr/bin/python3", "args": ["-I", "-c",
                "import signal,sys,pathlib;sys.stdout.buffer.write(b'x'*200000);sys.stdout.flush();"
                "pathlib.Path('ready').touch();signal.pause()"]})
        deadline = time.monotonic() + 5
        while not (root / "ready").exists():
            assert time.monotonic() < deadline
            time.sleep(.005)
        request(child, 4, "graph.respond", handleId=handle, invocation=invocation)
        assert json.loads(child.stdout.readline())["id"] == 4
        data = bytearray()
        while True:
            chunk = json.loads(child.stdout.readline())
            assert chunk["kind"] == "chunk" and chunk["offset"] == len(data)
            data.extend(base64.b64decode(chunk["base64"], validate=True))
            if len(data) == chunk["total"]:
                break
        reply = json.loads(data)
        assert reply["id"] == 3 and reply["result"]["execution"]["status"] == "cancelled"
        assert base64.b64decode(reply["result"]["stdout"]) == b"x" * 65536
        assert json.loads(child.stdout.readline())["event"]["outcome"]["status"] == "failed"
        child.stdin.close()
        assert child.wait(timeout=5) == 0


def service_group(root: Path) -> None:
    code = Path("tests/fixtures/oracle.py").read_text()

    def launch(mode: str) -> dict:
        return {"program": "/usr/bin/python3", "args": ["-I", "-c", code, mode]}

    with ExitStack() as files, subprocess.Popen(["target/debug/cadre-runtime", "serve"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as child:
        assert child.stdin and child.stdout
        stdout = child.stdout
        locks = [files.enter_context((root / name).open("w")) for name in ("service.lock", "client.lock")]
        request(child, 1, "runtime.hello", protocolVersion=4, policy={
            "root": str(root), "services": {"oracle": launch("serve")}})
        assert json.loads(stdout.readline())["kind"] == "ok"
        request(child, 2, "sandbox.exec", launch={**launch("hold"), "services": ["oracle"]})
        deadline = time.monotonic() + 8
        for lock in locks:
            while True:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    break
                fcntl.flock(lock, fcntl.LOCK_UN)
                assert time.monotonic() < deadline, "service group did not become ready"
                time.sleep(.005)
        request(child, 3, "graph.start", priority=0, tasks=[{"id": "verify", "dependencies": []}])
        assert json.loads(stdout.readline())["kind"] == "ok"
        invocation = json.loads(stdout.readline())["event"]["invocation"]
        commands = [{"program": "/usr/bin/true"}] * 3
        request(child, 4, "sandbox.check", invocation=invocation, commands=commands)
        # The three-slot group is pending, not rejected or partially launched.
        request(child, 5, "sandbox.check", invocation=invocation, commands=commands)
        duplicate = json.loads(stdout.readline())
        assert duplicate["id"] == 5 and duplicate["error"]["code"] == "DUPLICATE_CHECK"
        request(child, 6, "runtime.stop", requestId=2)
        assert json.loads(stdout.readline())["id"] == 6
        assert json.loads(stdout.readline())["result"]["execution"]["status"] == "cancelled"
        for lock in locks:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        checked = json.loads(stdout.readline())
        assert checked["id"] == 4 and not checked["result"]["verification"]["failures"]
        assert len(checked["result"]["verification"]["commands"]) == 3
        child.stdin.close()
        assert child.wait(timeout=5) == 0


def storage_limit() -> None:
    signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
    resource.setrlimit(resource.RLIMIT_FSIZE, (65536, 65536))


def recording(root: Path, logs: Path, disk_full: bool) -> None:
    with subprocess.Popen(["target/debug/cadre-runtime", "serve"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          text=True, preexec_fn=storage_limit if disk_full else None) as child:
        assert child.stdin and child.stdout
        with tempfile.TemporaryDirectory() as command_dir:
            commands = Path(command_dir)
            request(child, 1, "runtime.hello", protocolVersion=4,
                    policy={**policy(root, logs), "commandDirectory": str(commands)})
            assert json.loads(child.stdout.readline())["kind"] == "ok"
            request(child, 2, "graph.start", priority=0, tasks=[{"id": "check", "dependencies": []}])
            handle = json.loads(child.stdout.readline())["result"]["handleId"]
            invocation = json.loads(child.stdout.readline())["event"]["invocation"]
            if disk_full:
                request(child, 3, "sandbox.check", invocation=invocation, advisory=[0], commands=[{
                    "program": "/usr/bin/python3", "args": ["-I", "-c", "print('x' * 200000)"], "log": "build"}])
                report = json.loads(child.stdout.readline())["result"]["verification"]
                assert report["errorCode"] == "RECORDING_FAILED"
                assert report["commands"][0]["log"] == {"id": "build", "complete": False}
                assert report["commands"][0]["status"] == "failed"
                issue, = report["commands"][0]["settlementErrors"]
                assert issue["stage"] in ("recordStream", "finishRecording") and issue["osCode"] == errno.EFBIG, issue
                assert (commands / "build.partial").is_dir() and not (commands / "build.command").exists()
            else:
                (commands / "claimed.partial").mkdir()
                request(child, 3, "sandbox.check", invocation=invocation, advisory=[0, 1], commands=[
                    {"program": "/usr/bin/true", "log": "claimed"}, {"program": "/usr/bin/false", "log": "other"}])
                report = json.loads(child.stdout.readline())["result"]["verification"]
                assert report["errorCode"] == "EXECUTION_FAILED"
                assert [c["exitCode"] for c in report["commands"]] == [None, 1]
                assert report["commands"][1]["log"] == {"id": "other", "complete": True}
            request(child, 4, "graph.respond", handleId=handle, invocation=invocation)
            assert json.loads(child.stdout.readline())["kind"] == "ok"
            assert json.loads(child.stdout.readline())["event"]["outcome"]["status"] == "failed"
        mode = "disk" if disk_full else "audit"
        launch = {"program": "/tool", "args": [mode]}
        request(child, 5, "agent.run", launch=launch, agent={"prompt": "private", "transcript": mode})
        line = child.stdout.readline()
        assert "private" not in line
        execution = json.loads(line)["result"]["execution"]
        report = execution["agent"]
        assert report["launched"] and report["usage"]["totalTokens"] == 12
        assert report["transcript"] == {"id": mode, "complete": not disk_full}
        if disk_full:
            assert execution["status"] == "failed" and report["recordingError"]
            issue, = execution["settlementErrors"]
            assert issue["osCode"] == errno.EFBIG, issue
            assert (logs / "disk.partial").is_file() and not (logs / "disk.transcript").exists()
        else:
            assert "settlementErrors" not in execution
            data = channels(logs / "audit.transcript")
            assert data[1] == (root / "received").read_bytes()
            assert data[2] == (root / "sent").read_bytes()
            assert data[3] == bytes(range(256)) * 2048
        request(child, 6, "agent.run", launch=launch, agent={"prompt": "again", "transcript": mode})
        rejected = json.loads(child.stdout.readline())["result"]["execution"]["agent"]
        assert not rejected["launched"] and rejected["errorCode"] == "TRANSCRIPT_REJECTED"
        assert (root / "log").read_text().count("launch\n") == 1
        request(child, 7, "sandbox.exec", launch={"program": "/usr/bin/true"})
        assert json.loads(child.stdout.readline())["result"]["execution"]["status"] == "completed"
        request(child, 8, "agent.run", launch={"program": "/tool", "args": ["malformed"]},
                agent={"prompt": "test", "transcript": "broken"})
        failed = json.loads(child.stdout.readline())["result"]["execution"]["agent"]
        assert failed["errorCode"] == "MALFORMED" and failed["transcript"]["complete"]
        assert channels(logs / "broken.transcript")[2].endswith(b"not json\n")
        child.stdin.close()
        assert child.wait(timeout=5) == 0


records = []
with tempfile.TemporaryDirectory() as directory:
    scoped_bulk_before_finish(Path(directory))
with tempfile.TemporaryDirectory() as directory:
    service_group(Path(directory))
with tempfile.TemporaryDirectory() as directory, tempfile.TemporaryDirectory() as logs:
    overlapping_checks(Path(directory), Path(logs))
for scenario in ("cancel", "stdin-eof", "runtime-death", "pressure", "stall"):
    with tempfile.TemporaryDirectory() as directory, tempfile.TemporaryDirectory() as logs:
        records.append(check(Path(directory), Path(logs), scenario))
for full in (True, False):
    with tempfile.TemporaryDirectory() as directory, tempfile.TemporaryDirectory() as logs:
        recording(Path(directory), Path(logs), full)
Path("target/process-tree.json").write_text(json.dumps(records, indent=2) + "\n")
