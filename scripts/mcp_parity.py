"""Run the Python and Rust MCP servers against isolated loopback fixtures."""

import argparse
import asyncio
import base64
import json
import os
import socket
import statistics
import sys
import tempfile
import time
from contextlib import AsyncExitStack, asynccontextmanager
from pathlib import Path

import httpx
import uvicorn
from mcp import ClientSession, StdioServerParameters
from mcp.client.sse import sse_client
from mcp.client.stdio import stdio_client
from starlette.applications import Starlette
from starlette.responses import JSONResponse, Response, StreamingResponse
from starlette.routing import Route

ROOT = Path(__file__).resolve().parents[1]
VERSION = "2025-11-25"
AUDIO = b"synthetic test audio"
VOICE = {
    "voice_id": "tc_fixture",
    "voice_name": {"eng": "Fixture", "kor": "가상 음성"},
    "models": [{"version": "ssfm-v31", "emotions": ["normal", "happy"]}],
    "gender": "female",
    "age": "teenager",
    "use_cases": ["narration"],
    "voice_type": "original",
    "preview_url": None,
}
CUSTOM = {"voice_id": "uc_fixture", "name": "Sample", "model": "ssfm-v30", "status": "completed"}
SUGGESTION = {"voice_id": "tc_fixture", "voice_name": "Fixture", "score": 0.95}
SUBSCRIPTION = {
    "plan": "free",
    "credits": {"plan_credits": 1000, "used_credits": 15},
    "limits": {"concurrency_limit": 1},
}
ALIGNMENT = {
    "words": [{"text": "fixture", "start": 0, "end": 1}],
    "characters": [{"text": "f", "start": 0, "end": 0.15}],
    "trace": "mock",
}
RESULTS = [
    {
        "title": f"Synthesis fixture {i}",
        "url": f"http://127.0.0.1/example/{i}",
        "content": "Fixture for voice discovery and timestamped synthesis. " * 12,
    }
    for i in range(5)
]
ACCEPT = {"Accept": "application/json, text/event-stream", "MCP-Protocol-Version": VERSION}
KEY = "synthetic-key-via-header"
ATTRIBUTION = {"X-Typecast-Integration-Source": "api-docs", "X-Typecast-Generated-By": "codex"}


def reserve():
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.bind(("127.0.0.1", 0))
    return sock


@asynccontextmanager
async def upstream():
    records = []

    async def handle(request):
        path = request.url.path
        key = request.headers.get("x-api-key")
        body = None
        if request.method == "POST":
            if request.headers.get("content-type", "").startswith("multipart/"):
                async with request.form() as form:
                    body = {}
                    for name, value in form.items():
                        body[name] = value if isinstance(value, str) else {
                            "filename": value.filename,
                            "type": value.content_type,
                            "bytes": await value.read(),
                        }
            else:
                body = await request.json()
        records.append({
            "method": request.method,
            "path": request.scope["raw_path"].decode(),
            "query": dict(request.query_params),
            "key": key,
            "ua": request.headers.get("user-agent", ""),
            "peer_port": request.client.port,
            "body": body,
        })
        if path == "/docs/__mcp/search":
            return JSONResponse({"results": RESULTS[:int(request.query_params["limit"])]})
        if path == "/v3/voices":
            return JSONResponse([VOICE])
        if path == "/v3/voices/tc_redirect":
            return Response(status_code=307, headers={"Location": "/v3/voices/tc_unexpected"})
        if path.startswith("/v3/voices/"):
            return JSONResponse(VOICE)
        if path == "/v1/voices/recommendations":
            return JSONResponse([{"extra": "filtered", **SUGGESTION}])
        if path.endswith("/instant-clone"):
            return JSONResponse({"data": {**CUSTOM, "voice_id": None, "voiceId": "uc_fixture"}}, 201)
        if path.endswith("/professional-clone"):
            return JSONResponse({**CUSTOM, "status": "training"}, 202)
        if path == "/v1/custom-voices":
            return JSONResponse([CUSTOM])
        if path.startswith("/v1/custom-voices/"):
            return Response(status_code=204) if request.method == "DELETE" else JSONResponse(CUSTOM)
        if path.endswith("/with-timestamps"):
            return JSONResponse({"audio": base64.b64encode(AUDIO).decode(), **ALIGNMENT})
        if path.endswith("/stream"):
            async def chunks():
                yield AUDIO[:5]
                await asyncio.sleep(0)
                yield AUDIO[5:]
            return StreamingResponse(chunks(), media_type="audio/mpeg")
        if path == "/v1/text-to-speech":
            if body["text"] == "slow-transfer":
                async def slow():
                    yield AUDIO[:4]
                    await asyncio.sleep(2.6)
                    yield AUDIO[4:8]
                    await asyncio.sleep(2.6)
                    yield AUDIO[8:]
                return StreamingResponse(slow(), media_type="audio/wav")
            if body["text"] == "upstream-error":
                return Response(f"Fixture error for {key}", status_code=429)
            return Response(AUDIO, media_type="audio/wav")
        if path == "/v1/users/me/subscription":
            return JSONResponse(SUBSCRIPTION)
        return Response(status_code=404)

    app = Starlette(routes=[Route("/{path:path}", handle, methods=["GET", "POST", "DELETE"])])
    sock = reserve()
    port = sock.getsockname()[1]
    server = uvicorn.Server(uvicorn.Config(app, log_level="warning", access_log=False))
    task = asyncio.create_task(server.serve(sockets=[sock]))
    try:
        await wait_until(lambda: server.started)
        yield f"http://127.0.0.1:{port}", records
    finally:
        server.should_exit = True
        await asyncio.wait_for(task, 5)
        sock.close()


