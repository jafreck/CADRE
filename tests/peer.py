#!/usr/bin/env python3
"""Protocol fixture for handshake, stream limits and unexpected death in both SDKs."""
import base64
import json
import os
import sys


def reply(result: dict[str, object]) -> None:
    request = json.loads(input())
    closing = request["method"] == "runtime.close"
    oversized = False
    if closing:
        result = {}
    if request["method"] == "sandbox.exec":
        oversized = request["params"]["launch"]["program"] == "oversized"
        chunks = [b"x" * 4097] if oversized else [b"a", b"b", b"c"]
        for seq, chunk in enumerate(chunks, 1):
            print(json.dumps({"kind": "stream", "id": request["id"], "seq": seq,
                              "data": {"type": "stdout", "base64": base64.b64encode(chunk).decode()}}))
        result = {"execution": {"status": "completed", "exitCode": 0, "stdoutTruncated": False,
                                "stderrTruncated": False, "effective": {"writable": False, "network": False,
                                                                     "timeoutMs": 5000, "directory": "."}}}
    print(json.dumps({"kind": "ok", "id": request["id"], "result": result}), flush=True)
    if request["method"] == "sandbox.exec":
        if not oversized:
            close = json.loads(input())
            print(json.dumps({"kind": "ok", "id": close["id"], "result": {}}))
        sys.exit(0)
    if closing:
        sys.exit(1)


reply({
    "protocolVersion": 2 if "CADRE_TEST_BAD_VERSION" in os.environ else 1,
    "maxFrameBytes": 65536,
    "streamLimits": {"chunkBytes": 4096, "captureBytes": 16384, "maxUpdates": 8},
    "capabilities": ["tasks"],
})
reply({"handleId": 1})
input()
sys.stderr.write("x" * 200000 + "peer stopped\n")
sys.exit(1)
