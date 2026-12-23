"""Refresh the Rust tools/list metadata from the Python reference server."""

import argparse
import asyncio
import json
import os
from pathlib import Path


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="detect metadata drift")
    args = parser.parse_args()

    os.environ["MCP_REMOTE_MODE"] = "false"
    os.environ["MCP_FILE_TTL_SECONDS"] = "3600"
    from app.server import app

    tools = [
        tool.model_dump(mode="json", by_alias=True, exclude_none=True)
        for tool in asyncio.run(app.list_tools())
    ]
    path = Path(__file__).resolve().parents[1] / "app" / "mcp_tools.json"
    output = json.dumps(tools, ensure_ascii=False, indent=2) + "\n"
    if args.check:
        if path.read_text(encoding="utf-8") != output:
            parser.exit(1, "MCP tool metadata is out of date. Run scripts/export_mcp_tools.py.\n")
    else:
        path.write_text(output, encoding="utf-8")


if __name__ == "__main__":
    main()