async def wait_until(predicate):
    for _ in range(500):
        if predicate():
            return
        await asyncio.sleep(0.01)
    raise AssertionError("Fixture did not start")


def local_env(upstream_url, output, remote, url=""):
    return {
        **{name: os.environ[name] for name in ("HOME", "PATH", "TMPDIR", "SYSTEMROOT") if name in os.environ},
        "TYPECAST_API_HOST": upstream_url,
        "DOCS_SERVICE_URL": upstream_url + "/docs",
        "TYPECAST_OUTPUT_DIR": str(output),
        "TYPECAST_API_KEY": "synthetic-local-env-key",
        "MCP_REMOTE_MODE": str(remote).lower(),
        "MCP_BIND_HOST": "127.0.0.1",
        "MCP_FILE_TTL_SECONDS": "60",
        **({"PUBLIC_FILE_URL": url + "/files", "PORT": url.rsplit(":", 1)[1]} if url else {}),
    }


def server_command(kind, binary, transport, port=None):
    if kind == "rust":
        return [str(binary), "--transport", transport]
    if transport == "stdio":
        return [sys.executable, "-m", "app", "--transport", transport]
    factory = "create_http_app" if transport == "streamable-http" else "app.sse_app"
    return [
        sys.executable, "-m", "uvicorn", f"app.server:{factory}", "--factory",
        "--host", "127.0.0.1", "--port", str(port), "--no-access-log",
    ]


@asynccontextmanager
async def running_server(kind, binary, path, upstream_url, transport="streamable-http"):
    path.mkdir()
    with reserve() as sock:
        port = sock.getsockname()[1]
    url = f"http://127.0.0.1:{port}"
    env = local_env(upstream_url, path / "audio", transport == "streamable-http", url)
    command = server_command(kind, binary, transport, port)
    with (path / "server.log").open("wb") as log:
        process = await asyncio.create_subprocess_exec(
            *command, env=env, cwd=ROOT, stdout=log, stderr=log,
        )
        try:
            async with httpx.AsyncClient(base_url=url, trust_env=False, timeout=15) as client:
                for _ in range(500):
                    if process.returncode is not None:
                        raise AssertionError(f"{kind} exited during startup. See {log.name}")
                    try:
                        if (await client.get("/health")).json() == {"status": "ok"}:
                            break
                    except httpx.ConnectError:
                        pass
                    await asyncio.sleep(0.01)
                else:
                    raise AssertionError(f"{kind} did not start. See {log.name}")
                yield client
        finally:
            if process.returncode is None:
                process.terminate()
                try:
                    await asyncio.wait_for(process.wait(), 5)
                except TimeoutError:
                    process.kill()
                    await process.wait()


