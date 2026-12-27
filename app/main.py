import os

import click
import uvicorn

from app.server import MCP_V2, REMOTE_MODE, app, create_http_app


@click.command()
@click.option(
    "--transport",
    type=click.Choice(["stdio", "sse", "streamable-http"]),
    default="stdio",
    help="Transport type",
)
def main(transport: str):
    if transport == "streamable-http" and not REMOTE_MODE:
        raise click.ClickException("MCP_REMOTE_MODE=true is required for HTTP transports")
    if transport == "sse" and REMOTE_MODE:
        raise click.ClickException("SSE is not supported in remote mode; use streamable-http")
    if transport == "streamable-http":
        uvicorn.run(create_http_app(), host="0.0.0.0", port=int(os.environ.get("PORT", "8000")))
    elif transport == "sse" and MCP_V2:
        app.run(transport="sse", host="0.0.0.0", port=8000)
    else:
        app.run(transport=transport)


if __name__ == "__main__":
    main()
