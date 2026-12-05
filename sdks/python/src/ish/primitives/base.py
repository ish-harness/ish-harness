import inspect, json
from collections.abc import Callable
from typing import Any, Optional
from ish import _ish_core
from .types import EntityType

minify_json_schema = lambda schema: _ish_core.minify_json_schema_py(schema)


def _normalize_tool_execution_metadata(
    read_only: Optional[bool],
    mutates: Optional[bool],
    parallel_safe: Optional[bool] = None,
) -> dict[str, Any]:
    return json.loads(
        _ish_core.normalize_tool_execution_metadata_py(
            json.dumps(
                {
                    "read_only": read_only,
                    "mutates": mutates,
                    "parallel_safe": parallel_safe,
                },
                separators=(",", ":"),
                allow_nan=False,
            )
        )
    )


def _provider_json_schema(schema: dict[str, Any]) -> dict[str, Any]:
    """Remove Python-only tool-control annotations before exposing schemas to models."""
    envelope = json.loads(
        _ish_core.ish_invoke_json_py(
            "schema.provider.normalize", json.dumps({"schema": schema})
        )
    )
    if not envelope.get("ok"):
        raise ValueError(envelope.get("error", "Could not normalize provider schema"))
    return envelope["data"]["schema"]


class BasePrimitive:
    def __init__(
        self,
        func=None,
        name=None,
        description=None,
        entity_type=EntityType.TOOL,
        requires_approval=False,
        parameters_schema=None,
    ):
        self.func = func
        self.entity_type = entity_type
        self.requires_approval = requires_approval
        self.name = name
        self.description = description
        self.parameters_schema = (
            dict(parameters_schema) if parameters_schema is not None else None
        )

    def to_openai_tool(self, minify=True):
        function = {"name": self.name, "description": self.description}
        if self.parameters_schema is not None:
            schema = (
                minify_json_schema(self.parameters_schema)
                if minify
                else self.parameters_schema
            )
            function["parameters"] = _provider_json_schema(schema)
        return {"type": "function", "function": function}

    async def __call__(self, *args: Any, **kwargs: Any) -> Any:
        res = self.func(*args, **kwargs)
        return await res if inspect.isawaitable(res) else res


class Tool(BasePrimitive):
    def __init__(
        self,
        func: Callable[..., Any],
        name: Optional[str] = None,
        description: Optional[str] = None,
        requires_approval: bool = False,
        read_only: Optional[bool] = None,
        return_direct: bool = False,
        raw_handles: bool = False,
        secret_inputs: Optional[list[str]] = None,
        unfoldable: bool = False,
        unfold_strategy: Optional[str] = None,
        output_schema: Optional[dict[str, Any]] = None,
        mutates: Optional[bool] = None,
        parallel_safe: Optional[bool] = None,
        parameters_schema: Optional[dict[str, Any]] = None,
    ):
        metadata = _normalize_tool_execution_metadata(
            read_only, mutates, parallel_safe
        )
        read_only, mutates, parallel_safe = (
            metadata["read_only"], metadata["mutates"], metadata["parallel_safe"]
        )
        super().__init__(
            func,
            name=name,
            description=description,
            entity_type=EntityType.TOOL,
            requires_approval=requires_approval,
            parameters_schema=parameters_schema,
        )
        (
            self.read_only,
            self.mutates,
            self.parallel_safe,
            self.return_direct,
            self.raw_handles,
            self.output_schema,
        ) = (
            read_only,
            mutates,
            parallel_safe,
            return_direct,
            raw_handles,
            output_schema,
        )
        self.secret_inputs = list(secret_inputs or [])
        self.unfoldable = unfoldable
        self.unfold_strategy = unfold_strategy

    accepts_secret_at_path = lambda self, path: _ish_core.accepts_secret_path_py(
        json.dumps(self.secret_inputs), json.dumps(self.parameters_schema), path
    )


class Workflow(BasePrimitive):
    def __init__(
        self,
        func: Callable[..., Any],
        name: Optional[str] = None,
        description: Optional[str] = None,
        requires_approval: bool = False,
        return_direct: bool = False,
        parameters_schema: Optional[dict[str, Any]] = None,
    ):
        super().__init__(
            func,
            name=name,
            description=description,
            entity_type=EntityType.WORKFLOW,
            requires_approval=requires_approval,
            parameters_schema=parameters_schema,
        )
        self.return_direct = return_direct


