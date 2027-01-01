#!/usr/bin/env python3
"""Broken runtime for both SDKs: incompatible handshake or unexpected death."""
import json
import os
import sys


def reply(result: dict[str, object]) -> None:
    request = json.loads(input())
    closing = request["method"] == "runtime.close"
    if closing:
        result = {}
    print(json.dumps({"kind": "ok", "id": request["id"], "result": result}), flush=True)
    if closing:
        sys.exit(1)


reply({
    "protocolVersion": 2 if "CADRE_TEST_BAD_VERSION" in os.environ else 1,
    "maxFrameBytes": 65536,
    "capabilities": ["tasks"],
})
reply({"handleId": 1})
input()
sys.stderr.write("x" * 200000 + "peer stopped\n")
sys.exit(1)
