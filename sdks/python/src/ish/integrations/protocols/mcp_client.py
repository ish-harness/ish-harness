import json, os


from typing import Any, Optional
from ish import _ish_core
from ish.abi import abi_invoke
from ish.primitives.base import Tool
from .mcp import MCPToolDefinition, MCPToolSet


class _MCPClientProtocol:
    def __init__(
        self,
        client_name: Optional[str] = None,
        client_version: Optional[str] = None,
    ) -> None:
        self._req_id = 0
        self.client_name = client_name
        self.client_version = client_version
        self._native = None
        self._closed = False

    def _next_request(self, method: str, params: dict[str, Any]) -> tuple[int, str]:
        self._req_id += 1
        return (
            self._req_id,
            json.dumps(
                abi_invoke(
                    "mcp.client.request",
                    {
                        "id": self._req_id,
                        "method": method,
                        "params": params,
                        **({"client_name": self.client_name} if self.client_name is not None else {}),
                        **({"client_version": self.client_version} if self.client_version is not None else {}),
                    },
                ),
                ensure_ascii=False,
                allow_nan=False,
            ),
        )

    async def _send_request(self, method: str, params: dict[str, Any]) -> Any:
        raise NotImplementedError

    async def _send_notification(self, method: str, params: dict[str, Any]) -> None:
        raise NotImplementedError

    def _ensure_open(self) -> None:
        if self._closed:
            raise RuntimeError("MCP transport client is closed")

    async def list_tools(self) -> list[MCPToolDefinition]:
        self._ensure_open()
        return [
            MCPToolDefinition(**item)
            for item in (
                await self._native.list_tools()
                if self._native is not None
                else await self._list_catalog("tools")
            )
        ]

    async def call_tool(self, name: str, arguments: dict[str, Any]) -> Any:
        self._ensure_open()
        return (
            await self._native.call_tool(name, arguments)
            if self._native is not None
            else _ish_core.mcp_client_tool_text_py(
                json.dumps(
                    await self._send_request(
                        "tools/call", {"name": name, "arguments": arguments}
                    ),
                    default=str,
                )
            )
        )

    async def list_resources(self) -> list[dict[str, Any]]:
        self._ensure_open()
        return (
            await self._native.list_resources()
            if self._native is not None
            else await self._list_catalog("resources")
        )

    async def read_resource(self, uri: str) -> dict[str, Any]:
        self._ensure_open()
        return (
            await self._native.read_resource(uri)
            if self._native is not None
            else await self._send_request("resources/read", {"uri": uri})
        )

    async def list_prompts(self) -> list[dict[str, Any]]:
        self._ensure_open()
        return (
            await self._native.list_prompts()
            if self._native is not None
            else await self._list_catalog("prompts")
        )

    async def get_prompt(
        self, name: str, arguments: Optional[dict[str, str]] = None
    ) -> dict[str, Any]:
        self._ensure_open()
        return (
            await self._native.get_prompt(name, arguments)
            if self._native is not None
            else await self._send_request(
                "prompts/get", {"name": name, "arguments": arguments or {}}
            )
        )

    async def _list_catalog(self, kind: str) -> list[dict[str, Any]]:
        self._ensure_open()
        cursor, seen, items, pages = (None, [], [], 0)
        while True:
            res = await self._send_request(
                f"{kind}/list", {"cursor": cursor} if cursor is not None else {}
            )
            page_json, next_cursor = _ish_core.mcp_client_catalog_page_py(
                json.dumps(res, default=str), kind
            )
            items.extend(json.loads(page_json))
            pages += 1
            if not _ish_core.mcp_client_catalog_continue_py(
                json.dumps(seen), pages, next_cursor
            ):
                return items
            seen.append(next_cursor)
            cursor = next_cursor

    async def request(
        self, method: str, params: Optional[dict[str, Any]] = None
    ) -> Any:
        """Send an arbitrary MCP method through the Rust transport."""
        self._ensure_open()
        request_params = params or {}
        if self._native is not None:
            return await self._native.request(method, request_params)
        return await self._send_request(method, request_params)

    async def notify(
        self, method: str, params: Optional[dict[str, Any]] = None
    ) -> None:
        """Send an MCP notification through the Rust transport."""
        self._ensure_open()
        notification_params = params or {}
        if self._native is not None:
            await self._native.notify(method, notification_params)
            return
        await self._send_notification(method, notification_params)

    async def __aenter__(self) -> Any:
        await self.start()
        return self

    async def __aexit__(self, *_exc: Any) -> None:
        await self.close()

    async def close(self) -> None:
        if self._closed:
            return
        if self._native is not None:
            await self._native.close()
            self._native = None
        self._closed = True


