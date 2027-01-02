"""Exercise both SDKs against the shared peer or an explicit CLI and a loopback model."""
import argparse
import asyncio
import json
import os
import tempfile
from pathlib import Path

from cadre import Agent, ExecutionCancelled, Launch, Policy, Session
from tests.transcript import channels

ANSWER = {"edit": "CADRE_OK", "details": "x" * 70000}
FRAGMENTS = ['{"edit":', '"CADRE_OK","details":"', ANSWER["details"], '"}']


def copilot(body: dict, first: bool) -> list[dict]:
    assert body["model"] == "cadre-local"
    if first:
        deltas = [{"role": "assistant", "content": '{"edit":"early"}'},
                  {"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                                   "function": {"name": "view", "arguments": '{"path":"/work/info"}'}}]}]
    else:
        assert any(m["role"] == "tool" and "misleading" in str(m) for m in body["messages"])
        deltas = [{"content": text} for text in FRAGMENTS]
        deltas[0]["role"] = "assistant"
    stop = "tool_calls" if first else "stop"
    chunks = [{"id": "local", "model": body["model"], "object": "chat.completion.chunk", "created": 1,
               "choices": [{"index": 0, "delta": delta, "finish_reason": None if delta else stop}]}
              for delta in [*deltas, {}]]
    return [*chunks, {"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}}]


def gemini(body: dict, first: bool, title: bool) -> list[dict]:
    if title:
        parts = [[{"text": "Fixture"}]]
    elif first:
        parts = [[{"text": '{"edit":"early"}'}, {"functionCall": {"name": "read_file", "args": {"Path": "/work/info"}}}]]
    else:
        assert any("misleading" in str(p["functionResponse"]) for m in body["contents"]
                   for p in m["parts"] if "functionResponse" in p)
        parts = [[{"text": text}] for text in FRAGMENTS]
    return [{"candidates": [{"content": {"role": "model", "parts": part}, "index": 0,
                             **({"finishReason": "STOP"} if i == len(parts)-1 else {})}],
             "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 2, "totalTokenCount": 12}}
            for i, part in enumerate(parts)]


async def node(policy: Policy, launch: Launch, agent: Agent) -> dict:
    child = await asyncio.create_subprocess_exec("node", Path(__file__).with_name("qualify.ts"), stdin=asyncio.subprocess.PIPE,
                                                 stdout=asyncio.subprocess.PIPE)
    data = json.dumps({"policy": policy, "launch": launch, "agent": agent}).encode()
    stdout, _ = await child.communicate(data)
    assert child.returncode == 0
    return json.loads(stdout)


async def qualify(provider: str, tool: Path, root: Path, logs: Path) -> None:
    turns = 0
    waiting = asyncio.Event()
    release = asyncio.Event()

    async def completion(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        nonlocal turns
        try:
            headers = (await reader.readuntil(b"\r\n\r\n")).decode()
            length = next(int(line.split(":")[1]) for line in headers.splitlines()
                          if line.lower().startswith("content-length:"))
            assert 0 < length < 2_000_000
            body = json.loads(await reader.readexactly(length))
            path = headers.split()[1]
            # agy also asks a smaller model to title each conversation.
            title = provider == "agy" and "gemini-3.1-flash-lite:" in path
            if not title:
                turns += 1
                if turns > 9:
                    waiting.set()
                    await release.wait()
                    return
            first = turns % 2 == 1
            if provider == "agy":
                assert title or "gemini-4-neon:streamGenerateContent" in path, path
                chunks = gemini(body, first, title)
            else:
                chunks = copilot(body, first)
            writer.write(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
            for chunk in chunks:
                writer.write(f"data: {json.dumps(chunk)}\n\n".encode())
            if provider == "copilot":
                writer.write(b"data: [DONE]\n\n")
            await writer.drain()
        finally:
            writer.close()

    policy: Policy = {"root": str(root), "tool": str(tool), "transcriptDirectory": str(logs),
                      "network": provider != "fixture", "writable": provider != "copilot"}
    async with await asyncio.start_server(completion, "127.0.0.1", 0) as server:
        url = f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}"
        if provider == "agy":
            profile = root / "agy"
            profile.mkdir()
            (profile / "settings.json").write_text('{"modelProvider":"gemini"}')
            args = ["acp", "--stdio", "--disable-telemetry", "--gemini-dir", "/work", "--app-data-dir", "agy"]
            policy["environment"] = {"AGY_CLI_DISABLE_AUTO_UPDATE": "true", "GOOGLE_GEMINI_BASE_URL": url,
                                     "GEMINI_API_KEY": "local-test-only"}
        elif provider == "copilot":
            args = ["--acp"]
            policy["environment"] = {"COPILOT_OFFLINE": "true", "COPILOT_MODEL": "cadre-local",
                                     "COPILOT_PROVIDER_BASE_URL": url + "/v1"}
        else:
            args = ["audit"]
        launch: Launch = {"program": "/tool", "args": args}
        (root / "info").write_text('{"edit":"misleading"}')
        async with Session(runtime=os.environ.get("CADRE_RUNTIME"), policy=policy) as session:
            if provider != "fixture":
                version = await session.exec({"program": "/tool", "args": ["--version"], "network": False})
                assert version.report["status"] == "completed"
                print((version.stdout or version.stderr).decode().splitlines()[0])
            reference = None
            for host in ("python", "node"):
                for recording in (None, host):
                    if provider == "fixture":
                        for name in ("sent", "received"):
                            (root / name).unlink(missing_ok=True)
                    agent: Agent = {"prompt": "Read info, then return an edit in JSON.", "transcript": recording,
                                    "output": {"mode": "json", "maxBytes": 150000, "schema": {
                                        "type": "object", "required": ["edit", "details"],
                                        "properties": {"edit": {"type": "string"}, "details": {"type": "string"}}}}}
                    if host == "node":
                        value = await node(policy, launch, agent)
                        report, output = value["report"], value["output"]
                    else:
                        result = await session.agent(launch, agent)
                        report, output = result.report.get("agent"), result.output
                    assert report and report["launched"] and report.get("stopReason") == "end_turn"
                    expected = {"edit": "implement", "details": "x" * 100000} if provider == "fixture" else ANSWER
                    assert output == expected
                    copies = 1 if provider == "fixture" else 2
                    assert report["usage"] == {"inputTokens": 10 * copies, "outputTokens": 2 * copies,
                                               "totalTokens": 12 * copies, "cost": None}
                    log = report.pop("transcript", None)
                    if reference is None:
                        reference = report
                    assert report == reference
                    if recording:
                        assert log == {"id": host, "complete": True}
                        streams = channels(logs / f"{host}.transcript")
                        if provider == "fixture":
                            assert streams[1] == (root / "received").read_bytes()
                            assert streams[2] == (root / "sent").read_bytes()
                            assert streams[3] == bytes(range(256)) * 2048
                        else:
                            assert b"tool_call" in streams[2] and b"CADRE_OK" in streams[2]
                    else:
                        assert not log and not (logs / f"{host}.transcript").exists()
                print(host, expected["edit"], len(expected["details"]), report["usage"], "recorded = unrecorded")
            if provider == "fixture":
                assert (root / "log").read_text().count("launch\n") == 4
                return
            assert turns == 8
            pending = asyncio.create_task(session.agent(launch, {"prompt": "Wait for the reply.", "transcript": "stop"}))
            try:
                await asyncio.wait_for(waiting.wait(), timeout=15)
                pending.cancel()
                await pending
            except ExecutionCancelled as error:
                assert error.execution.report["status"] == "cancelled"
                assert b"session/cancel" in channels(logs / "stop.transcript")[1]
                outcome = error.execution.report.get("agent")
                assert outcome and not outcome["cleanupError"]
                if provider == "agy":
                    assert outcome["usage"].get("totalTokens") == 12, outcome
                print("cancelled and reaped", outcome["usage"])
            else:
                raise AssertionError("cancellation lost")
            finally:
                release.set()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("provider", choices=["fixture", "copilot", "agy"])
    parser.add_argument("executable", type=Path)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory() as work, tempfile.TemporaryDirectory() as logs:
        asyncio.run(qualify(options.provider, options.executable.resolve(strict=True), Path(work), Path(logs)))
