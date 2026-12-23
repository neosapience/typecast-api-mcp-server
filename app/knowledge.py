"""Typecast TTS API Knowledge Base for MCP Server."""

from pathlib import Path

TYPECAST_API_KNOWLEDGE = Path(__file__).with_suffix(".md").read_text(encoding="utf-8")