class Rpc:
    def __init__(self, http):
        self.http = http
        self.sequence = 0

    async def request(self, method, params=None, headers=None):
        self.sequence += 1
        ident = self.sequence
        request = {"jsonrpc": "2.0", "id": ident, "method": method}
        if params is not None:
            request["params"] = params
        response = await self.http.post("/mcp", json=request, headers={**ACCEPT, **(headers or {})})
        response.raise_for_status()
        if response.headers["content-type"].startswith("text/event-stream"):
            messages = [json.loads(line[6:]) for line in response.text.splitlines() if line.startswith("data: ") and line[6:].strip()]
            message = next(msg for msg in messages if msg.get("id") == ident)
        else:
            message = response.json()
        assert message.get("id") == ident and "result" in message, message
        return message["result"]

    async def call(self, name, headers=None, /, **arguments):
        return await self.request("tools/call", {"name": name, "arguments": arguments}, headers)

    async def initialize(self):
        result = await self.request("initialize", {
            "protocolVersion": VERSION,
            "capabilities": {},
            "clientInfo": {"name": "parity-fixture", "version": "0.1"},
        })
        assert result["protocolVersion"] == VERSION
        assert result["instructions"] == (ROOT / "app/knowledge.md").read_text()
        assert result["serverInfo"]["name"] == "typecast-api-mcp-server"
        response = await self.http.post(
            "/mcp",
            json={"jsonrpc": "2.0", "method": "notifications/initialized"},
            headers=ACCEPT,
        )
        assert response.status_code == 202, response


def text_values(result):
    return [block["text"] for block in result["content"]]


def tool_result(result):
    assert not result.get("isError"), result
    if result.get("structuredContent") is not None:
        wrapped = result["structuredContent"]["result"]
        for block, expected in zip(text_values(result), wrapped if isinstance(wrapped, list) else [wrapped], strict=True):
            assert (block if isinstance(expected, str) else json.loads(block)) == expected
        return wrapped
    blocks = text_values(result)
    values = [json.loads(block) for block in blocks]
    return values[0] if len(values) == 1 else values


