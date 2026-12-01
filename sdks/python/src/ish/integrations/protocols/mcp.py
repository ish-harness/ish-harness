"""MCP transports and host-callable adapters backed by the Rust protocol core."""

from dataclasses import dataclass, field
from typing import Any, Callable, Optional
from ish.primitives.base import Tool
from ish.primitives.types import _BaseTypeMixin

MCP_MODERN_VERSION, MCP_LEGACY_VERSION = ("2026-07-28", "2025-11-25")


@dataclass(slots=True)
class MCPToolDefinition(_BaseTypeMixin):
    name: str
    description: Optional[str] = None
    inputSchema: dict[str, Any] = field(default_factory=dict)
    outputSchema: Optional[dict[str, Any]] = None


@dataclass(slots=True)
class MCPResourceDefinition:
    uri: str
    name: str
    read: Callable[[str], Any]
    description: Optional[str] = None
    mimeType: Optional[str] = None


@dataclass(slots=True)
class MCPResourceTemplateDefinition:
    uriTemplate: str
    name: str
    read: Callable[..., Any]
    description: Optional[str] = None
    mimeType: Optional[str] = None


@dataclass(slots=True)
class MCPPromptDefinition:
    name: str
    handler: Callable[..., Any]
    description: Optional[str] = None
    arguments: list[dict[str, Any]] = field(default_factory=list)


class MCPToolSet(list[Tool]):
    def __init__(self, tools: list[Tool], client: Any):
        super().__init__(tools)
        self.client = client

    async def close(self) -> None:
        await self.client.close()

    async def __aenter__(self) -> "MCPToolSet":
        return self

    async def __aexit__(self, *_exc: Any) -> None:
        await self.close()


from .mcp_client import MCPClient, RemoteMCPClient, _MCPClientProtocol, load_mcp_tools
from .mcp_server import MCPServer

__all__ = [
    "MCP_MODERN_VERSION",
    "MCP_LEGACY_VERSION",
    "MCPToolDefinition",
    "MCPResourceDefinition",
    "MCPResourceTemplateDefinition",
    "MCPPromptDefinition",
    "MCPToolSet",
    "_MCPClientProtocol",
    "MCPClient",
    "RemoteMCPClient",
    "load_mcp_tools",
    "MCPServer",
]
