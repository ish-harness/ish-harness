import asyncio, contextlib, inspect, json, os


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


from typing import Any, AsyncIterator, Callable, Optional, Union
from ish import _ish_core
from .types import (
    AgentResult,
    ChatMessage,
    CircularDelegationError,
    RecursionDepthExceededError,
    StreamEvent,
    current_agent_chain,
    current_agent_depth,
)
from .base import BasePrimitive, EntityType, Subagent, SubagentDefinition, Tool, Workflow, tool
from .runner import Runner, _current_worker_id
from .permissions import (
    DataPlanePolicy,
)
from ish.integrations.models import ModelProvider, resolve_model
from ish.integrations.persistence import PersistenceProvider, resolve_persistence
from ish.skills import (
    SkillRegistry,
)
from ish.context import Context

def _invoke_data(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
    envelope = json.loads(
        _ish_core.ish_invoke_json_py(operation, json.dumps(payload))
    )
    if not isinstance(envelope, dict) or not envelope.get("ok"):
        error = envelope.get("error", "Rust operation failed") if isinstance(envelope, dict) else "Invalid Rust operation envelope"
        raise RuntimeError(f"{operation}: {error}")
    data = envelope.get("data")
    if not isinstance(data, dict):
        raise RuntimeError(f"{operation}: response data must be an object")
    return data


def _accepts_host_context(callback: Any) -> bool:
    """Whether a host callback accepts the optional context DTO field."""
    try:
        parameters = inspect.signature(callback).parameters.values()
    except (TypeError, ValueError):
        return False
    return any(
        parameter.name == "context"
        or parameter.kind is inspect.Parameter.VAR_KEYWORD
        for parameter in parameters
    )


class Agent:
    def __init__(
        self,
        name: str = "agent",
        model: Union[str, ModelProvider, None] = None,
        instructions: Optional[str] = None,
        tools: Optional[list[Any]] = None,
        subagents: Optional[list[Any]] = None,
        workflows: Optional[list[Any]] = None,
        skills: Optional[Any] = None,
        persistence: Optional[Any] = None,
        max_turns: Optional[int] = None,
        timeout: Optional[float] = None,
        context_offload: Optional[Union[bool, int, dict[str, Any]]] = None,
        state: Optional[dict[str, Any]] = None,
        context: Optional[Context] = None,
        context_keys: Optional[list[str]] = None,
        data_plane_policy: Optional[DataPlanePolicy] = None,
        pass_by_reference: Optional[bool] = None,
        max_active_skills: Optional[int] = None,
        preset: Optional[str] = None,
        auto_virtualize: Optional[bool] = None,
        virtualize_threshold: Optional[int] = None,
        tombstone_observations: Optional[bool] = None,
        tombstone_threshold: Optional[int] = None,
        object_table: Optional[Any] = None,
        blob_table: Optional[Any] = None,
        max_cost_usd: Optional[float] = None,
        max_total_tokens: Optional[int] = None,
        prompt_cost_per_million_tokens: Optional[float] = None,
        completion_cost_per_million_tokens: Optional[float] = None,
        cost_rate_provenance: Optional[dict[str, Any]] = None,
        on_budget_exceeded: Optional[str] = None,
        enable_circuit_breaker: Optional[bool] = None,
        sovereign: Optional[bool] = None,
        secret_masker: Optional[Any] = None,
        known_secrets: Optional[list[str]] = None,
        speculative_draft_model: Optional[Any] = None,
        speculative_gate: Optional[str] = None,
        max_depth: int = 3,
        context_compaction: Optional[bool] = None,
        compaction_turn_threshold: Optional[int] = None,
        return_direct: Optional[bool] = None,
        catalog_format: Optional[str] = None,
        artifact_barrier: Optional[bool] = None,
        expected_artifacts: Optional[list[str]] = None,
        max_artifact_retries: Optional[int] = None,
        guardrails: Optional[dict[str, list[dict[str, Any]]]] = None,
        cached_prompt_cost_per_million_tokens: Optional[float] = None,
        cache_write_cost_per_million_tokens: Optional[float] = None,
        reasoning_effort: Optional[str] = None,
        context_window_tokens: Optional[int] = None,
        max_unfolded_calls: Optional[int] = None,
        structured_output_schema: Optional[dict[str, Any]] = None,
        structured_output_retries: Optional[int] = None,
        sanitize_literal_arguments: Optional[bool] = None,
        native_lifecycle: Optional[Callable[[dict[str, Any]], Any]] = None,
        resolve_source_data_in_rust: Optional[bool] = None,
        skip_rust_deref: Optional[bool] = None,
        initial_source_data: Optional[dict[str, Any]] = None,
        inherited_source_data: Optional[dict[str, Any]] = None,
    ):
        _ish_core.validate_agent_config_options_py(json.dumps({
            "context_window_tokens": context_window_tokens,
            "max_unfolded_calls": max_unfolded_calls,
        }))
        self.max_unfolded_calls = max_unfolded_calls
        self.sanitize_literal_arguments = sanitize_literal_arguments
        self.structured_output_schema, self.structured_output_retries = (
            structured_output_schema,
            structured_output_retries,
        )
        if native_lifecycle is not None and not callable(native_lifecycle):
            raise TypeError("native_lifecycle must be callable or None")
        self.native_lifecycle = native_lifecycle
        (
            self.name,
            self.instructions,
            self.preset,
            self.max_depth,
            self.context_compaction,
            self.compaction_turn_threshold,
        ) = (
            name,
            instructions,
            preset,
            max_depth,
            context_compaction,
            compaction_turn_threshold,
        )
        (
            self.return_direct,
            self.catalog_format,
            self.artifact_barrier,
            self.expected_artifacts,
            self.max_artifact_retries,
            self.guardrails,
        ) = (
            return_direct,
            catalog_format,
            artifact_barrier,
            expected_artifacts,
            max_artifact_retries,
            guardrails,
        )
        self.speculative_draft_model, self.speculative_gate, self.sovereign = (
            resolve_model(speculative_draft_model)
            if isinstance(speculative_draft_model, str)
            else speculative_draft_model,
            speculative_gate,
            sovereign,
        )
        self.known_secrets = known_secrets
        self.timeout = timeout
        (
            self.max_turns,
            self.auto_virtualize,
            self.virtualize_threshold,
            self.tombstone_observations,
            self.tombstone_threshold,
        ) = (
            max_turns,
            auto_virtualize,
            virtualize_threshold,
            tombstone_observations,
            tombstone_threshold,
        )
        (
            self.object_table,
            self.blob_table,
            self.max_cost_usd,
            self.max_total_tokens,
            self.on_budget_exceeded,
            self.enable_circuit_breaker,
            self.secret_masker,
            self.cost_rate_provenance,
        ) = (
            object_table,
            blob_table,
            max_cost_usd,
            max_total_tokens,
            on_budget_exceeded,
            enable_circuit_breaker,
            secret_masker,
            cost_rate_provenance,
        )
        (
            self.prompt_cost_per_million_tokens,
            self.completion_cost_per_million_tokens,
            self.cached_prompt_cost_per_million_tokens,
            self.cache_write_cost_per_million_tokens,
        ) = (
            prompt_cost_per_million_tokens,
            completion_cost_per_million_tokens,
            cached_prompt_cost_per_million_tokens,
            cache_write_cost_per_million_tokens,
        )
        (
            self.state,
            self.context_keys,
            self.pass_by_reference,
            self.max_active_skills,
            self.reasoning_effort,
        ) = (
            state or {},
            list(context_keys or []),
            pass_by_reference,
            max_active_skills,
            reasoning_effort,
        )
        self.context, self.data_plane_policy, self._model = (
            context,
            data_plane_policy,
            resolve_model(model, reasoning_effort=reasoning_effort)
            if isinstance(model, str) or model is None
            else model,
        )
        self._closed = False
        (
            reasoning_effort is not None and hasattr(self._model, "reasoning_effort")
        ) and setattr(self._model, "reasoning_effort", reasoning_effort)
        (
            self.primitives,
            self._user_tool_names,
            self._context_tool_names,
            self._subagent_map,
        ) = ({}, set(), set(), {})
        self._native_subagents = []
        [self._wrap_tool(t) for t in tools or []]
        [self._wrap_subagent(s) for s in subagents or []]
        self._subagent_map and self._register_subagent_task_tool()
        for w in workflows or []:
            (
                wrap := (
                    w
                    if isinstance(w, BasePrimitive)
                    else Workflow(w)
                    if callable(w)
                    else None
                )
            ) and self.primitives.update({wrap.name: wrap})
        self.skill_registry = skills if isinstance(skills, SkillRegistry) else None
        if self.skill_registry is not None:
            # Skill descriptors and activation policy come from the shared Rust
            # catalog; these callbacks only bridge each descriptor to its ABI operation.
            for skill_tool in self.skill_registry.agent_tools(self.max_active_skills):
                self._wrap_tool(skill_tool)
            catalog_prompt = self.skill_registry.get_catalog_prompt(
                catalog_format=self.catalog_format
            )
            self.instructions = _invoke_data(
                "skills.attach_prompt",
                {"prompt": self.instructions, "catalog_prompt": catalog_prompt},
            )["prompt"]
        self.context_offload_config = context_offload
        self.persistence = (
            resolve_persistence(persistence) if persistence is not None else None
        )
        self.context is not None and self.attach_context(self.context)
        self.runner = Runner(
            model=self.model,
            primitives=self.primitives,
            persistence=self.persistence,
            context_store=self.context._native if self.context is not None else None,
            context_offload=self.context_offload_config,
            max_turns=self.max_turns,
            user_tool_names=self._user_tool_names,
            context_tool_names=self._context_tool_names,
            data_plane_policy=self.data_plane_policy,
            auto_virtualize=self.auto_virtualize,
            virtualize_threshold=self.virtualize_threshold,
            tombstone_observations=self.tombstone_observations,
            tombstone_threshold=self.tombstone_threshold,
            object_table=self.object_table,
            blob_table=self.blob_table,
            max_cost_usd=self.max_cost_usd,
            max_total_tokens=self.max_total_tokens,
            prompt_cost_per_million_tokens=self.prompt_cost_per_million_tokens,
            completion_cost_per_million_tokens=self.completion_cost_per_million_tokens,
            cached_prompt_cost_per_million_tokens=self.cached_prompt_cost_per_million_tokens,
            cache_write_cost_per_million_tokens=self.cache_write_cost_per_million_tokens,
            cost_rate_provenance=self.cost_rate_provenance,
            on_budget_exceeded=self.on_budget_exceeded,
            enable_circuit_breaker=self.enable_circuit_breaker,
            secret_masker=self.secret_masker,
            known_secrets=self.known_secrets,
            speculative_draft_model=self.speculative_draft_model,
            speculative_gate=self.speculative_gate,
            context_compaction=self.context_compaction,
            compaction_turn_threshold=self.compaction_turn_threshold,
            context_window_tokens=context_window_tokens,
            timeout=self.timeout,
            structured_output_schema=self.structured_output_schema,
            structured_output_retries=self.structured_output_retries,
            max_unfolded_calls=self.max_unfolded_calls,
            sanitize_literal_arguments=self.sanitize_literal_arguments,
            native_lifecycle=self.native_lifecycle,
            resolve_source_data_in_rust=resolve_source_data_in_rust,
            skip_rust_deref=skip_rust_deref,
            return_direct=self.return_direct,
            artifact_barrier=self.artifact_barrier,
            expected_artifacts=self.expected_artifacts,
            max_artifact_retries=self.max_artifact_retries,
            guardrails=self.guardrails,
            native_subagents=self._native_subagents,
            max_depth=self.max_depth,
            pass_by_reference=self.pass_by_reference,
            preset=self.preset,
            sovereign=self.sovereign,
        )
        self.runner.skill_catalog = self.skill_registry
        initial_source_data and setattr(
            self.runner,
            "source_data",
            {**dict(self.runner.source_data), **initial_source_data},
        )
        inherited_source_data and setattr(
            self.runner,
            "inherited_source_data",
            {**dict(self.runner.inherited_source_data), **inherited_source_data},
        )

    def _wrap_tool(self, t: Any) -> Optional[BasePrimitive]:
        if w := (
            t if isinstance(t, BasePrimitive) else Tool(t) if callable(t) else None
        ):
            _ish_core.validate_tool_names_py(
                json.dumps([*sorted(self._user_tool_names), w.name])
            )
            self.primitives[w.name] = w
            self._user_tool_names.add(w.name)
            return w
        return None

    def _wrap_subagent(self, s: Any) -> Optional[BasePrimitive]:
        if isinstance(s, SubagentDefinition):
            w = s
        elif isinstance(s, Agent):
            w = Subagent(agent_instance=s)
        elif isinstance(s, BasePrimitive):
            w = s
        elif callable(s):
            w = Subagent(s)
        else:
            return None
        w._parent_agent = self
        self.primitives[w.name] = w
        self._subagent_map[w.name] = w
        return w

    _build_subagent_prompt = lambda self, prompt, sub_agent=None: (
        self._build_subagent_prompt_for_context(prompt, sub_agent)
    )

    def _build_subagent_prompt_for_context(
        self, prompt: str, sub_agent: Optional[Any]
    ) -> str:
        sub_instructions = getattr(sub_agent, "instructions", None)
        source_items = [
            {"key": key, "value": value}
            for key, value in self.runner.source_data.items()
        ]
        response = json.loads(
            _ish_core.ish_invoke_json_py(
                "subagent.task.prepare",
                json.dumps(
                    {
                        "prompt": prompt,
                        "source_data": source_items,
                        "pass_by_reference": getattr(self, "pass_by_reference", None),
                        "subagent_instructions": sub_instructions,
                    },
                    ensure_ascii=False,
                ),
            )
        )
        if not response.get("ok"):
            raise ValueError(
                response.get("error", "Rust subagent task preparation failed")
            )
        prepared = response["data"]
        if sub_agent is not None and hasattr(sub_agent, "runner"):
            # Rust selects this source-data projection. The assignment is a
            # host callback bridge so the child runner can resolve references.
            sub_agent.runner.inherited_source_data = prepared["source_data"]
        return prepared["prompt"]

    def _register_subagent_task_tool(self) -> None:
        portable = [
            item
            for item in self._subagent_map.values()
            if isinstance(item, SubagentDefinition)
        ]
        self._native_subagents = [item.to_dict() for item in portable]
        if hasattr(self, "runner"):
            self.runner.native_subagents = self._native_subagents

        host_entries = {
            name: item
            for name, item in self._subagent_map.items()
            if not isinstance(item, SubagentDefinition)
        }
        if not host_entries:
            self.primitives.pop("task", None)
            return
        subagent_descriptions = {
            name: getattr(agent, "description", None) or ""
            for name, agent in host_entries.items()
        }
        host_subagents = [
            {
                "name": name,
                "description": description,
                "return_direct": getattr(host_entries[name], "return_direct", False),
                "requires_approval": getattr(host_entries[name], "requires_approval", False),
            }
            for name, description in subagent_descriptions.items()
        ]
        task_schema = _invoke_data(
            "subagent.task.schema",
            {"host_subagents": host_subagents, "include_description": True},
        )
        @tool(
            name="task",
            description=task_schema["description"],
            requires_approval=task_schema["tool"]["requires_approval"],
            return_direct=task_schema["tool"]["return_direct"],
            raw_handles=True,
        )
        async def task_delegate(
            subagent_name: Optional[str] = None,
            prompt: Optional[str] = None,
            context: Optional[str] = None,
            **extra: Any,
        ) -> str:
            req = json.loads(
                _ish_core.normalize_subagent_task_arguments_py(
                    json.dumps(
                        {
                            "subagent_name": subagent_name,
                            "prompt": prompt,
                            "context": context,
                            **extra,
                        }
                    )
                )
            )
            tname, tprompt = req["subagent_name"], req["prompt"]
            if not tname or tname not in self._subagent_map:
                return _invoke_data(
                    "subagent.task.schema",
                    {"subagents": subagent_descriptions, "unknown_name": tname},
                )["unknown_message"]
            sub = self._subagent_map[tname]
            sub_agent = getattr(sub, "agent_instance", None)
            prep = self._build_subagent_prompt(tprompt, sub_agent=sub_agent)
            res = (
                (await sub_agent.run(prep, worker_id=_current_worker_id.get())).content
                if sub_agent is not None
                else await sub(prep, context=req["context"])
                if req.get("context") and _accepts_host_context(getattr(sub, "func", sub))
                else await sub(prep)
            )
            return res

        task_delegate.parameters_schema = task_schema["parameters"]
        self.primitives["task"] = task_delegate

    def _assemble_instructions(self) -> str:
        host_subagents = [
            {"name": name, "description": getattr(subagent, "description", "") or ""}
            for name, subagent in self._subagent_map.items()
            if not isinstance(subagent, SubagentDefinition)
        ]
        tools = [
            {
                "name": name,
                "description": getattr(primitive, "description", "") or "",
                **(
                    {"parameters": primitive.parameters_schema}
                    if getattr(primitive, "parameters_schema", None) is not None
                    else {}
                ),
            }
            for name, primitive in self.primitives.items()
            if getattr(primitive, "entity_type", None) != EntityType.SUBAGENT
        ]
        context_handle = None
        if self.context is not None:
            context_handle = self.context._handle
        request = {
            "agent_name": self.name,
            "instructions": self.instructions,
            "tools": tools,
            "subagents": self._native_subagents,
            "host_subagents": host_subagents,
            "context_handle": context_handle,
            "context_keys": self.context_keys,
            "context_storage_dir": (
                str(self.context.storage_dir)
                if self.context is not None and self.context.storage_dir
                else None
            ),
        }
        if self.skill_registry is not None:
            request.update(
                {
                    "skill_catalog_handle": self.skill_registry._handle,
                }
            )
            if self.max_active_skills is not None:
                request["max_active_skills"] = self.max_active_skills
            if self.catalog_format is not None:
                request["catalog_format"] = self.catalog_format
        planned = _invoke_data("agent.request.plan", request)
        planned_names = [
            item.get("name")
            for item in planned.get("tools", [])
            if isinstance(item, dict) and isinstance(item.get("name"), str)
        ]
        # Use Rust's precedence and order while preserving each host primitive's
        # callback object for execution.
        ordered = {name: self.primitives[name] for name in planned_names if name in self.primitives}
        ordered.update(
            (name, primitive)
            for name, primitive in self.primitives.items()
            if name not in ordered
        )
        self.primitives.clear()
        self.primitives.update(ordered)
        return planned["system_prompt"]

    def attach_context(self, context: Context) -> None:
        self.context = context
        for context_tool in context.get_tools(agent_name=self.name):
            self.primitives[context_tool.name] = context_tool
            self._context_tool_names.add(context_tool.name)

    def _ensure_open(self) -> None:
        if self._closed:
            raise RuntimeError("Agent is closed")

    def close(self) -> None:
        """Mark the host wrapper closed without taking ownership of Context."""
        if self._closed:
            return
        self._closed = True

    def __enter__(self) -> "Agent":
        self._ensure_open()
        return self

    def __exit__(self, exc_type: Any, exc: Any, traceback: Any) -> None:
        self.close()

    model = property(
        lambda self: self._model,
        lambda self, value: (
            setattr(
                self,
                "_model",
                resolve_model(value) if isinstance(value, str) else value,
            ),
            getattr(self, "runner", None) is not None
            and setattr(self.runner, "model", self._model),
            None,
        )[-1],
    )


    @contextlib.asynccontextmanager
    async def _depth_guard(self):
        cdepth, cchain = (current_agent_depth.get(), current_agent_chain.get())
        response = json.loads(
            _ish_core.ish_invoke_json_py(
                "subagent.guard.check",
                json.dumps(
                    {
                        "target_agent": self.name,
                        "depth": cdepth,
                        "chain": list(cchain),
                        "max_depth": self.max_depth,
                    }
                ),
            )
        )
        if not response.get("ok"):
            raise ValueError(
                response.get("error", "Rust subagent recursion guard failed")
            )
        decision = response["data"]
        if not decision["allowed"]:
            if decision["reason"] == "cycle":
                raise CircularDelegationError(
                    target_agent=self.name, chain=tuple(decision["chain"])
                )
            raise RecursionDepthExceededError(
                depth=decision["depth"],
                max_depth=decision["max_depth"],
                chain=tuple(decision["chain"]),
            )
        d_tok, c_tok = (
            current_agent_depth.set(decision["depth"]),
            current_agent_chain.set(tuple(decision["chain"])),
        )
        try:
            yield
        finally:
            for var, tok, prev in (
                (current_agent_depth, d_tok, cdepth),
                (current_agent_chain, c_tok, cchain),
            ):
                _tc(lambda: var.reset(tok), lambda _e: var.set(prev), ValueError)

    async def run(
        self,
        prompt: str,
        trace_id: Optional[str] = None,
        existing_history: Optional[list[ChatMessage]] = None,
        session_id: Optional[str] = None,
        expected_artifacts: Optional[list[str]] = None,
        artifact_barrier: Optional[bool] = None,
        checkpoint_run_id: Optional[str] = None,
        resume_checkpoint: bool = False,
        execution_fingerprint: Optional[str] = None,
        trace_context: Optional[dict[str, Any]] = None,
        worker_id: Optional[int] = None,
        approved_actions: Optional[list[dict[str, Any]]] = None,
        structured_output_schema: Optional[dict[str, Any]] = None,
        structured_output_retries: Optional[int] = None,
        timeout: Optional[float] = None,
        known_secrets: Optional[list[str]] = None,
    ) -> AgentResult:
        self._ensure_open()
        bind_loop = getattr(self.persistence, "_bind_asyncio_loop", None)
        if callable(bind_loop):
            bind_loop(asyncio.get_running_loop())
        parent_trace_id, _ = self.runner._prepare_trace_context(trace_context)
        trace_id = parent_trace_id or trace_id
        async with self._depth_guard():
            res = await self.runner.run(
                agent_name=self.name,
                system_prompt=self._assemble_instructions(),
                user_prompt=prompt,
                trace_id=trace_id,
                existing_history=existing_history,
                session_id=session_id,
                expected_artifacts=expected_artifacts,
                artifact_barrier=artifact_barrier,
                checkpoint_run_id=checkpoint_run_id,
                resume_checkpoint=resume_checkpoint,
                execution_fingerprint=execution_fingerprint,
                trace_context=trace_context,
                worker_id=worker_id,
                approved_actions=approved_actions,
                structured_output_schema=structured_output_schema,
                structured_output_retries=structured_output_retries,
                timeout=timeout,
                known_secrets=known_secrets,
            )
            self.last_history = res.history
            return res


    async def __call__(self, prompt: str, **kwargs: Any) -> Any:
        return await self.run(prompt, **kwargs)

    async def stream(
        self,
        prompt: str,
        trace_id: Optional[str] = None,
        existing_history: Optional[list[ChatMessage]] = None,
        session_id: Optional[str] = None,
        expected_artifacts: Optional[list[str]] = None,
        artifact_barrier: Optional[bool] = None,
        checkpoint_run_id: Optional[str] = None,
        resume_checkpoint: bool = False,
        execution_fingerprint: Optional[str] = None,
        trace_context: Optional[dict[str, Any]] = None,
        worker_id: Optional[int] = None,
        known_secrets: Optional[list[str]] = None,
    ) -> AsyncIterator[StreamEvent]:
        self._ensure_open()
        bind_loop = getattr(self.persistence, "_bind_asyncio_loop", None)
        if callable(bind_loop):
            bind_loop(asyncio.get_running_loop())
        parent_trace_id, _ = self.runner._prepare_trace_context(trace_context)
        trace_id = parent_trace_id or trace_id
        async with self._depth_guard():
            runner_stream, stream_completed = (
                self.runner.stream(
                    agent_name=self.name,
                    system_prompt=self._assemble_instructions(),
                    user_prompt=prompt,
                    trace_id=trace_id,
                    existing_history=existing_history,
                    session_id=session_id,
                    expected_artifacts=expected_artifacts,
                    artifact_barrier=artifact_barrier,
                    checkpoint_run_id=checkpoint_run_id,
                    resume_checkpoint=resume_checkpoint,
                    execution_fingerprint=execution_fingerprint,
                    trace_context=trace_context,
                    worker_id=worker_id,
                    known_secrets=known_secrets,
                ),
                False,
            )
            try:
                async for ev in runner_stream:
                    yield ev
                stream_completed = True
            finally:
                if not stream_completed:
                    await runner_stream.aclose()
            self.last_history = list(self.runner.current_history)

    async def stream_sse(
        self,
        prompt: str,
        trace_id: Optional[str] = None,
        session_id: Optional[str] = None,
    ) -> AsyncIterator[str]:
        async for ev in self.stream(
            prompt=prompt, trace_id=trace_id, session_id=session_id
        ):
            yield ev.to_sse()

    async def run_stream(self, *args: Any, **kwargs: Any) -> AsyncIterator[StreamEvent]:
        async for ev in self.stream(*args, **kwargs):
            yield ev

    async def get_resume_claim(self, snapshot_id: str) -> Optional[dict[str, Any]]:
        (
            getter := getattr(self.persistence, "get_approval_resume_claim", None)
        ) is None and (_ for _ in ()).throw(
            RuntimeError("Approval claim inspection requires Rust SQLite persistence.")
        )
        return await getter(snapshot_id)

    async def reconcile_resume(
        self,
        snapshot_id: str,
        resolution: str,
        *,
        process_stopped: bool = False,
        safe_to_retry: bool = False,
    ) -> bool:
        (
            reconcile := getattr(self.persistence, "reconcile_approval_resume", None)
        ) is None and (_ for _ in ()).throw(
            RuntimeError(
                "Approval claim reconciliation requires Rust SQLite persistence."
            )
        )
        return await reconcile(
            snapshot_id,
            resolution,
            process_stopped=process_stopped,
            safe_to_retry=safe_to_retry,
        )




class RemoteAgent:
    __init__ = lambda self, url, api_key=None, timeout=None: (
        (
            setattr(self, "url", url),
            setattr(self, "api_key", api_key),
            setattr(self, "timeout", timeout),
        ),
        None,
    )[-1]

    async def run(self, prompt: str) -> AgentResult:
        request = {"url": self.url, "prompt": prompt}
        if self.api_key is not None:
            request["api_key"] = self.api_key
        if self.timeout is not None:
            request["timeout"] = self.timeout
        data = (await asyncio.to_thread(_invoke_data, "remote_agent.run", request))["result"]
        return AgentResult(
            trace_id=data.get("trace_id", ""),
            content=data.get("content", ""),
            history=data.get("history", []),
            tool_calls_count=data.get("tool_calls_count", 0),
            duration_ms=data.get("duration_ms", 0.0),
        )