async def exercise_remote(rpc, output, records, kind):
    metadata = json.loads((ROOT / "app/mcp_tools.json").read_text())
    remote_tools = [tool for tool in metadata if tool["name"] != "play_audio"]
    auth = {"X-API-KEY": KEY}
    if kind == "rust":
        version = "2026-07-28"
        params = {"_meta": {
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientInfo": {"name": "parity-fixture", "version": "0.1"},
            "io.modelcontextprotocol/clientCapabilities": {},
        }}
        headers = {"MCP-Protocol-Version": version, "Mcp-Method": "server/discover"}
        discovery = await rpc.request("server/discover", params, headers)
        assert {VERSION, version} <= set(discovery["supportedVersions"])
        headers["Mcp-Method"] = "tools/list"
        assert (await rpc.request("tools/list", params, {**headers, **auth}))["tools"] == remote_tools
        assert (await rpc.request("tools/list", params, headers))["tools"] == metadata[:1]
        name = "search_documentation"
        call = {**params, "name": name, "arguments": {"query": "voice", "limit": 2}}
        result = await rpc.request("tools/call", call, {**headers, "Mcp-Method": "tools/call", "Mcp-Name": name})
        assert tool_result(result) == RESULTS[:2]
    await rpc.initialize()
    assert (await rpc.request("tools/list"))["tools"] == metadata[:1]
    assert (await rpc.request("tools/list", headers=auth))["tools"] == remote_tools
    for method, expected in [("prompts/list", "prompts"), ("resources/list", "resources"),
                             ("resources/templates/list", "resourceTemplates")]:
        assert (await rpc.request(method))[expected] == []

    for name, headers, arguments, expect in [
        ("get_voices", None, {}, "Authentication required"),
        ("get_voices", {"Authorization": "Basic this-is-not-a-bearer-token"}, {}, "Authentication required"),
        ("get_voices", auth, {"gender": "invalid"}, "gender"),
        ("get_voice", auth, {"voice_id": "  "}, "voice_id is required"),
        ("play_audio", auth, {"file_path": "/unused.wav"}, "only when"),
        ("search_documentation", None, {"query": " ", "limit": 5}, "query must"),
        ("search_documentation", None, {"query": "test", "limit": 11}, "limit must"),
        ("search_documentation", {"X-Typecast-Integration-Source": "api-docs"}, {"query": "test"}, "must be set together"),
        ("search_documentation", {**ATTRIBUTION, "X-Typecast-Generated-By": "INVALID"}, {"query": "test"}, "lowercase ASCII"),
        ("recommend_voices", auth, {"query": "fixture", "count": 0}, "count must"),
        ("clone_voice", auth, {"name": "x", "audio_file_path": "/unused.wav"}, "not supported remotely"),
        ("clone_voice", auth, {"name": "x", "audio_base64": "@!"}, "valid base64"),
        ("clone_voice", auth, {"name": "x", "audio_base64": "YQ==", "audio_filename": "clip.ogg"}, ".wav or .mp3"),
        ("clone_voice", auth, {"name": "x", "model": "ssfm-v31"}, "Cloning requires"),
        ("delete_cloned_voice", auth, {"voice_id": "tc_fixture"}, "Only cloned"),
        ("text_to_speech", auth, {"voice_id": "tc_fixture", "text": "fixture", "volume": 99, "target_lufs": -20}, "mutually exclusive"),
        ("text_to_speech", auth, {"voice_id": "tc_fixture", "text": "fixture", "audio_format": "ogg"}, "audio_format"),
        ("text_to_speech_with_timestamps", auth, {"voice_id": "tc_fixture", "text": "fixture", "remove_silence_ms": 1001}, "1000"),
        ("text_to_speech_stream", auth, {"voice_id": "tc_fixture", "text": "fixture", "remove_silence_ms": 0.0}, "remove_silence_ms"),
    ]:
        error = await rpc.call(name, headers, **arguments)
        assert error["isError"] and expect.casefold() in " ".join(text_values(error)).casefold(), (kind, name, error)

    start = len(records)
    redirect = await rpc.call("get_voice", auth, voice_id="tc_redirect")
    assert redirect["isError"] and "307" in " ".join(text_values(redirect))
    assert len(records) == start + 1 and records[-1]["path"] == "/v3/voices/tc_redirect"
    start = len(records)
    assert tool_result(await rpc.call("search_documentation", {**auth, **ATTRIBUTION}, query="보이스 a/b?", limit=2)) == RESULTS[:2]
    assert tool_result(await rpc.call("get_voices", auth, model="ssfm-v31", gender="female", age="teenager", use_cases="audio book")) == VOICE
    assert tool_result(await rpc.call("get_voice", auth, voice_id="tc_fixture/part?")) == VOICE
    assert tool_result(await rpc.call("recommend_voices", auth, query="calm fixture", count=2)) == [SUGGESTION]
    audio = {"audio_base64": base64.b64encode(AUDIO).decode(), "audio_filename": "folder/fixture.WAV"}
    clone = tool_result(await rpc.call("clone_voice", auth, name="Fixture", **audio))
    assert clone == {
        **CUSTOM, "cloned_voice_id": "uc_fixture", "voice_name": "Sample",
        "file_size": len(AUDIO), "next_step_voice_id": "uc_fixture", "next_step_model": "ssfm-v30",
    }
    assert tool_result(await rpc.call("create_professional_voice", auth, name="Sample", language="KOR", **audio)) == {**CUSTOM, "status": "training"}
    assert tool_result(await rpc.call("get_custom_voices", auth)) == [CUSTOM]
    assert tool_result(await rpc.call("get_custom_voice", auth, voice_id="uc_fixture/part?")) == CUSTOM
    assert tool_result(await rpc.call("delete_cloned_voice", auth, voice_id="uc_fixture?")) == {
        "id": "uc_fixture?", "voice_id": "uc_fixture?", "success": True,
    }

    voice_id = "tc_fixture"
    standard = tool_result(await rpc.call(
        "text_to_speech", auth, voice_id=voice_id, text="fixture", model="ssfm-v21",
        emotion_preset="happy", volume=125, remove_silence_ms=0, seed=17,
    ))
    streamed = tool_result(await rpc.call(
        "text_to_speech_stream", auth, voice_id=voice_id, text="stream", model="ssfm-v31",
        emotion_type="smart", previous_text="before", audio_format="mp3", target_lufs=-20.5,
    ))
    timed = tool_result(await rpc.call(
        "text_to_speech_with_timestamps", auth, voice_id=voice_id, text="timed",
        granularity="both", language="kor", target_lufs=-21, remove_silence_ms=1000,
    ))
    assert {k: timed[k] for k in ("words", "characters", "raw")} == {
        "words": ALIGNMENT["words"], "characters": ALIGNMENT["characters"], "raw": ALIGNMENT,
    }
    assert tool_result(await rpc.call("get_my_subscription", auth)) == SUBSCRIPTION
    requests = records[start:].copy()
    assert requests[0]["key"] is None and requests[0]["query"] == {"q": "보이스 a/b?", "limit": "2"}
    assert requests[0]["ua"].endswith("(source=api-docs; generated_by=codex)")
    assert all(record["key"] == KEY for record in requests[1:]), requests
    assert requests[1]["query"] == {"model": "ssfm-v31", "gender": "female", "age": "teenager", "use_cases": "audio book"}
    assert requests[2]["path"] == "/v3/voices/tc_fixture%2Fpart%3F"
    assert requests[7]["path"] == "/v1/custom-voices/uc_fixture%2Fpart%3F"
    assert requests[8]["path"] == "/v1/custom-voices/uc_fixture%3F" and requests[8]["method"] == "DELETE"
    assert requests[4]["body"]["file"] == {"filename": "fixture.WAV", "type": "audio/wav", "bytes": AUDIO}
    assert requests[5]["body"]["language"] == "kor" and requests[5]["body"]["files"] == requests[4]["body"]["file"]
    assert requests[9]["body"]["prompt"] == {"emotion_preset": "happy", "emotion_intensity": 1.0}
    assert requests[9]["body"]["output"] == {
        "audio_pitch": 0, "audio_tempo": 1.0, "audio_format": "wav", "volume": 125, "remove_silence_ms": 0,
    }
    assert "seed" not in requests[9]["body"]
    assert requests[10]["body"]["prompt"] == {"emotion_type": "smart", "previous_text": "before"}
    assert requests[10]["body"]["output"] == {
        "audio_pitch": 0, "audio_tempo": 1.0, "audio_format": "mp3", "target_lufs": -20.5,
    }
    assert requests[11]["body"]["language"] == "kor" and requests[11]["body"]["granularity"] == "both"
    assert requests[11]["body"]["output"]["remove_silence_ms"] == 1000
    assert "volume" not in requests[11]["body"]["output"]

    for generated, content_type in ((standard, "audio/wav"), (streamed, "audio/mpeg"), (timed, "audio/wav")):
        url = generated["audio_url"]
        assert generated["expires_in_seconds"] == 60
        assert url.startswith(str(rpc.http.base_url).rstrip("/") + "/files/")
        response = await rpc.http.get(url)
        assert response.status_code == 200 and response.content == AUDIO
        assert response.headers["content-type"] == content_type
        assert response.headers["cache-control"] == "private, no-store"
        partial = await rpc.http.get(url, headers={"Range": "bytes=1-5"})
        assert partial.status_code == 206 and partial.content == AUDIO[1:6]
        head = await rpc.http.head(url)
        assert head.status_code == 200 and int(head.headers["content-length"]) == len(AUDIO)
    expired = output / "audio" / standard["audio_url"].rsplit("/", 1)[1]
    os.utime(expired, (time.time() - 120,) * 2)
    assert (await rpc.http.get(standard["audio_url"])).status_code == 404
    assert not expired.exists()
    assert (await rpc.http.get("/files/missing.wav")).status_code == 404
    assert (await rpc.http.get(f"/files/{'A' * 43}.wav")).status_code == 404
    if kind == "rust":
        await exercise_rust_remote_limits(rpc, output, records)

    keys = [f"synthetic-request-{i}" for i in range(8)]
    start = len(records)
    calls = [rpc.call("get_my_subscription", {"Authorization": f"bEaReR {key}"}) for key in keys]
    results = await asyncio.gather(*calls, rpc.call("get_my_subscription"))
    assert all(tool_result(value) == SUBSCRIPTION for value in results[:-1])
    assert results[-1]["isError"]
    assert sorted(record["key"] for record in records[start:]) == sorted(keys)
    error = await rpc.call("text_to_speech", auth, voice_id=voice_id, text="upstream-error")
    assert error["isError"] and "429" in " ".join(text_values(error))
    if kind == "rust":
        assert KEY not in " ".join(text_values(error))

    return [{key: value for key, value in record.items() if key not in ("ua", "peer_port")} for record in requests]


