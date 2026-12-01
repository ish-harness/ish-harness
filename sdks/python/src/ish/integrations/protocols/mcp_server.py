"""MCP server; Rust owns dispatch and Python invokes registered callbacks."""

import asyncio, inspect, json, sys
from typing import Any, Callable, Optional, Union
from ish import _ish_core
from ish.primitives.base import Tool
from .mcp import (
    MCPPromptDefinition,
    MCPResourceDefinition,
    MCPResourceTemplateDefinition,
)


def _callback_failure_response(request_id: Any, failure_kind: str) -> dict[str, Any]:
    envelope = json.loads(
        _ish_core.ish_invoke_json_py(
            "mcp.server.error",
            json.dumps(
                {"id": request_id, "failure_kind": failure_kind},
                ensure_ascii=False,
                separators=(",", ":"),
            ),
        )
    )
    if not envelope.get("ok"):
        raise RuntimeError(envelope.get("error", "Rust MCP callback failure mapping failed"))
    return envelope["data"]


class MCPServer:
    def __init__(
        self,
        agent: Optional[Any] = None,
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
            self.agent,
            self.name,
            self.version,
            self.instructions,
            self.completion_handler,
        ) = (agent, name, version, instructions, completion_handler)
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
            ) and self.tools.__setitem__(wrapped.name, wrapped)
        if agent:
            [
                self.tools.__setitem__(p.name, p)
                if isinstance(p, Tool)
                else hasattr(p, "func")
                and self.tools.__setitem__(
                    tname,
                    Tool(
                        p.func, name=tname, description=getattr(p, "description", None)
                    ),
                )
                for tname, p in getattr(agent, "primitives", {}).items()
            ]

            async def run_agent(prompt: str) -> str:
                return (await self.agent.run(prompt)).content

            self.tools[f"run_{agent.name}"] = Tool(
                run_agent,
                name=f"run_{agent.name}",
                description=f"Execute prompt on agent '{agent.name}'",
            )

    _tool_definitions = lambda self: [
        {
            "name": i.name,
            **({"description": i.description} if i.description else {}),
            **({"inputSchema": getattr(i, "parameters_schema")} if getattr(i, "parameters_schema", None) is not None else {}),
            **(
                {"outputSchema": i.output_schema}
                if getattr(i, "output_schema", None) is not None
                else {}
            ),
        }
        for i in self.tools.values()
    ]
    _resource_definitions = lambda self: [
        {
            "uri": r.uri,
            "name": r.name,
            **({"description": r.description} if r.description is not None else {}),
            **({"mimeType": r.mimeType} if r.mimeType is not None else {}),
        }
        for r in self.resources.values()
    ]
    _prompt_definitions = lambda self: [
        {
            "name": p.name,
            "arguments": p.arguments,
            **({"description": p.description} if p.description is not None else {}),
        }
        for p in self.prompts.values()
    ]
    _resource_template_definitions = lambda self: [
        {
            "uriTemplate": t.uriTemplate,
            "name": t.name,
            **({"description": t.description} if t.description is not None else {}),
            **({"mimeType": t.mimeType} if t.mimeType is not None else {}),
        }
        for t in self.resource_templates.values()
    ]

    async def _handle_request_json(self, request_json: str) -> Optional[dict[str, Any]]:
        action = json.loads(
            _ish_core.mcp_server_dispatch_py(
                request_json,
                self.name or "",
                self.version or "",
                json.dumps(self._tool_definitions(), default=str),
                self.instructions,
                json.dumps(self._resource_definitions(), default=str),
                json.dumps(self._prompt_definitions(), default=str),
                json.dumps(self._resource_template_definitions(), default=str),
            )
        )
        if action["action"] == "ignore":
            return None
        if action["action"] == "respond":
            return action["response"]
        if action["action"] == "complete":
            try:
                res = (
                    {"completion": {"values": []}}
                    if self.completion_handler is None
                    else self.completion_handler(
                        reference=action["reference"],
                        argument=action["argument"],
                        context=action["context"],
                    )
                )
                if inspect.isawaitable(res):
                    res = await res
                return json.loads(
                    _ish_core.mcp_server_complete_result_py(
                        json.dumps(action["id"]),
                        json.dumps(res, default=str),
                        "completion",
                        None,
                        None,
                        action["modern"],
                        False,
                        self.name or "",
                        self.version or "",
                    )
                )
            except Exception:
                return _callback_failure_response(action["id"], "completion")
        if action["action"] in ("read_resource", "get_prompt"):
            try:
                if action["action"] == "read_resource":
                    resource = (
                        self.resource_templates[action["template_uri"]]
                        if action.get("template_uri")
                        else self.resources[action["uri"]]
                    )
                    res = (
                        resource.read(**action.get("arguments", {}))
                        if action.get("template_uri")
                        else resource.read(action["uri"])
                    )
                    if inspect.isawaitable(res):
                        res = await res
                    if isinstance(res, bytes):
                        res = {"bytes": list(res), "mime_type": resource.mimeType}
                else:
                    res = self.prompts[action["name"]].handler(**action["arguments"])
                    if inspect.isawaitable(res):
                        res = await res
                return json.loads(
                    _ish_core.mcp_server_complete_result_py(
                        json.dumps(action["id"]),
                        json.dumps(res, default=str),
                        "resource" if action["action"] == "read_resource" else "prompt",
                        action.get("uri"),
                        self.prompts[action["name"]].description
                        if action["action"] == "get_prompt"
                        else None,
                        action["modern"],
                        action["action"] == "read_resource",
                        self.name or "",
                        self.version or "",
                    )
                )
            except Exception:
                return _callback_failure_response(
                    action["id"],
                    "resource" if action["action"] == "read_resource" else "prompt",
                )
        try:
            tool = self.tools.get(action["name"])
            if tool is None:
                tool_error = {"kind": "unknown_tool", "message": action["name"]}
            else:
                tool_value = await tool(**action["arguments"])
                if hasattr(tool_value, "model_dump"):
                    tool_value = tool_value.model_dump(mode="json")
                tool_error = None
        except Exception as error:
            tool_value = None
            tool_error = {"kind": "execution", "message": str(error)}
        completion = {
            "id": action["id"],
            "modern": action["modern"],
            **({"server_name": self.name} if self.name is not None else {}),
            **({"server_version": self.version} if self.version is not None else {}),
        }
        if tool_error is None:
            completion["tool_value"] = tool_value
        else:
            completion["tool_error"] = tool_error
        if action.get("output_schema") is not None:
            completion["output_schema"] = action["output_schema"]
        envelope = json.loads(
            _ish_core.ish_invoke_json_py(
                "mcp.server.complete_tool",
                json.dumps(completion, default=str, separators=(",", ":")),
            )
        )
        if not envelope.get("ok"):
            raise RuntimeError(envelope.get("error", "Rust MCP tool completion failed"))
        return envelope["data"]

    async def handle_request(self, request: dict[str, Any]) -> Optional[dict[str, Any]]:
        return await self._handle_request_json(json.dumps(request, default=str))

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
                output = json.dumps(response, default=str) + "\n"
                if writer:
                    writer.write(output.encode("utf-8"))
                    await writer.drain()
                else:
                    sys.stdout.write(output)
                    sys.stdout.flush()

    serve_stdio = lambda self: (asyncio.run(self.run_stdio()), None)[-1]
