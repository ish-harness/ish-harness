import inspect, json, types, typing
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


def _python_type_to_json_schema(ann: Any) -> dict[str, Any]:
    if ann in (str, inspect.Parameter.empty, Any):
        return {"type": "string"}
    if ann is int:
        return {"type": "integer"}
    if ann is float:
        return {"type": "number"}
    if ann is bool:
        return {"type": "boolean"}
    orig, args = (typing.get_origin(ann), typing.get_args(ann))
    if orig is typing.Literal and args:
        return {**_python_type_to_json_schema(type(args[0])), "enum": list(args)}
    if orig in (typing.Union, getattr(types, "UnionType", None)):
        non_null = [a for a in args if a is not type(None)]
        variants = [_python_type_to_json_schema(a) for a in non_null] + (
            [{"type": "null"}] if len(non_null) != len(args) else []
        )
        return variants[0] if len(variants) == 1 else {"anyOf": variants}
    if orig in (list, typing.List, typing.Sequence):
        return {
            "type": "array",
            "items": _python_type_to_json_schema(args[0])
            if args
            else {"type": "string"},
        }
    if orig in (dict, typing.Dict, typing.Mapping):
        return {"type": "object"}
    try:
        from pydantic import BaseModel

        if isinstance(ann, type) and issubclass(ann, BaseModel):
            return ann.model_json_schema()
    except ImportError:
        pass
    return {"type": "string"}


class BasePrimitive:
    __init__ = (
        lambda self, func=None, name=None, description=None, entity_type=EntityType.TOOL, requires_approval=False: (
            (
                (
                    setattr(self, "func", func),
                    setattr(self, "entity_type", entity_type),
                    setattr(self, "requires_approval", requires_approval),
                ),
                setattr(self, "name", name or (func.__name__ if func else "primitive")),
                setattr(
                    self,
                    "description",
                    description
                    or (
                        func.__doc__
                        if func and func.__doc__
                        else f"{entity_type.value}: {self.name}"
                    ),
                ),
                setattr(self, "parameters_schema", self._build_schema()),
                None,
            )[-1]
        )
    )

    def _build_schema(self) -> dict[str, Any]:
        if self.func is None:
            return {"type": "object", "properties": {}}
        try:
            sig = inspect.signature(self.func)
        except (ValueError, TypeError):
            return {"type": "object", "properties": {}}
        try:
            hints = typing.get_type_hints(self.func)
        except (NameError, TypeError, ValueError):
            hints = {}
        props, req = ({}, [])
        for pn, p in sig.parameters.items():
            if pn in ("self", "cls"):
                continue
            ps = _python_type_to_json_schema(
                hints.get(
                    pn,
                    p.annotation
                    if p.annotation is not inspect.Parameter.empty
                    else Any,
                )
            )
            any(
                (
                    s in pn.lower()
                    for s in (
                        "token",
                        "secret",
                        "key",
                        "password",
                        "auth",
                        "credential",
                    )
                )
            ) and ps.__setitem__("x-ish-secret-input", True)
            req.append(
                pn
            ) if p.default is inspect.Parameter.empty else p.default is not None and ps.__setitem__(
                "default", p.default
            )
            props[pn] = ps
        return {
            "type": "object",
            "properties": props,
            **({"required": req} if req else {}),
        }

    to_openai_tool = lambda self, minify=True: {
        "type": "function",
        "function": {
            "name": self.name,
            "description": self.description,
            "parameters": _provider_json_schema(
                minify_json_schema(self.parameters_schema)
                if minify
                else self.parameters_schema
            ),
        },
    }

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
        requires_skill: Optional[str] = None,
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
        self.secret_inputs = list(secret_inputs or getattr(func, "secret_inputs", []))
        self.requires_skill = requires_skill
        self.unfoldable = (
            unfoldable
            or getattr(func, "unfoldable", False)
            or getattr(func, "x_ish_unfoldable", False)
        )
        self.unfold_strategy = (
            unfold_strategy
            or getattr(func, "unfold_strategy", None)
            or getattr(func, "x_ish_unfold_strategy", None)
        )
        self.unfoldable and (
            self.parameters_schema.__setitem__("x-ish-unfoldable", True),
            self.unfold_strategy
            and self.parameters_schema.__setitem__(
                "x-ish-unfold-strategy", self.unfold_strategy
            ),
        )
        if self.secret_inputs:
            props = self.parameters_schema.get("properties", {})
            for p in self.secret_inputs:
                (np := p.lstrip("$.").strip()) in props and props[np].__setitem__(
                    "x-ish-secret-input", True
                )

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
    ):
        super().__init__(
            func,
            name=name,
            description=description,
            entity_type=EntityType.WORKFLOW,
            requires_approval=requires_approval,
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
    ):
        self._parent_agent = None
        if agent_instance is not None:
            name = name or getattr(agent_instance, "name", "subagent")
            description = (
                description
                or (
                    getattr(agent_instance, "instructions", "Autonomous subagent")
                    or "Autonomous subagent"
                )
                .strip()
                .split("\n")[0]
                .strip()
            )

            async def run_subagent_task(
                task: str, context: Optional[str] = None
            ) -> str:
                prompt = f"{task}\n\n[Context Data]:\n{context}" if context else task
                prompt = (
                    self._parent_agent._build_subagent_prompt(
                        prompt, sub_agent=agent_instance
                    )
                    if self._parent_agent is not None
                    else prompt
                )
                return (await agent_instance.run(prompt)).content

            func = run_subagent_task
        super().__init__(
            func,
            name=name,
            description=description,
            entity_type=EntityType.SUBAGENT,
            requires_approval=requires_approval,
        )
        self.agent_instance, self.return_direct = (
            agent_instance,
            return_direct or bool(getattr(agent_instance, "return_direct", False)),
        )


class SubagentDefinition(BasePrimitive):
    """Portable child-agent configuration executed by the shared Rust runner."""

    def __init__(
        self,
        name: str,
        instructions: str = "",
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
            description=description or f"Subagent {name}",
            entity_type=EntityType.SUBAGENT,
        )
        # BasePrimitive supplies convenient defaults for callable tools, but a
        # portable subagent descriptor is data for the Rust dispatcher to
        # validate. Preserve its raw name/value fields so the shared core, not
        # this Python DTO constructor, owns descriptor policy.
        self.name = name
        self.description = description or f"Subagent {name}"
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
    lambda func=None, *, name=None, description=None, requires_approval=False, read_only=None, return_direct=False, raw_handles=False, secret_inputs=None, unfoldable=False, unfold_strategy=None, output_schema=None, mutates=None, parallel_safe=None: (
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
                    )
                )
            ),
            dec if func is None else dec(func),
        )[-1]
    )
)
workflow = (
    lambda func=None, *, name=None, description=None, requires_approval=False, return_direct=False: (
        (
            (
                dec := (
                    lambda fn: Workflow(
                        fn,
                        name=name,
                        description=description,
                        requires_approval=requires_approval,
                        return_direct=return_direct,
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
):
    if agent is not None:
        return Subagent(
            agent_instance=agent,
            name=name,
            description=description,
            requires_approval=requires_approval,
            return_direct=return_direct,
        )
    dec = lambda fn: Subagent(
        fn,
        name=name,
        description=description,
        requires_approval=requires_approval,
        return_direct=return_direct,
    )
    return dec if func is None else dec(func)
