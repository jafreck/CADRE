#!/usr/bin/env python3
"""Protocol fixture for handshake, stream limits and unexpected death in both SDKs."""
import base64
import json
import os
import sys
import time


def ok(request: dict, **result: object) -> None:
    print(json.dumps({"kind": "ok", "id": request["id"], "result": result}), flush=True)


def close_after(last_id: int) -> None:
    closing = json.loads(input())
    assert closing["method"] == "runtime.close" and closing["id"] > last_id
    ok(closing)
    sys.exit(0)


def slow_reader(chunk: dict) -> int:
    # Keep the pipe blocked across multiple writes, then check the entire transfer.
    if "CADRE_TEST_STALL" in os.environ:
        time.sleep(30)
        sys.exit(1)
    time.sleep(.1)
    transfer, total = chunk["transfer"], chunk["total"]
    data = bytearray()
    while True:
        assert chunk["transfer"] == transfer and chunk["total"] == total and chunk["offset"] == len(data)
        part = base64.b64decode(chunk["base64"], validate=True)
        assert len(part) == min(4096, total - len(data))
        data.extend(part)
        if len(data) == total:
            break
        chunk = json.loads(input())
    request = json.loads(data)
    assert request["id"] == transfer and request["method"] == "graph.plan"
    assert request["params"]["tasks"][0]["id"] in ("λ" * 500000, "x" * 600000)
    ok(request, plan={"order": ["received"], "tails": {"received": 1}})
    return transfer


def cancel_checkout(request: dict) -> None:
    def event(seq: int, **event: object) -> None:
        print(json.dumps({"kind": "event", "handleId": 1, "seq": seq, "event": event}), flush=True)

    ok(request, handleId=1)
    event(1, type="invoke", task="acquire", callback="acquire", invocation=1, bindings={}, completion="native")
    checkout = json.loads(input())
    assert checkout["params"]["operation"]["action"] in ("checkout", "private")
    info = {"baseSha": "abc", "branch": "fix", "head": "abc", "clean": True, "leaseId": "allocated"}
    event(2, type="cancel", invocation=1)
    ok(checkout, workspace=info)
    release = json.loads(input())
    if release["method"] == "runtime.stop":
        assert release["params"]["requestId"] == checkout["id"]
        ok(release)
        release = json.loads(input())
    assert release["method"] == "workspace.apply"
    assert release["params"] == {"operation": {"action": "release"}, "leaseId": "allocated", "invocation": None}
    ok(release, workspace=info)
    response = json.loads(input())
    assert response["method"] == "graph.respond" and response["params"]["error"]
    ok(response)
    event(3, type="finish", outcome={"status": "cancelled"})
    close_after(response["id"])


def reply(result: dict[str, object]) -> None:
    request = json.loads(input())
    if request["kind"] == "chunk":
        first = slow_reader(request)
        second = slow_reader(json.loads(input()))
        assert second > first
        close_after(second)
    if request["method"] == "graph.start" and request["params"]["tasks"][0]["id"] == "acquire":
        cancel_checkout(request)
    if request["method"] == "workspace.apply" and request["params"]["operation"]["action"] == "commit":
        stop = json.loads(input())
        assert stop["method"] == "runtime.stop" and stop["params"]["requestId"] == request["id"]
        ok(stop)
        ok(request, workspace={"baseSha": "abc", "branch": "fix", "head": "def", "clean": True,
                               "leaseId": request["params"]["leaseId"]})
        close_after(stop["id"])
    closing = request["method"] == "runtime.close"
    oversized = False
    if closing:
        result = {}
    if request["method"] == "sandbox.exec":
        oversized = request["params"]["launch"]["program"] == "oversized"
        result = {"stdout": "YWJj", "stderr": "", "execution": {"status": "completed", "exitCode": 0, "stdoutTruncated": False,
                                "stderrTruncated": False, "effective": {"writable": False, "network": False,
                                                                     "timeoutMs": 5000, "directory": "."}}}
    data = json.dumps({"kind": "ok", "id": request["id"], "result": result})
    if request["method"] == "sandbox.exec":
        encoded = data.ljust(65537).encode()
        size = 4097 if oversized else 4096
        for offset in range(0, len(encoded), size):
            print(json.dumps({"kind": "chunk", "transfer": 1, "total": len(encoded), "offset": offset,
                              "base64": base64.b64encode(encoded[offset:offset+size]).decode()}), flush=True)
        close_after(request["id"])
    print(data, flush=True)
    if closing:
        sys.exit(1)


reply({
    "protocolVersion": 4 if "CADRE_TEST_BAD_VERSION" in os.environ else 5,
    "maxFrameBytes": 65536,
    "streamLimits": {"chunkBytes": 4096, "captureBytes": 16384, "logicalBytes": 2097152,
                     "defaultTimeoutMs": 30000, "maxTimeoutMs": 3600000,
                     "resultBytes": 16384, "inFlightBytes": 1500000,
                     "admissionMethods": ["graph.start", "graph.plan", "workspace.apply", "sandbox.check",
                                          "sandbox.exec", "sandbox.verify", "agent.run"],
                     "replyMethods": ["graph.respond", "graph.built", "graph.acknowledge"],
                     "maxGrants": 64, "admissionPending": 64, "maxPending": 512},
    "capabilities": ["tasks"] if "CADRE_TEST_NO_CONTROLS" in os.environ else ["tasks", "controlFlow"],
})
reply({"handleId": 1})
input()
sys.stderr.write("x" * 200000 + "peer stopped\n")
sys.exit(1)
