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
        if not oversized:
            close = json.loads(input())
            print(json.dumps({"kind": "ok", "id": close["id"], "result": {}}))
        sys.exit(0)
    print(data, flush=True)
    if closing:
        sys.exit(1)


reply({
    "protocolVersion": 2 if "CADRE_TEST_BAD_VERSION" in os.environ else 1,
    "maxFrameBytes": 65536,
    "streamLimits": {"chunkBytes": 4096, "captureBytes": 16384, "logicalBytes": 131072,
                     "resultBytes": 16384, "snapshotBytes": 32768, "inFlightBytes": 65536},
    "capabilities": ["tasks"],
})
reply({"handleId": 1})
input()
sys.stderr.write("x" * 200000 + "peer stopped\n")
sys.exit(1)
