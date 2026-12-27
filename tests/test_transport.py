import json
import unittest
from unittest.mock import patch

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

    @unittest.skipUnless(MCP_V2, "Exercise the SDK 2 HTTP body limit")
    async def test_http_body_limit_applies_to_all_clients(self):
        oversized = b" " * (4 * 1024 * 1024 + 1)

        async def chunks():
            yield oversized[:-1]
            yield oversized[-1:]

        with patch("app.server.REMOTE_MODE", True):
            app = create_http_app()
            async with app.asgi_app.router.lifespan_context(app.asgi_app), httpx.AsyncClient(
                transport=httpx.ASGITransport(app=app), base_url="http://localhost",
                headers={"Accept": "application/json, text/event-stream", "Content-Type": "application/json"},
            ) as client:
                for method in ("POST", "GET", "DELETE"):
                    for headers in ({}, {"Authorization": "Bearer fixture"}):
                        for body in (oversized, chunks()):
                            response = await client.request(method, "/mcp", headers=headers, content=body)
                            self.assertEqual(response.status_code, 413)