class Subagent(BasePrimitive):
    def __init__(
        self,
        func: Optional[Callable[..., Any]] = None,
        agent_instance: Optional[Any] = None,
        name: Optional[str] = None,
        description: Optional[str] = None,
        requires_approval: bool = False,
        return_direct: bool = False,
        parameters_schema: Optional[dict[str, Any]] = None,
    ):
        self._parent_agent = None
        if agent_instance is not None:
            name = name or getattr(agent_instance, "name", "subagent")

            async def run_subagent_task(
                task: str, context: Optional[str] = None
            ) -> str:
                prompt = (
                    self._parent_agent._build_subagent_prompt(
                        task, sub_agent=agent_instance
                    )
                    if self._parent_agent is not None
                    else task
                )
                return (await agent_instance.run(prompt)).content

            func = run_subagent_task
        super().__init__(
            func,
            name=name,
            description=description,
            entity_type=EntityType.SUBAGENT,
            requires_approval=requires_approval,
            parameters_schema=parameters_schema,
        )
        self.agent_instance, self.return_direct = agent_instance, return_direct


class SubagentDefinition(BasePrimitive):
    """Portable child-agent configuration executed by the shared Rust runner."""

    def __init__(
        self,
        name: str,
        instructions: Optional[str] = None,
        description: Optional[str] = None,
        tools: Optional[list[str]] = None,
        max_turns: Optional[int] = None,
        max_depth: Optional[int] = None,
        pass_by_reference: Optional[bool] = None,
        subagents: Optional[list["SubagentDefinition"]] = None,
        model: Optional[Any] = None,
        return_direct: bool = False,
    ):
        super().__init__(
            None,
            name=name,
            description=description,
            entity_type=EntityType.SUBAGENT,
        )
        # BasePrimitive supplies convenient defaults for callable tools, but a
        # portable subagent descriptor is data for the Rust dispatcher to
        # validate. Preserve its raw name/value fields so the shared core, not
        # this Python DTO constructor, owns descriptor policy.
        self.name = name
        self.description = description
        self.instructions, self.tools = (
            instructions,
            list(tools) if tools is not None else None,
        )
        self.max_turns, self.max_depth, self.pass_by_reference = (
            max_turns,
            max_depth,
            pass_by_reference,
        )
        self.subagents, self.model, self.return_direct = (
            list(subagents or []),
            model,
            return_direct,
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            k: v
            for k, v in {
                "name": self.name,
                "description": self.description,
                "instructions": self.instructions,
                "tools": self.tools,
                "max_turns": self.max_turns,
                "max_depth": self.max_depth,
                "pass_by_reference": self.pass_by_reference,
                "model": self.model,
                "return_direct": self.return_direct
                if self.return_direct is not False
                else None,
                "subagents": [item.to_dict() for item in self.subagents] or None,
            }.items()
            if v is not None
        }


tool = (
    lambda func=None, *, name=None, description=None, requires_approval=False, read_only=None, return_direct=False, raw_handles=False, secret_inputs=None, unfoldable=False, unfold_strategy=None, output_schema=None, mutates=None, parallel_safe=None, parameters_schema=None: (
        (
            (
                dec := (
                    lambda fn: Tool(
                        fn,
                        name=name,
                        description=description,
                        requires_approval=requires_approval,
                        read_only=read_only,
                        return_direct=return_direct,
                        raw_handles=raw_handles,
                        secret_inputs=secret_inputs,
                        unfoldable=unfoldable,
                        unfold_strategy=unfold_strategy,
                        output_schema=output_schema,
                        mutates=mutates,
                        parallel_safe=parallel_safe,
                        parameters_schema=parameters_schema,
                    )
                )
            ),
            dec if func is None else dec(func),
        )[-1]
    )
)
workflow = (
    lambda func=None, *, name=None, description=None, requires_approval=False, return_direct=False, parameters_schema=None: (
        (
            (
                dec := (
                    lambda fn: Workflow(
                        fn,
                        name=name,
                        description=description,
                        requires_approval=requires_approval,
                        return_direct=return_direct,
                        parameters_schema=parameters_schema,
                    )
                )
            ),
            dec if func is None else dec(func),
        )[-1]
    )
)


def subagent(
    func: Optional[Callable[..., Any]] = None,
    *,
    agent: Optional[Any] = None,
    name: Optional[str] = None,
    description: Optional[str] = None,
    requires_approval: bool = False,
    return_direct: bool = False,
    parameters_schema: Optional[dict[str, Any]] = None,
):
    if agent is not None:
        return Subagent(
            agent_instance=agent,
            name=name,
            description=description,
            requires_approval=requires_approval,
            return_direct=return_direct,
            parameters_schema=parameters_schema,
        )
    dec = lambda fn: Subagent(
        fn,
        name=name,
        description=description,
        requires_approval=requires_approval,
        return_direct=return_direct,
        parameters_schema=parameters_schema,
    )
    return dec if func is None else dec(func)
