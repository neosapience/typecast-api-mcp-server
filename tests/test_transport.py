import json
import unittest
from unittest.mock import patch

import anyio
import httpx

from app.server import MCP_V2, create_http_app


class TransportTests(unittest.IsolatedAsyncioTestCase):
    async def test_protocol_negotiation_and_request_scoped_tools(self):
        with patch("app.server.REMOTE_MODE", True):
            app = create_http_app()
            async with app.asgi_app.router.lifespan_context(app.asgi_app), httpx.AsyncClient(
                transport=httpx.ASGITransport(app=app), base_url="http://localhost"
            ) as client:
                async def rpc(method, params=None, *, auth=False, modern=False, header=None, expected=200):
                    headers = {"Accept": "application/json, text/event-stream"}
                    params = dict(params or {})
                    if auth:
                        headers["X-API-KEY"] = "fixture"
                    if modern:
                        headers["MCP-Protocol-Version"] = "2026-07-28"
                        headers["Mcp-Method"] = header or method
                        if "name" in params:
                            headers["Mcp-Name"] = params["name"]
                        params["_meta"] = {
                            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                            "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
                            "io.modelcontextprotocol/clientCapabilities": {},
                        }
                    elif method != "initialize":
                        headers["MCP-Protocol-Version"] = "2025-11-25"
                    response = await client.post("/mcp", headers=headers, json={
                        "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
                    })
                    self.assertEqual(response.status_code, expected)
                    if response.headers["content-type"].startswith("text/event-stream"):
                        return json.loads(next(line[5:] for line in response.text.splitlines() if line.startswith("data:")))
                    return response.json()

                legacy = await rpc("initialize", {
                    "protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"},
                })
                self.assertEqual(legacy["result"]["protocolVersion"], "2025-11-25")
                if MCP_V2:
                    discovery = await rpc("server/discover", modern=True)
                    self.assertIn("2026-07-28", discovery["result"]["supportedVersions"])
                    mismatch = await rpc("tools/list", modern=True, header="tools/call", expected=400)
                    self.assertEqual(mismatch["error"]["code"], -32020)
                for modern in ([False, True] if MCP_V2 else [False]):
                    authenticated = await rpc("tools/list", modern=modern, auth=True)
                    names = {tool["name"] for tool in authenticated["result"]["tools"]}
                    self.assertIn("get_voices", names)
                    self.assertNotIn("play_audio", names)
                    public = await rpc("tools/list", modern=modern)
                    self.assertEqual([tool["name"] for tool in public["result"]["tools"]], ["search_documentation"])
                    denied = await rpc("tools/call", {"name": "get_voices", "arguments": {}}, modern=modern)
                    self.assertTrue(denied["result"]["isError"])
                    self.assertIn("Authentication required", denied["result"]["content"][0]["text"])
                    voices = {"name": "get_voices", "arguments": {}}
                    voice = {"voice_id": "tc_fixture", "voice_name": {"eng": "Test", "kor": "테스트"},
                             "models": [], "voice_type": "original"}
                    with patch.object(httpx.AsyncClient, "get", return_value=httpx.Response(200, json=[voice])) as get:
                        found = await rpc("tools/call", voices, auth=True, modern=modern)
                    self.assertEqual(get.await_args.kwargs["headers"]["X-API-KEY"], "fixture")
                    self.assertFalse(found["result"].get("isError"))
                    self.assertIn("tc_fixture", json.dumps(found["result"]["content"]))
                    with patch.object(httpx.AsyncClient, "get", return_value=httpx.Response(503, text="upstream-marker")):
                        error = await rpc("tools/call", {"name": "get_my_subscription", "arguments": {}}, auth=True, modern=modern)
                    self.assertTrue(error["result"]["isError"])
                    self.assertIn("503", error["result"]["content"][0]["text"])
                    self.assertNotIn("upstream-marker", str(error))
                    if MCP_V2:
                        with self.assertLogs(level="INFO") as logs, patch.object(
                            httpx.AsyncClient, "get", return_value=httpx.Response(200, json=[{"voice_id": "sensitive-marker"}])
                        ):
                            failure = await rpc("tools/call", voices, auth=True, modern=modern)
                        self.assertTrue(failure["result"]["isError"])
                        self.assertNotIn("sensitive-marker", str(logs.output) + str(failure))

    @unittest.skipUnless(MCP_V2, "The legacy SDK limits all requests to 4 MiB")
    async def test_large_body_requires_a_verified_upload(self):
        headers = {"Accept": "application/json, text/event-stream", "Content-Type": "application/json"}
        data = json.dumps({
            "jsonrpc": "2.0", "id": 42, "method": "tools/call",
            "params": {"name": "clone_voice", "arguments": {"name": "", "audio_base64": "A" * (4 * 1024 * 1024)}},
        }).encode()

        async def chunks():
            for start in range(0, len(data), 65536):
                yield data[start:start + 65536]

        with patch("app.server.REMOTE_MODE", True):
            app = create_http_app()
            async with app.asgi_app.router.lifespan_context(app.asgi_app), httpx.AsyncClient(
                transport=httpx.ASGITransport(app=app), base_url="http://localhost", headers=headers
            ) as client:
                key = {"Authorization": "Bearer fixture"}
                with patch("app.server.httpx.AsyncClient") as upstream:
                    self.assertEqual((await client.post("/mcp", content=data)).status_code, 413)
                    self.assertEqual((await client.post("/mcp", content=chunks())).status_code, 413)
                    for method in ("GET", "DELETE"):
                        for auth in ({}, key):
                            r = await client.request(method, "/mcp", headers=auth, content=chunks())
                            self.assertEqual(r.status_code, 413)
                    invalid = {**key, "X-Typecast-Integration-Source": "unknown"}
                    self.assertEqual((await client.post("/mcp", headers=invalid, content=data)).status_code, 400)
                    for extra in [
                        {"Mcp-Name": "get_voices"}, {"Mcp-Method": "tools/list"},
                        {"MCP-Protocol-Version": "2026-07-28", "Mcp-Method": "tools/call"},
                        {"MCP-Protocol-Version": "2026-07-28", "Mcp-Name": "clone_voice"},
                    ]:
                        res = await client.post("/mcp", headers={**key, **extra}, content=data)
                        self.assertEqual(res.status_code, 413)
                    upstream.assert_not_called()
                for status, expected in [(401, 413), (503, 503), (200, 200)]:
                    checked = []

                    def validate(req):
                        self.assertEqual(app.upload_slots.value, 4)
                        self.assertEqual(req.method, "GET")
                        self.assertEqual(req.url.path, "/v1/users/me/subscription")
                        checked.append(req.headers["X-API-KEY"])
                        return httpx.Response(status, text="private marker")

                    mock = httpx.AsyncClient(transport=httpx.MockTransport(validate))
                    with patch("app.server.httpx.AsyncClient", return_value=mock):
                        response = await client.post("/mcp", headers=key, content=chunks())
                    self.assertEqual(checked, ["fixture"])
                    self.assertEqual(response.status_code, expected)
                    self.assertNotIn("private marker", response.text)

    @unittest.skipUnless(MCP_V2, "The legacy SDK has no expanded upload budget")
    async def test_stalled_large_uploads_do_not_block_small_requests(self):
        async def stall(request):
            await anyio.sleep_forever()

        with patch("app.server.REMOTE_MODE", True), patch("app.server.DEFAULT_MAX_REQUEST_BODY_SIZE", 256):
            app = create_http_app()
            async with app.asgi_app.router.lifespan_context(app.asgi_app), httpx.AsyncClient(
                transport=httpx.ASGITransport(app=app), base_url="http://localhost",
                headers={"X-API-KEY": "fixture", "Content-Type": "application/json", "Accept": "application/json, text/event-stream"},
            ) as client:
                with anyio.fail_after(2), patch("app.server.httpx.AsyncClient") as upstream:
                    for _ in range(4):
                        app.upload_slots.acquire_nowait()
                    response = await client.post("/mcp", content=b" " * 1024)
                    self.assertEqual(response.status_code, 429)
                    self.assertEqual((await client.get("/health")).status_code, 200)
                    small = await client.post("/mcp", json={"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
                    self.assertEqual(small.status_code, 200)
                    upstream.assert_not_called()
                    for _ in range(4):
                        app.upload_slots.release()
                async def wait_for_key_check():
                    await client.post("/mcp", content=b" " * 1024)

                # Four lookups plus four waiting prefixes, without reserving any upload slots.
                factory = httpx.AsyncClient
                def fake_client(**kwargs):
                    return factory(transport=httpx.MockTransport(stall), **kwargs)

                with patch("app.server.httpx.AsyncClient", side_effect=fake_client), anyio.fail_after(2):
                    async with anyio.create_task_group() as tasks:
                        for _ in range(8):
                            tasks.start_soon(wait_for_key_check)
                        await anyio.wait_all_tasks_blocked()
                        self.assertEqual(app.upload_checks.statistics().tasks_waiting, 4)
                        self.assertEqual(app.upload_slots.value, 4)
                        self.assertEqual((await client.post("/mcp", content=b" " * 1024)).status_code, 429)
                        self.assertEqual((await client.get("/health")).status_code, 200)
                        tasks.cancel_scope.cancel()
                self.assertEqual(app.upload_checks.value, 4)
                self.assertEqual(app.upload_checks.statistics().tasks_waiting, 0)

                mock = httpx.AsyncClient(transport=httpx.MockTransport(stall))
                with patch("app.server.httpx.AsyncClient", return_value=mock), patch("app.server.UPLOAD_AUTH_SECONDS", .02):
                    with anyio.fail_after(2):
                        response = await client.post("/mcp", content=b" " * 1024)
                    self.assertEqual(response.status_code, 503)
                    self.assertEqual(app.upload_slots.value, 4)

                async def paused_body():
                    yield b" " * 1024
                    await anyio.sleep_forever()

                mock = httpx.AsyncClient(transport=httpx.MockTransport(lambda _: httpx.Response(200)))
                with patch("app.server.httpx.AsyncClient", return_value=mock), patch("app.server.UPLOAD_BODY_SECONDS", .02):
                    with anyio.fail_after(2):
                        response = await client.post("/mcp", content=paused_body())
                    self.assertEqual(response.status_code, 408)
                    self.assertEqual(app.upload_slots.value, 4)