async def exercise_rust_remote_limits(rpc, output, records):
    # The Rust transport supports the advertised decoded upload limit.
    auth = {"X-API-KEY": KEY}
    # A valid stream of audio can take longer than five seconds in total.
    slow = tool_result(await rpc.call("text_to_speech", auth, voice_id="tc_fixture", text="slow-transfer"))
    assert (await rpc.http.get(slow["audio_url"])).content == AUDIO
    maximum = 25 * 1024 * 1024
    audio = base64.b64encode(b"f" * maximum).decode()
    before = len(records)
    result = await rpc.call("clone_voice", auth, name="Limit fixture", audio_base64=audio)
    assert tool_result(result)["file_size"] == maximum
    assert len(records) == before + 1 and len(records.pop()["body"]["file"]["bytes"]) == maximum
    overflow = base64.b64encode(b"f" * (maximum + 1)).decode()
    result = await rpc.call("clone_voice", auth, name="Limit fixture", audio_base64=overflow)
    assert result["isError"] and "25 MB" in " ".join(text_values(result))
    assert len(records) == before

    local = output / "audio" / "20261219-010203_tc_fixture_a_local_synthesis.wav"
    local.write_bytes(AUDIO)
    assert (await rpc.http.get("/files/" + local.name)).status_code == 404
    assert local.exists()
    if os.name == "posix":
        assert (output / "audio").stat().st_mode & 0o777 == 0o700
        absolute = output / "private-fixture.wav"
        absolute.write_bytes(b"private fixture")
        alias = output / "audio" / f"{'B' * 43}.wav"
        alias.symlink_to(absolute)
        assert (await rpc.http.get("/files/" + alias.name)).status_code == 404

    request = {"jsonrpc": "2.0", "method": "tools/list", "id": "origin-check"}
    origin = str(rpc.http.base_url).rstrip("/")
    assert (
        await rpc.http.post("/mcp", json=request, headers={**ACCEPT, "Origin": origin})
    ).status_code == 200
    assert (
        await rpc.http.post("/mcp", json=request, headers={**ACCEPT, "Origin": "http://localhost:1"})
    ).status_code == 403


