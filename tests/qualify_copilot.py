"""Opt-in actual Copilot CLI ACP qualification, with a controlled loopback model."""
import asyncio
import json
import sys
import tempfile
from pathlib import Path

from cadre import ExecutionCancelled, Session


async def qualify(tool: Path, root: str, logs: str) -> None:
    requests: list[str] = []
    waiting = asyncio.Event()
    release = asyncio.Event()

    async def completion(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            headers = (await reader.readuntil(b"\r\n\r\n")).decode()
            length = next(int(line.split(":")[1]) for line in headers.splitlines()
                          if line.lower().startswith("content-length:"))
            assert length < 2_000_000
            body = json.loads(await reader.readexactly(length))
            requests.append(body["model"])
            if len(requests) > 4:
                waiting.set()
                await release.wait()
                return
            writer.write(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
            if len(requests) % 2 == 1:
                deltas = [{"role": "assistant", "content": '{"edit":"early"}'},
                          {"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                           "function": {"name": "view", "arguments": '{"path":"/work/info"}'}}]}]
                stop = "tool_calls"
            else:
                assert any(m["role"] == "tool" and "misleading" in str(m) for m in body["messages"])
                deltas = [{"role": "assistant", "content": '{"edit":'}, {"content": '"CADRE_OK"}'}]
                stop = "stop"
            for delta in [*deltas, {}]:
                finish = None if delta else stop
                chunk = {"id": "local", "model": body["model"], "object": "chat.completion.chunk",
                         "created": 1, "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
                writer.write(f"data: {json.dumps(chunk)}\n\n".encode())
                await writer.drain()
            writer.write(b'data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}\n\n')
            writer.write(b"data: [DONE]\n\n")
            await writer.drain()
        finally:
            writer.close()

    async with await asyncio.start_server(completion, "127.0.0.1", 0) as server:
        port = server.sockets[0].getsockname()[1]
        async with Session(str(Path("target/debug/cadre-runtime").resolve()), {
            "root": root, "tool": str(tool), "network": True,
            "transcriptDirectory": logs,
            "environment": {"COPILOT_OFFLINE": "true", "COPILOT_MODEL": "cadre-local",
                            "COPILOT_PROVIDER_BASE_URL": f"http://127.0.0.1:{port}/v1"},
        }) as session:
            version = await session.exec({"program": "/tool", "args": ["--version"], "network": False})
            assert version.report["status"] == "completed", (version.report, version.stderr[:160])
            print((version.stdout or version.stderr).decode().splitlines()[0])
            Path(root, "info").write_text('{"edit":"misleading"}')
            for recording in (None, "turn"):
                result = await session.agent({"program": "/tool", "args": ["--acp"]}, {
                    "prompt": "Read info, then return an edit in JSON.", "transcript": recording,
                    "output": {"mode": "json", "maxBytes": 1024, "schema": {
                        "type": "object", "required": ["edit"], "properties": {"edit": {"type": "string"}}}}})
                agent = result.report.get("agent")
                assert agent and agent.get("stopReason") == "end_turn", result.report
                assert result.output == {"edit": "CADRE_OK"}
                assert agent["usage"].get("inputTokens") == 20 and agent["usage"].get("outputTokens") == 4
                if recording:
                    assert agent.get("transcript") == {"id": recording, "complete": True}
                    assert Path(logs, "turn.transcript").is_file()
                else:
                    assert not agent.get("transcript") and not list(Path(logs).iterdir())
                print("recorded:", bool(recording), "output:", result.output, "usage:", agent["usage"])
            assert requests == ["cadre-local"] * 4
            pending = asyncio.create_task(session.agent({"program": "/tool", "args": ["--acp"]},
                                                        {"prompt": "Wait for the reply."}))
            await asyncio.wait_for(waiting.wait(), timeout=15)
            pending.cancel()
            try:
                await pending
            except ExecutionCancelled as error:
                assert error.execution.report["status"] == "cancelled"
                print("cancelled and reaped")
            else:
                raise AssertionError("cancellation lost")
            finally:
                release.set()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work, tempfile.TemporaryDirectory() as logs:
        asyncio.run(qualify(Path(sys.argv[1]).resolve(strict=True), work, logs))
