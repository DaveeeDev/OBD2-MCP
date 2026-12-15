"""MCP interface layer powered by FastMCP."""

from obd_mcp.mcp.server import build_runtime, create_mcp_server, main

__all__ = ["build_runtime", "create_mcp_server", "main"]