async def exercise_cli(kind, binary, upstream_url):
    for transport, remote, expected in [
        ("streamable-http", False, "MCP_REMOTE_MODE=true is required"),
        ("sse", True, "SSE is not supported in remote mode"),
    ]:
        command = [str(binary)] if kind == "rust" else [sys.executable, "-m", "app"]
        process = await asyncio.create_subprocess_exec(
            *command, "--transport", transport,
            env=local_env(upstream_url, ROOT / "target" / "unused-fixture", remote),
            cwd=ROOT, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
        )
        try:
            stdout, stderr = await asyncio.wait_for(process.communicate(), 5)
            assert process.returncode != 0 and expected.encode() in stderr and stdout == b""
        finally:
            if process.returncode is None:
                process.kill()
                await process.wait()


async def exercise_stdio(kind, binary, path, upstream_url):
    path.mkdir()
    audio = path / "fixture.wav"
    audio.write_bytes(AUDIO)
    command = server_command(kind, binary, "stdio")
    env = local_env(upstream_url, path / "audio", False)
    params = StdioServerParameters(command=command[0], args=command[1:], env=env, cwd=ROOT)
    with (path / "stdio.log").open("w") as stderr:
        async with stdio_client(params, errlog=stderr) as streams, ClientSession(*streams) as session:
            result = await session.initialize()
            assert result.instructions == (ROOT / "app/knowledge.md").read_text()
            assert len((await session.list_tools()).tools) == 14
            value = await session.call_tool("text_to_speech", {"voice_id": "tc./fixture", "text": "stdio"})
            output = Path(tool_result(value.model_dump(by_alias=True)))
            assert output.parent == path / "audio" and output.read_bytes() == AUDIO
            clone = await session.call_tool("clone_voice", {"name": "Fixture", "audio_file_path": str(audio)})
            assert tool_result(clone.model_dump(by_alias=True))["file_size"] == len(AUDIO)
            playback = await session.call_tool("play_audio", {"file_path": str(path / "missing.wav")})
            assert not playback.isError and playback.content[0].text.startswith("Failed to play audio file:")


