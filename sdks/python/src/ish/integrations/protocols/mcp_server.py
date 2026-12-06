"""MCP server; Rust owns dispatch and Python invokes registered callbacks."""

import asyncio, inspect, json, sys
from functools import partial
from typing import Any, Callable, Optional, Union
from ish import _ish_core
from ish.primitives.base import Tool
from .mcp import (
    MCPPromptDefinition,
    MCPResourceDefinition,
    MCPResourceTemplateDefinition,
)


def _mcp_operation(operation: str, **payload: Any) -> Any:
    envelope = json.loads(
        _ish_core.ish_invoke_json_py(
            operation,
            json.dumps(payload, ensure_ascii=False, separators=(",", ":")),
        )
    )
    if not envelope.get("ok"):
        raise RuntimeError(envelope.get("error", f"Rust MCP operation '{operation}' failed"))
    return envelope["data"]


async def _await_host_value(value: Any) -> Any:
    return await value if inspect.isawaitable(value) else value


def _tool_callback(handler: Callable[..., Any], action: dict[str, Any]) -> Any:
    return handler(**action.get("arguments", {}))


async def _resource_callback(
    handler: Callable[..., Any], mime_type: Optional[str], action: dict[str, Any]
) -> Any:
    value = await _await_host_value(handler(action["uri"]))
    return _resource_value(value, mime_type)


async def _template_callback(
    handler: Callable[..., Any], mime_type: Optional[str], action: dict[str, Any]
) -> Any:
    value = await _await_host_value(handler(**action.get("arguments", {})))
    return _resource_value(value, mime_type)


def _prompt_callback(handler: Callable[..., Any], action: dict[str, Any]) -> Any:
    return handler(**action.get("arguments", {}))


def _completion_callback(
    handler: Optional[Callable[..., Any]], action: dict[str, Any]
) -> Any:
    return handler(
        reference=action["reference"],
        argument=action["argument"],
        context=action["context"],
    )


def _resource_value(value: Any, mime_type: Optional[str]) -> Any:
    return {"bytes": list(value), "mime_type": mime_type} if isinstance(value, bytes) else value


def _json_value(value: Any) -> Any:
    return value.model_dump(mode="json") if hasattr(value, "model_dump") else value


async def _invoke_mcp_callback(callback: Callable[[dict[str, Any]], Any], action: dict[str, Any]) -> Any:
    return _json_value(await _await_host_value(callback(action)))


class MCPServer:
    def __init__(
        self,
        tools: Optional[list[Union[Tool, Callable]]] = None,
        resources: Optional[list[MCPResourceDefinition]] = None,
        prompts: Optional[list[MCPPromptDefinition]] = None,
        name: str | None = None,
        version: str | None = None,
        instructions: Optional[str] = None,
        resource_templates: Optional[list[MCPResourceTemplateDefinition]] = None,
        completion_handler: Optional[Callable[..., Any]] = None,
    ) -> None:
        (
            self.name,
            self.version,
            self.instructions,
            self.completion_handler,
        ) = (name, version, instructions, completion_handler)
        self.tools: dict[str, Tool] = {}
        self.resources = {i.uri: i for i in resources or []}
        self.resource_templates = {i.uriTemplate: i for i in resource_templates or []}
        self.prompts = {i.name: i for i in prompts or []}
        for item in tools or []:
            (
                wrapped := (
                    item
                    if isinstance(item, Tool)
                    else Tool(item)
                    if callable(item)
                    else None
                )
            )
            if wrapped is not None:
                self.tools[wrapped.name] = wrapped
        self._callbacks = {
            **{
                f"tool:{name}": partial(_tool_callback, tool)
                for name, tool in self.tools.items()
            },
            **{
                f"resource:{uri}": partial(_resource_callback, item.read, item.mimeType)
                for uri, item in self.resources.items()
            },
            **{
                f"template:{uri}": partial(_template_callback, item.read, item.mimeType)
                for uri, item in self.resource_templates.items()
            },
            **{
                f"prompt:{name}": partial(_prompt_callback, prompt.handler)
                for name, prompt in self.prompts.items()
            },
            "completion": partial(_completion_callback, self.completion_handler),
        }
    def _tool_definitions(self):
        return [{'name': i.name, **({'description': i.description} if i.description else {}), **({'inputSchema': getattr(i, 'parameters_schema')} if getattr(i, 'parameters_schema', None) is not None else {}), **({'outputSchema': i.output_schema} if getattr(i, 'output_schema', None) is not None else {})} for i in self.tools.values()]
    def _resource_definitions(self):
        return [{'uri': r.uri, 'name': r.name, **({'description': r.description} if r.description is not None else {}), **({'mimeType': r.mimeType} if r.mimeType is not None else {})} for r in self.resources.values()]
    def _prompt_definitions(self):
        return [{'name': p.name, 'arguments': p.arguments, **({'description': p.description} if p.description is not None else {})} for p in self.prompts.values()]
    def _resource_template_definitions(self):
        return [{'uriTemplate': t.uriTemplate, 'name': t.name, **({'description': t.description} if t.description is not None else {}), **({'mimeType': t.mimeType} if t.mimeType is not None else {})} for t in self.resource_templates.values()]

    async def _handle_request_json(self, request_json: str) -> Optional[dict[str, Any]]:
        action = _mcp_operation(
            "mcp.server.dispatch",
            request=request_json,
            server_name=self.name,
            server_version=self.version,
            tools=self._tool_definitions(),
            instructions=self.instructions,
            resources=self._resource_definitions(),
            prompts=self._prompt_definitions(),
            resource_templates=self._resource_template_definitions(),
        )
        if action["action"] in ("ignore", "respond"):
            return None if action["action"] == "ignore" else action["response"]
        return await self._complete_callback(action)

    async def _complete_callback(self, action: dict[str, Any]) -> dict[str, Any]:
        callback_error = False
        error_message = ""
        result = None
        try:
            result = await _invoke_mcp_callback(
                self._callbacks[action["callback_id"]], action
            )
        except Exception as error:
            callback_error = True
            error_message = str(error)
        return _mcp_operation(
            "mcp.server.complete_result",
            id=action["id"],
            result=result,
            action=action,
            callback_error=callback_error,
            callback_error_message=error_message,
            server_name=self.name or "",
            server_version=self.version or "",
        )

    async def handle_request(self, request: dict[str, Any]) -> Optional[dict[str, Any]]:
        return await self._handle_request_json(json.dumps(request))

    async def run_stdio(self, reader=None, writer=None) -> None:
        if reader is None:
            loop, reader = (asyncio.get_running_loop(), asyncio.StreamReader())
            await loop.connect_read_pipe(
                lambda: asyncio.StreamReaderProtocol(reader), sys.stdin
            )
        while line := (await reader.readline()):
            try:
                response = await self._handle_request_json(line.decode("utf-8"))
            except UnicodeDecodeError:
                # Keep the protocol error envelope in Rust. The replacement is
                # deliberately invalid JSON so it follows the same parser path.
                response = await self._handle_request_json("{")
            if response is not None:
                output = json.dumps(response) + "\n"
                if writer:
                    writer.write(output.encode("utf-8"))
                    await writer.drain()
                else:
                    sys.stdout.write(output)
                    sys.stdout.flush()

    def serve_stdio(self):
        asyncio.run(self.run_stdio())