class MCPClient(_MCPClientProtocol):
    def __init__(
        self,
        command: list[str],
        cwd: Optional[str] = None,
        env: Optional[dict[str, str]] = None,
        timeout: float = 30.0,
        client_name: Optional[str] = None,
        client_version: Optional[str] = None,
    ) -> None:
        super().__init__(client_name=client_name, client_version=client_version)
        self.command, self.cwd, self.env, self.timeout = (
            command,
            cwd,
            env or dict(os.environ),
            timeout,
        )

    async def start(self) -> None:
        self._ensure_open()
        self._native = await _ish_core.NativeMcpClient.start_stdio(
            self.command,
            cwd=self.cwd,
            env=self.env,
            timeout=self.timeout,
            client_name=self.client_name,
            client_version=self.client_version,
        )

class RemoteMCPClient(_MCPClientProtocol):
    def __init__(
        self,
        url: str,
        headers: Optional[dict[str, str]] = None,
        timeout: float = 30.0,
        client_name: Optional[str] = None,
        client_version: Optional[str] = None,
    ) -> None:
        super().__init__(client_name=client_name, client_version=client_version)
        self.url, self.headers, self.timeout = (
            url.rstrip("/"),
            dict(headers or {}),
            timeout,
        )

    async def start(self) -> None:
        self._ensure_open()
        self._native = await _ish_core.NativeMcpClient.start_http(
            self.url,
            headers=self.headers,
            timeout=self.timeout,
            client_name=self.client_name,
            client_version=self.client_version,
        )


async def load_mcp_tools(
    command: Optional[list[str]] = None,
    url: Optional[str] = None,
    headers: Optional[dict[str, str]] = None,
    cwd: Optional[str] = None,
) -> MCPToolSet:
    (
        client := (
            RemoteMCPClient(url=url, headers=headers)
            if url
            else MCPClient(command=command, cwd=cwd)
            if command
            else None
        )
    ) is None and (_ for _ in ()).throw(
        ValueError("Must specify either 'url' or 'command'.")
    )
    try:
        await client.start()
        tools = []
        listed = await client.list_tools()
        response = json.loads(
            _ish_core.ish_invoke_json_py(
                "mcp.client.tools",
                json.dumps({"result": {"tools": [
                    {"name": item.name, "description": item.description,
                     "inputSchema": item.inputSchema, "outputSchema": item.outputSchema}
                    for item in listed
                ]}}),
            )
        )
        if not response.get("ok"):
            raise ValueError(response.get("error", "Rust MCP tool normalization failed"))
        for d in response["data"]["tools"]:

            async def execute(_tool_name=d["name"], **kwargs: Any) -> Any:
                return await client.call_tool(_tool_name, kwargs)

            execute.__name__, execute.__doc__ = (
                d["name"],
                d["description"] or f"MCP tool {d['name']}",
            )
            wt = Tool(func=execute, name=d["name"], description=d["description"])
            wt.parameters_schema, wt.output_schema = (d["inputSchema"], d.get("outputSchema"))
            tools.append(wt)
        return MCPToolSet(tools, client)
    except BaseException:
        await client.close()
        raise