async def exercise_sse(kind, binary, path, upstream_url):
    async with running_server(kind, binary, path, upstream_url, "sse") as client:
        if kind == "rust":
            assert (await client.get("/health", headers={"Host": "untrusted.invalid"})).status_code == 421
        async with sse_client(str(client.base_url).rstrip("/") + "/sse") as streams, ClientSession(*streams) as session:
            await session.initialize()
            assert len((await session.list_tools()).tools) == 14
            result = await session.call_tool("get_my_subscription", {})
            assert tool_result(result.model_dump(by_alias=True)) == SUBSCRIPTION


def percentile(times, fraction):
    return sorted(times)[min(len(times) - 1, int(len(times) * fraction))]


async def benchmark(clients, records, runs, requests):
    """Measure warm request time from JSON-RPC send through result validation."""
    for label, workers in (("tools/list", 1), ("search_documentation", 1), ("search_documentation", 8)):
        samples = {kind: [] for kind in clients}
        for trial in range(runs):
            kinds = list(clients) if trial % 2 == 0 else list(reversed(clients))
            for kind in kinds:
                rpc = clients[kind]

                async def request():
                    if label == "tools/list":
                        result = await rpc.request(label)
                        assert [tool["name"] for tool in result["tools"]] == ["search_documentation"]
                    else:
                        result = await rpc.call(label, query="fixture search")
                        assert tool_result(result) == RESULTS

                await asyncio.gather(*(request() for _ in range(workers)))
                before = len(records)
                latencies = []

                async def worker(count):
                    for _ in range(count):
                        start = time.perf_counter()
                        await request()
                        latencies.append(time.perf_counter() - start)

                start = time.perf_counter()
                await asyncio.gather(*(worker(requests // workers + (i < requests % workers)) for i in range(workers)))
                elapsed = time.perf_counter() - start
                assert len(latencies) == requests
                assert len(records) - before == (requests if label == "search_documentation" else 0)
                samples[kind].append({
                    "p50_ms": round(statistics.median(latencies) * 1000, 3),
                    "p95_ms": round(percentile(latencies, 0.95) * 1000, 3),
                    "req_per_sec": round(requests / elapsed, 1),
                    "upstream_connections": len({record["peer_port"] for record in records[before:]}),
                })
        print(json.dumps({"tool": label, "workers": workers, "requests_per_trial": requests, "errors": 0, "trials": samples}))


async def main(args):
    args.work_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="fixture-", dir=args.work_dir) as directory:
        directory = Path(directory).resolve()
        async with upstream() as (url, records), AsyncExitStack() as stack:
            rpcs = {}
            observed = {}
            for kind in ("python", "rust"):
                path = directory / kind
                http = await stack.enter_async_context(running_server(kind, args.binary, path, url))
                rpcs[kind] = Rpc(http)
                observed[kind] = await exercise_remote(rpcs[kind], path, records, kind)
                await exercise_cli(kind, args.binary, url)
                await asyncio.wait_for(exercise_stdio(kind, args.binary, directory / f"{kind}-stdio", url), 15)
                await asyncio.wait_for(exercise_sse(kind, args.binary, directory / f"{kind}-sse", url), 15)
            assert observed["python"] == observed["rust"], observed
            print(
                "Parity passed for 14 tools and all three transports.",
                file=sys.stderr if args.benchmark else sys.stdout,
            )
            if args.benchmark:
                await benchmark(rpcs, records, args.runs, args.requests)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/typecast-api-mcp-server")
    parser.add_argument("--work-dir", type=Path, default=ROOT / "target/mcp-parity")
    parser.add_argument("--benchmark", action="store_true")
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--requests", type=int, default=200)
    options = parser.parse_args()
    if options.runs < 1 or options.requests < 1:
        parser.error("--runs and --requests must be positive")
    options.binary = options.binary.resolve()
    options.work_dir.mkdir(parents=True, exist_ok=True)
    tempfile.tempdir = str(options.work_dir.resolve())
    asyncio.run(main(options))
