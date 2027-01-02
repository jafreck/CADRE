#!/usr/bin/python3 -I
"""The only ACP fixture. Run as /tool in a fresh confined work directory."""
import fcntl
import json
import os
import sys

mode = sys.argv[1]


def send(**message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


def update(kind, **fields):
    send(method="session/update", params={"sessionId": "s", "update": {"sessionUpdate": kind, **fields}})


def record(line):
    if mode not in ("read-only", "implement", "repair", "bad-repair", "scan"):
        with open("log", "a") as log:
            print(line, file=log)


record("launch")
for raw in sys.stdin:
    request = json.loads(raw)
    method = request.get("method")
    if method == "initialize":
        send(id=request["id"], result={"protocolVersion": 99 if mode == "version" else 1,
             "agentCapabilities": {"loadSession": True}})
    elif method == "session/new":
        record("new")
        assert request["params"]["cwd"] == "/work"
        send(id=request["id"], result={"sessionId": "s"})
    elif method == "session/prompt":
        record("prompt")
        if mode in ("implement", "repair", "bad-repair", "scan"):
            if mode != "scan":
                with open("value", "w") as output:
                    output.write({"implement": "broken", "repair": "fixed", "bad-repair": "still broken"}[mode])
            update("token_usage", usage={"inputTokens": 10, "outputTokens": 2, "totalTokens": 12})
            send(id=request["id"], result={"stopReason": "end_turn"})
        elif mode == "malformed":
            print("not json", flush=True)
        elif mode in ("limit", "long-limit"):
            send(id=request["id"], error={"code": 429, "message": "private provider details",
                                         "data": {"retryAfterMs": 60000 if mode == "long-limit" else 1500}})
        elif mode in ("cooperate", "ignore", "flood"):
            lock = open("alive", "w")
            fcntl.flock(lock, fcntl.LOCK_EX)
            reader, writer = os.pipe()
            child = os.fork()
            if not child:
                os.close(reader)
                os.setsid()
                os.write(writer, b"1")
                os.close(writer)
                os.write(sys.stderr.fileno(), b"x" * 200000)
                import signal
                signal.pause()
                os._exit(0)
            os.close(writer)
            assert os.read(reader, 1) == b"1"
            os.close(reader)
            with open("tree.json", "w") as tree:
                json.dump({"peerPid": os.getpid(), "detachedPid": child}, tree)
            update("agent_message_chunk", content={"type": "text", "text": "ready"})
            if mode == "flood":
                while True:
                    update("agent_message_chunk", content={"type": "text", "text": "x" * 4096})
        elif mode in ("permission", "read-only"):
            send(id="ext", method="unsupported", params={})
            assert json.loads(input())["error"]["code"] == -32601
            for kind in ("read", "edit", "execute"):
                send(id=kind, method="session/request_permission", params={
                    "sessionId": "s", "toolCall": {"toolCallId": kind, "kind": kind},
                    "options": [{"optionId": choice, "kind": choice, "name": choice}
                                for choice in ("allow_once", "reject_once")]})
                selected = json.loads(input())["result"]["outcome"]["optionId"]
                record(f"{kind}:{selected}")
                update("agent_message_chunk", content={"type": "text", "text": selected})
            send(id=request["id"], result={"stopReason": "end_turn"})
        else:
            update("agent_message_chunk", content={"type": "text", "text": "begin"})
            if mode == "deltas":
                for count in (100, 50):
                    update("token_usage", usage={"inputTokens": count, "totalTokens": count})
            elif mode == "totals":
                for count in (100, 150):
                    update("usage_update", used=9, size=4096, cost={"amount": 0.5, "currency": "USD"},
                           cumulativeUsage={"inputTokens": count, "totalTokens": count})
            update("agent_message_chunk", content={"type": "text", "text": "end"})
            result: dict[str, object] = {"stopReason": "end_turn"}
            if mode == "totals":
                result["usage"] = {"inputTokens": 150, "totalTokens": 150}
            send(id=request["id"], result=result)
    elif method == "session/cancel" and mode == "cooperate":
        record("cancel")
        send(id=3, result={"stopReason": "cancelled"})
        break
