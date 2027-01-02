#!/usr/bin/python3 -I
"""The only ACP fixture. Run as /tool in a fresh confined work directory."""
import fcntl
import json
import os
import sys

mode = sys.argv[1]


def send(**message):
    data = json.dumps({"jsonrpc": "2.0", **message}) + "\n"
    if mode == "audit":
        with open("sent", "a") as out:
            out.write(data)
    sys.stdout.write(data)
    sys.stdout.flush()


def update(kind, **fields):
    send(method="session/update", params={"sessionId": "s", "update": {"sessionUpdate": kind, **fields}})


def record(line):
    if mode not in ("read-only", "implement", "repair", "bad-repair", "scan", "plan", "role"):
        with open("log", "a") as log:
            print(line, file=log)


record("launch")
for raw in sys.stdin:
    if mode == "audit":
        with open("received", "a") as incoming:
            incoming.write(raw)
    request = json.loads(raw)
    method = request.get("method")
    if method == "initialize":
        agy = mode in ("agy", "unknown-agy")
        send(id=request["id"], result={"protocolVersion": 99 if mode == "version" else 1,
             "agentInfo": {"name": "Antigravity ACP Server" if agy else "fixture",
                           "version": "1.6.7" if mode == "agy" else "unknown"},
             "agentCapabilities": {"loadSession": True, "cadreFinalMessage": not agy and mode != "unsupported"}})
    elif method == "session/new":
        record("new")
        assert request["params"]["cwd"] == "/work"
        send(id=request["id"], result={"sessionId": "s"})
    elif method == "session/prompt":
        record("prompt")
        if mode == "role":
            text = request["params"]["prompt"][0]["text"]
            update("agent_message_chunk", messageId="answer", content={"type": "text", "text": text})
            send(id=request["id"], result={"stopReason": "end_turn", "usage": {"totalTokens": 12}})
        elif mode in ("plan", "agy", "audit", "duplicate", "missing-result", "nullable", "oversize", "refusal",
                    "invalid", "bad-json", "max_tokens", "unidentified", "large-frame"):
            if mode == "audit":
                sys.stderr.buffer.write(bytes(range(256)) * 2048)
                sys.stderr.flush()
                send(id=100, method="session/request_permission", params={
                    "sessionId": "s", "toolCall": {"kind": "read"}, "options": []})
                with open("received", "a") as incoming:
                    incoming.write(sys.stdin.readline())
            update("agent_message_chunk", messageId="early", content={"type": "text", "text": '{"edit":"wrong"}'})
            update("tool_call", toolCallId="t", title='{"edit":"wrong"}')
            update("tool_call_update", toolCallId="t", status="completed", rawOutput={"edit": "wrong"})
            if mode == "agy":
                for count in [6, 12]:
                    update("usage_update", used=4096, _meta={"antigravity": {"turnUsage": {"totalTokens": count}}})
            else:
                update("token_usage", usage={"inputTokens": 10, "outputTokens": 2, "totalTokens": 12})
            value = {"nullable": "null", "bad-json": '{"edit":', "invalid": '{"edit":3}',
                     "missing-result": ""}.get(mode, json.dumps({"edit": "implement", "details": "x" * 100000}))
            size = len(value) if mode == "large-frame" else 4096
            for start in range(0, len(value), size):
                update("agent_message_chunk", messageId=None if mode == "unidentified" else "answer",
                       content={"type": "text", "text": value[start:start+size]})
            if mode == "duplicate":
                update("agent_message_chunk", messageId="second", content={"type": "text", "text": "null"})
            send(id=request["id"], result={"stopReason": mode if mode in ("refusal", "max_tokens") else "end_turn"})
        elif mode in ("implement", "repair", "bad-repair", "scan"):
            if mode in ("repair", "bad-repair"):
                from pathlib import Path
                for side in ("left", "right"):
                    assert Path(f"/evidence/{side}-1/stderr").read_bytes().endswith(side.encode())
            if mode != "scan":
                with open("value", "w") as output:
                    output.write({"implement": "broken", "repair": "fixed", "bad-repair": "still broken"}[mode])
            update("token_usage", usage={"inputTokens": 10, "outputTokens": 2, "totalTokens": 12})
            send(id=request["id"], result={"stopReason": "end_turn"})
        elif mode == "malformed":
            print("not json", flush=True)
        elif mode == "large-text":
            for _ in range(2048):
                update("agent_message_chunk", messageId="response", content={"type": "text", "text": "x" * 4096})
            update("agent_message_chunk", messageId="response", content={"type": "text", "text": "!"})
            send(id=request["id"], result={"stopReason": "end_turn"})
        elif mode == "disk":
            update("token_usage", usage={"totalTokens": 12})
            while True:
                update("agent_message_chunk", content={"type": "text", "text": "x" * 4096})
        elif mode in ("limit", "long-limit", "brief-limit"):
            send(id=request["id"], error={"code": 429, "message": "private provider details",
                                         "data": {"retryAfterMs": {"long-limit": 60000, "limit": 1500, "brief-limit": 5}[mode]}})
        elif mode in ("active", "noise"):
            import time
            for _ in range(20):
                if mode == "active":
                    update("token_usage", usage={"totalTokens": 1})
                else:
                    print("still here", file=sys.stderr, flush=True)
                    send(method="session/update", params={"sessionId": "other", "update": {"sessionUpdate": "unused"}})
                time.sleep(0.04)
            send(id=request["id"], result={"stopReason": "end_turn"})
        elif mode == "metered":
            update("token_usage", usage={"totalTokens": 12})
            # Receipt of a reply proves Cadre parsed the preceding usage frame.
            send(id=100, method="session/request_permission", params={
                "sessionId": "s", "toolCall": {"kind": "read"}, "options": []})
            assert json.loads(input())["id"] == 100
            with open("ready", "w"):
                pass
        elif mode in ("cooperate", "ignore", "flood"):
            lock = open("alive", "w")
            fcntl.flock(lock, fcntl.LOCK_EX)
            reader, writer = os.pipe()
            child = os.fork()
            if not child:
                os.close(reader)
                os.setsid()
                sys.stderr.buffer.write(b"x" * 200000)
                sys.stderr.buffer.flush()
                os.write(writer, b"1")
                os.close(writer)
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
                for _ in range(64):
                    update("agent_message_chunk", content={"type": "text", "text": "x" * 4096})
            with open("ready", "w"):
                pass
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
                if mode == "read-only":
                    assert selected == ("allow_once" if kind == "read" else "reject_once")
                record(f"{kind}:{selected}")
                update("agent_message_chunk", content={"type": "text", "text": selected})
            send(id=request["id"], result={"stopReason": "end_turn"})
        else:
            update("agent_message_chunk", messageId="final", content={"type": "text", "text": "begin"})
            if mode == "deltas":
                for count in (100, 50):
                    update("token_usage", usage={"inputTokens": count, "totalTokens": count})
            elif mode == "totals":
                for count in (100, 150):
                    update("usage_update", used=9, size=4096, cost={"amount": 0.5, "currency": "USD"},
                           cumulativeUsage={"inputTokens": count, "totalTokens": count})
            update("agent_message_chunk", messageId="final", content={"type": "text", "text": "end"})
            result: dict[str, object] = {"stopReason": "end_turn"}
            if mode == "totals":
                result["usage"] = {"inputTokens": 150, "totalTokens": 150}
            send(id=request["id"], result=result)
    elif method == "session/cancel" and mode in ("cooperate", "metered"):
        record("cancel")
        send(id=3, result={"stopReason": "cancelled"})
        break
