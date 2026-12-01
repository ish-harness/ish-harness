import asyncio, contextlib, json, math, os


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


from pathlib import Path
from types import MappingProxyType
from typing import Any, AsyncIterator, Callable, Optional, Union
from ish import _ish_core
from .types import (
    AgentResult,
    ApprovalRequired,
    ChatMessage,
    CircularDelegationError,
    RecursionDepthExceededError,
    StreamEvent,
    ToolCall,
    current_agent_chain,
    current_agent_depth,
)
from .interceptors import (
    BaseInterceptor,
    InterceptorRegistry,
    Plan,
    PlanningInterceptor,
)
from .base import BasePrimitive, EntityType, Subagent, SubagentDefinition, Tool, Workflow, tool
from .runner import Runner, _current_worker_id
from .permissions import (
    DataPlanePolicy,
    PermissionRule,
    PermissionsInterceptor,
    PermissionsManager,
)
from .async_delegation import AsyncDelegationFleet
from ish.integrations.models import ModelProvider, resolve_model
from ish.integrations.persistence import (
    EnvironmentDriftError,
    PersistenceProvider,
    capture_environment_fingerprint,
    resolve_persistence,
)
from ish.skills import (
    Skill,
    SkillRegistry,
    create_activate_skill_tool,
    create_skill_search_tool,
    create_skill_tool,
    skill_activation_transition,
)
from ish.memory import AgentsMdMemory, MemoryStore
from ish.context import Context, ContextOffloadInterceptor, context_offload_policy

DEFAULT_BASE_INSTRUCTIONS = "## Operating Guidelines\n- Deliver direct, evidence-based responses without conversational filler.\n- Invoke tool calls directly without preamble.\n- Verify facts and use available tools before making assertions.\n- Keep outputs concise, structured, and focused."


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


def _host_context_preview(value: Any) -> str:
    """Ask Rust to project JSON values; stringify only opaque host objects."""
    try:
        json.dumps({"value": value}, allow_nan=False)
    except (TypeError, ValueError):
        # Opaque host values cannot cross the JSON ABI. Their display text is
        # adapter data; truncation and prompt formatting remain Rust-owned.
        return str(value)
    return _invoke_data("context.prompt_projection", {"value": value})["value"]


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
        pinned_skills: Optional[list[str]] = None,
        interceptors: Optional[Any] = None,
        persistence: Optional[Any] = None,
        max_turns: Optional[int] = None,
        timeout: Optional[float] = None,
        permissions: Optional[Any] = None,
        planner: Union[bool, PlanningInterceptor] = False,
        planning: Optional[Union[bool, PlanningInterceptor]] = None,
        memory: Optional[Any] = None,
        context_offload: Union[bool, int, ContextOffloadInterceptor] = False,
        async_subagents: Optional[list[Any]] = None,
        require_approval: Optional[Any] = None,
        state: Optional[dict[str, Any]] = None,
        context: Optional[Context] = None,
        context_keys: Optional[list[str]] = None,
        data_plane_policy: Optional[DataPlanePolicy] = None,
        pass_by_reference: bool = False,
        max_active_skills: Optional[int] = None,
        preset: Optional[str] = None,
        auto_virtualize: bool = False,
        virtualize_threshold: int = 600,
        tombstone_observations: bool = False,
        tombstone_threshold: Optional[int] = None,
        object_table: Optional[Any] = None,
        blob_table: Optional[Any] = None,
        max_cost_usd: Optional[float] = None,
        max_total_tokens: Optional[int] = None,
        prompt_cost_per_million_tokens: Optional[float] = None,
        completion_cost_per_million_tokens: Optional[float] = None,
        cost_rate_provenance: Optional[dict[str, Any]] = None,
        on_budget_exceeded: str = "summarize_and_exit",
        enable_circuit_breaker: bool = False,
        sovereign: Optional[bool] = None,
        secret_masker: Optional[Any] = None,
        known_secrets: Optional[list[str]] = None,
        speculative_draft_model: Optional[Any] = None,
        speculative_gate: str = "read_only",
        max_depth: int = 3,
        context_compaction: str = "off",
        compaction_turn_threshold: Optional[int] = None,
        return_direct: bool = False,
        catalog_format: str = "standard",
        artifact_barrier: bool = False,
        expected_artifacts: Optional[list[str]] = None,
        max_artifact_retries: int = 2,
        guardrails: Optional[dict[str, list[dict[str, Any]]]] = None,
        async_jobs_db_path: Optional[str] = None,
        cached_prompt_cost_per_million_tokens: Optional[float] = None,
        cache_write_cost_per_million_tokens: Optional[float] = None,
        reasoning_effort: Optional[str] = None,
        context_window_tokens: Optional[int] = None,
        max_unfolded_calls: int = 32,
        structured_output_schema: Optional[dict[str, Any]] = None,
        structured_output_retries: int = 1,
        sanitize_literal_arguments: bool = False,
        native_lifecycle: Optional[Callable[[dict[str, Any]], Any]] = None,
        resolve_source_data_in_rust: Optional[bool] = None,
        skip_rust_deref: Optional[bool] = None,
        initial_source_data: Optional[dict[str, Any]] = None,
        inherited_source_data: Optional[dict[str, Any]] = None,
    ):
        for option_name, option_value in (
            ("resolve_source_data_in_rust", resolve_source_data_in_rust),
            ("skip_rust_deref", skip_rust_deref),
        ):
            if option_value is not None and not isinstance(option_value, bool):
                raise TypeError(f"{option_name} must be a bool or None")
        for data_name, data_value in (
            ("initial_source_data", initial_source_data),
            ("inherited_source_data", inherited_source_data),
        ):
            if data_value is not None and not isinstance(data_value, dict):
                raise TypeError(f"{data_name} must be a dict or None")
        _ish_core.validate_agent_config_options_py(json.dumps({
            "context_window_tokens": context_window_tokens,
            "max_unfolded_calls": max_unfolded_calls,
        }))
        self.max_unfolded_calls = max_unfolded_calls
        if not isinstance(sanitize_literal_arguments, bool):
            raise TypeError("sanitize_literal_arguments must be a bool")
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
            instructions or "",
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
            expected_artifacts or [],
            max_artifact_retries,
            guardrails or {},
        )
        self.speculative_draft_model, self.speculative_gate, self.sovereign = (
            resolve_model(speculative_draft_model)
            if isinstance(speculative_draft_model, str)
            else speculative_draft_model,
            speculative_gate,
            sovereign,
        )
        if known_secrets is not None and (
            not isinstance(known_secrets, list)
            or any(not isinstance(secret, str) for secret in known_secrets)
        ):
            raise TypeError("known_secrets must be a list of strings or None")
        self.known_secrets = None if known_secrets is None else list(known_secrets)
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
        [
            (rv is not None and (not math.isfinite(rv) or rv < 0))
            and (_ for _ in ()).throw(
                ValueError(f"{rn} must be finite and non-negative")
            )
            for rn, rv in (
                ("prompt_cost_per_million_tokens", prompt_cost_per_million_tokens),
                (
                    "completion_cost_per_million_tokens",
                    completion_cost_per_million_tokens,
                ),
                (
                    "cached_prompt_cost_per_million_tokens",
                    cached_prompt_cost_per_million_tokens,
                ),
                (
                    "cache_write_cost_per_million_tokens",
                    cache_write_cost_per_million_tokens,
                ),
            )
        ]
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
            self.require_approval,
            self.context_keys,
            self.pass_by_reference,
            self.max_active_skills,
            self._active_skills_order,
            self._skill_primitives,
            self.reasoning_effort,
        ) = (
            state or {},
            require_approval,
            list(context_keys or []),
            pass_by_reference,
            max_active_skills,
            [],
            {},
            reasoning_effort,
        )
        self.context, self.data_plane_policy, self._model = (
            Context() if self.pass_by_reference and context is None else context,
            data_plane_policy,
            resolve_model(model, reasoning_effort=reasoning_effort)
            if isinstance(model, str) or model is None
            else model,
        )
        self._owns_context = bool(self.pass_by_reference and context is None)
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
        self._skill_bound_tools = {}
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
        self.skill_registry = (
            skills
            if isinstance(skills, SkillRegistry)
            else SkillRegistry()
            if skills
            else None
        )
        (skills and (not isinstance(skills, SkillRegistry))) and [
            (self.skill_registry.register(item), self.mount_skill(item))
            if isinstance(item, Skill)
            else self.skill_registry.add_search_path(
                Path(item).parent if Path(item).is_file() else Path(item)
            )
            if isinstance(item, (str, Path))
            else None
            for item in skills
        ]
        (
            (
                sub_skills := {
                    s.name
                    for sm in self._subagent_map.values()
                    if getattr(sm, "agent_instance", None)
                    and getattr(sm.agent_instance, "skill_registry", None)
                    for s in sm.agent_instance.skill_registry.list_skills()
                }
            ),
            (
                (all_skills := self.skill_registry.list_skills()),
                (pinned := set(pinned_skills or [])),
            ),
            (
                subs_own := (
                    bool(all_skills) and all((s.name in sub_skills for s in all_skills))
                )
            ),
            [
                (
                    s.name in pinned
                    or f"/skills/{s.name}" in self.instructions
                    or f"skill:{s.name}" in self.instructions
                )
                and self.mount_skill(s)
                for s in all_skills
            ],
            [
                (
                    self.primitives.__setitem__(sk_t.name, sk_t),
                    subs_own and self._context_tool_names.add(sk_t.name),
                )
                for sk_t in [
                    create_skill_tool(self.skill_registry, self),
                    create_activate_skill_tool(self.skill_registry, self),
                    create_skill_search_tool(self.skill_registry),
                ]
            ],
            [
                (
                    (wrapped := item if isinstance(item, BasePrimitive) else Tool(item) if callable(item) else None)
                    and setattr(wrapped, "requires_skill", skill.name),
                    wrapped and self._skill_bound_tools.__setitem__(wrapped.name, wrapped),
                    wrapped and self.primitives.__setitem__(wrapped.name, wrapped),
                    wrapped and self._user_tool_names.add(wrapped.name),
                )
                for skill in all_skills
                for item in skill.tools
            ],
        ) if self.skill_registry else None
        if self.skill_registry is not None:
            catalog_prompt = self.skill_registry.get_catalog_prompt(
                max_items=40, catalog_format=self.catalog_format
            )
            self.instructions = _invoke_data(
                "skills.attach_prompt",
                {"prompt": self.instructions, "catalog_prompt": catalog_prompt},
            )["prompt"]
        self.interceptors = (
            interceptors
            if isinstance(interceptors, InterceptorRegistry)
            else InterceptorRegistry()
        )
        [
            self.interceptors.register(i)
            for i in (
                interceptors
                if isinstance(interceptors, list)
                else [interceptors]
                if isinstance(interceptors, BaseInterceptor)
                else []
            )
        ]
        (
            (
                [self.primitives.__setitem__(mt.name, mt) for mt in memory.get_tools()],
                (mb := memory.get_system_prompt_block())
                and setattr(
                    self, "instructions", f"{self.instructions}\n\n{mb}".strip()
                ),
            )
            if isinstance(memory, MemoryStore)
            else (
                mb := (
                    memory.get_system_prompt_block()
                    if isinstance(memory, AgentsMdMemory)
                    else AgentsMdMemory(file_path=str(memory)).get_system_prompt_block()
                )
            )
            and setattr(self, "instructions", f"{self.instructions}\n\n{mb}".strip())
        ) if memory else None
        (
            setattr(
                self,
                "planning_interceptor",
                active_planner
                if isinstance(active_planner, PlanningInterceptor)
                else PlanningInterceptor(),
            ),
            (pt := self.planning_interceptor.get_tool()),
            self.primitives.__setitem__(pt.name, pt),
            self.interceptors.register(self.planning_interceptor),
        ) if (active_planner := (planner or planning)) else None
        permissions and (
            setattr(
                self, "permissions_interceptor", PermissionsInterceptor(permissions)
            ),
            self.interceptors.register(self.permissions_interceptor),
        )
        self.context_offload_config = context_offload_policy(context_offload)
        async_subagents and (
            setattr(
                self,
                "async_fleet",
                AsyncDelegationFleet(
                    subagents=async_subagents, persistence_path=async_jobs_db_path
                ),
            ),
            [
                self.primitives.update({at.name: at})
                for at in self.async_fleet.get_tools()
            ],
        )
        self.persistence = (
            resolve_persistence(persistence) if persistence is not None else None
        )
        self.context is not None and self.attach_context(self.context)
        (
            self.object_table is None
            and self.context is not None
            and hasattr(self.context, "object_table")
        ) and setattr(self, "object_table", self.context.object_table)
        (
            self.blob_table is None
            and self.context is not None
            and hasattr(self.context, "blob_table")
        ) and setattr(self, "blob_table", self.context.blob_table)
        self.runner = Runner(
            model=self.model,
            primitives=self.primitives,
            interceptors=self.interceptors,
            persistence=self.persistence,
            context_offload=self.context_offload_config,
            max_turns=self.max_turns,
            require_approval=self.require_approval,
            user_tool_names=self._user_tool_names,
            context_tool_names=self._context_tool_names,
            on_source_data=self._publish_source_data
            if self.context is not None
            else None,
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
        self.context is not None and setattr(
            self.runner,
            "source_data",
            {
                **dict(self.runner.source_data),
                **{
                    e["key"]: str(self.context.get(e["key"]))
                    for e in self.context.list_entries()
                },
            },
        )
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
        (
            isinstance(s, Agent)
            and self.pass_by_reference
            and (s.context is None)
            and (self.context is not None)
        ) and (s.attach_context(self.context), setattr(s, "pass_by_reference", True))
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
        source_map = {
            k: str(e.value)
            for k, e in (self.context._entries if self.context else {}).items()
            if e.author in ("system", self.name)
            and e.value
            and k != "task"
            and k not in self._subagent_map
        }
        if hasattr(self, "runner") and getattr(self.runner, "source_data", None):
            for key, value in self.runner.source_data.items():
                if key not in source_map and key not in (
                    "task",
                    "update_plan",
                    "read_context",
                    "write_context",
                ):
                    source_map[key] = str(value)

        sub_instructions = getattr(sub_agent, "instructions", "") or ""
        source_items = [
            {"key": key, "value": value} for key, value in source_map.items()
        ]
        # The Rust helper owns key selection and the standard prompt/reference
        # contract. Python retains its host BlobTable adapter for optional
        # virtualization, then uses the same Rust-selected key set.
        rust_instructions = sub_instructions
        if getattr(self, "auto_virtualize", False) and not getattr(
            self, "pass_by_reference", False
        ):
            rust_instructions = f"{sub_instructions}\n$SOURCE_DATA"
        response = json.loads(
            _ish_core.ish_invoke_json_py(
                "subagent.task.prepare",
                json.dumps(
                    {
                        "prompt": prompt,
                        "source_data": source_items,
                        "pass_by_reference": bool(
                            getattr(self, "pass_by_reference", False)
                        ),
                        "subagent_instructions": rust_instructions,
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
        scoped_source_map = {
            key: str(value) for key, value in prepared["source_data"].items()
        }
        if sub_agent is not None and hasattr(sub_agent, "runner"):
            sub_agent.runner.inherited_source_data = MappingProxyType(scoped_source_map)
            if getattr(self.runner, "data_plane_policy", None) is not None:
                sub_agent.runner.data_plane_policy = self.runner.data_plane_policy
            if (
                getattr(self, "auto_virtualize", False)
                and getattr(self.runner, "blob_table", None) is not None
            ):
                sub_agent.runner.blob_table = self.runner.blob_table

        prepared_prompt = prepared["prompt"]
        if not scoped_source_map or getattr(self, "pass_by_reference", False):
            return prepared_prompt
        if not getattr(self, "auto_virtualize", False):
            return prepared_prompt

        missing = []
        for key, value in scoped_source_map.items():
            if any(
                marker in prompt or marker in sub_instructions
                for marker in (f"$SOURCE_DATA:{key}", "$SOURCE_DATA", "$DATA:")
            ):
                continue
            virtualization = _invoke_data(
                "subagent.task.virtualization_plan",
                {"text": value, "threshold": getattr(self, "virtualize_threshold", 600)},
            )
            if virtualization["virtualize"]:
                blob_table = getattr(self.runner, "blob_table", None) or getattr(
                    self, "blob_table", None
                )
                if blob_table is not None and hasattr(blob_table, "store"):
                    try:
                        handle = blob_table.store(value.encode("utf-8"))
                        block = _invoke_data(
                            "subagent.task.virtualized_reference",
                            {"key": key, "handle": handle, "chars": virtualization["chars"]},
                        )["text"]
                        if block not in prompt:
                            missing.append(block)
                        continue
                    except Exception:
                        pass
            block = f"[Source Data — {key}]\n{value}"
            if block not in prompt:
                missing.append(block)
        return f"{prompt}\n\n" + "\n\n".join(missing) if missing else prompt

    def _register_subagent_task_tool(self) -> None:
        portable = [
            item
            for item in self._subagent_map.values()
            if isinstance(item, SubagentDefinition)
        ]
        if portable:
            if len(portable) != len(self._subagent_map):
                raise ValueError(
                    "Portable SubagentDefinition entries cannot be mixed with callable or Agent subagents; keep the legacy subagent set intact or use only portable definitions."
                )
            if "task" in self._user_tool_names:
                raise ValueError(
                    "Portable subagents reserve the model-facing tool name 'task'"
                )
            self._native_subagents = [item.to_dict() for item in portable]
            if hasattr(self, "runner"):
                self.runner.native_subagents = self._native_subagents
            self.primitives.pop("task", None)
            return
        self._native_subagents = []
        subagent_descriptions = {
            name: getattr(agent, "description", "") or ""
            for name, agent in self._subagent_map.items()
        }
        task_schema = _invoke_data(
            "subagent.task.schema", {"subagents": subagent_descriptions, "include_description": True}
        )
        any_rd = any(
            (
                getattr(s, "return_direct", False)
                or getattr(getattr(s, "agent_instance", None), "return_direct", False)
                for s in self._subagent_map.values()
            )
        )

        @tool(
            name="task",
            description=task_schema["description"],
            return_direct=any_rd and len(self._subagent_map) == 1,
            requires_approval=any(
                getattr(s, "requires_approval", False)
                for s in self._subagent_map.values()
            ),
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
                        },
                        default=str,
                    )
                )
            )
            tname, tprompt = req["subagent_name"], req["prompt"]
            if not tname or tname not in self._subagent_map:
                return _invoke_data(
                    "subagent.task.schema",
                    {"subagents": subagent_descriptions, "unknown_name": tname},
                )["unknown_message"]
            tprompt = (
                f"{tprompt}\n\n[Context Data]:\n{req['context']}"
                if req.get("context")
                else tprompt
            )
            sub = self._subagent_map[tname]
            sub_agent = getattr(sub, "agent_instance", None)
            prep = self._build_subagent_prompt(tprompt, sub_agent=sub_agent)
            res = (
                (await sub_agent.run(prep, worker_id=_current_worker_id.get())).content
                if sub_agent is not None
                else await sub(prep)
            )
            if getattr(self, "pass_by_reference", False) and self.context is not None:
                rk = f"{tname}_report"
                self.context.set(
                    key=rk,
                    value=res,
                    author=tname,
                    description=f"Full report from {tname}",
                )
                return _invoke_data(
                    "subagent.task.format_report",
                    {"key": rk, "agent": tname, "report": res},
                )["text"]
            return res

        task_delegate.parameters_schema = json.loads(
            _ish_core.subagent_task_tool_schema_py(
                json.dumps(
                    [
                        (n, getattr(a, "description", ""))
                        for n, a in self._subagent_map.items()
                    ]
                )
            )
        )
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
                "parameters": getattr(primitive, "parameters_schema", {"type": "object", "properties": {}}),
            }
            for name, primitive in self.primitives.items()
            if getattr(primitive, "entity_type", None) != EntityType.SUBAGENT
        ]
        context_host_entries = []
        context_handle = None
        if self.context is not None:
            context_handle = self.context._handle
            context_host_entries = [
                {"key": key, "text": _host_context_preview(entry.value)}
                for key, entry in self.context._host_entries.items()
            ]
        request = {
            "agent_name": self.name,
            "instructions": self.instructions,
            "tools": tools,
            "subagents": self._native_subagents,
            "host_subagents": host_subagents,
            "context_handle": context_handle,
            "context_keys": self.context_keys,
            "context_host_entries": context_host_entries,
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
                    "max_active_skills": self.max_active_skills,
                    "max_skill_prompt_items": 40,
                    "catalog_format": self.catalog_format,
                }
            )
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
        if context is not self.context:
            self._owns_context = False
        self.context = context
        for context_tool in context.get_tools(agent_name=self.name):
            self.primitives[context_tool.name] = context_tool
            self._context_tool_names.add(context_tool.name)
        if getattr(self, "runner", None) is not None:
            self.runner.on_source_data = self._publish_source_data
            self.runner.source_data = {
                **dict(self.runner.source_data),
                **{
                    entry["key"]: str(context.get(entry["key"]))
                    for entry in context.list_entries()
                },
            }

    _publish_source_data = lambda self, tool_name, value: (
        (
            self.context is not None
            and tool_name != "task"
            and (tool_name not in self._subagent_map)
        )
        and self.context.set(key=tool_name, value=value, author=self.name),
        None,
    )[-1]

    def _ensure_open(self) -> None:
        if self._closed:
            raise RuntimeError("Agent is closed")

    def close(self) -> None:
        """Close this agent and release its internally created context, if any.

        Contexts passed to the constructor remain caller-owned and are never
        closed by the agent.
        """
        if self._closed:
            return
        self._closed = True
        if not self._owns_context or self.context is None:
            return
        for tool_name in tuple(self._context_tool_names):
            self.primitives.pop(tool_name, None)
        self._context_tool_names.clear()
        self.context = None
        self._owns_context = False

    def __enter__(self) -> "Agent":
        self._ensure_open()
        return self

    def __exit__(self, exc_type: Any, exc: Any, traceback: Any) -> None:
        self.close()

    def mount_skill(self, skill, include_content=True):
        mtools = []
        for item in skill.tools:
            w = self._skill_bound_tools.get(
                getattr(item, "name", getattr(item, "__name__", None))
            ) or (
                item
                if isinstance(item, BasePrimitive)
                else Tool(item)
                if callable(item)
                else None
            )
            if w is not None:
                setattr(w, "requires_skill", skill.name)
                self.primitives[w.name] = w
                self._user_tool_names.add(w.name)
                mtools.append(w.name)
        msubs = [
            wrapped.name
            for item in skill.subagents
            if (wrapped := self._wrap_subagent(item))
        ]
        mmem = []
        has_mem = False
        if self._subagent_map:
            self._register_subagent_task_tool()
        if skill.memory:
            if isinstance(skill.memory, MemoryStore):
                for memory_tool in skill.memory.get_tools():
                    self.primitives[memory_tool.name] = memory_tool
                    mmem.append(memory_tool.name)
                has_mem = True
            elif isinstance(skill.memory, AgentsMdMemory):
                block = skill.memory.get_system_prompt_block()
                if block:
                    self.instructions = f"{self.instructions}\n\n{block}".strip()
                    has_mem = True
        self._skill_primitives[skill.name] = (mtools, msubs, mmem)
        registered_skill = (
            self.skill_registry.get(skill.name) if self.skill_registry else None
        )
        if registered_skill is not None:
            # Persist the same activation/LRU state in Rust that backs the
            # cross-language SkillCatalog operations. The host Agent still
            # mounts Python callbacks, but Rust remains authoritative for the
            # skill's active status and capacity eviction.
            activation = self.skill_registry.activate_current(
                skill.name, self.max_active_skills
            )
            self._active_skills_order = activation.active_skills
            evicted_skills = activation.evicted
        else:
            transition = skill_activation_transition(
                self._active_skills_order, skill.name, self.max_active_skills
            )
            self._active_skills_order = transition["active_skills"]
            evicted_skills = transition["evicted"]
        for evicted_name in evicted_skills:
            self._unmount_skill_local(evicted_name)
        content = skill.read_content() if include_content else ""
        formatted = json.loads(
            _ish_core.ish_invoke_json_py(
                "skills.activation.format",
                json.dumps(
                    {
                        "name": skill.name,
                        "content": content,
                        "include_content": include_content,
                        "tools": mtools,
                        "subagents": msubs,
                        "memory": has_mem,
                    },
                    ensure_ascii=False,
                ),
            )
        )
        if not formatted.get("ok"):
            raise ValueError(formatted.get("error", "Skill activation formatting failed"))
        prompt_block = formatted["data"]["prompt_block"]
        if prompt_block and f"### Active Skill: {skill.name}" not in self.instructions:
            self.instructions = f"{self.instructions}\n\n{prompt_block}".strip()
        return formatted["data"]["confirmation"]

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

    def unmount_skill(self, skill_name: str) -> bool:
        if skill_name not in self._skill_primitives:
            return False
        self._unmount_skill_local(skill_name)
        if self.skill_registry is not None and self.skill_registry.get(skill_name) is not None:
            self._active_skills_order = self.skill_registry.deactivate_current(skill_name)
        else:
            transition = skill_activation_transition(
                self._active_skills_order,
                skill_name,
                self.max_active_skills,
                action="deactivate",
            )
            self._active_skills_order = transition["active_skills"]
        return True

    def _unmount_skill_local(self, skill_name: str) -> bool:
        if skill_name not in self._skill_primitives:
            return False
        tools, subagents, memory_tools = self._skill_primitives.pop(skill_name)
        for name in tools:
            if name not in self._skill_bound_tools:
                self.primitives.pop(name, None)
                self._user_tool_names.discard(name)
        for name in subagents:
            self.primitives.pop(name, None)
            self._subagent_map.pop(name, None)
        for name in memory_tools:
            self.primitives.pop(name, None)
        return True

    hook = property(lambda self: self.interceptors)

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
        result_type: Optional[type] = None,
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
            try:
                res = await self.runner.run(
                    agent_name=self.name,
                    system_prompt=self._assemble_instructions(),
                    user_prompt=prompt,
                    trace_id=trace_id,
                    existing_history=existing_history,
                    session_id=session_id,
                    result_type=result_type,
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
            except ApprovalRequired as exc:
                await self._persist_approval(
                    exc,
                    trace_id,
                    list(
                        getattr(exc, "history", None)
                        or getattr(self.runner, "current_history", [])
                    )
                    or existing_history
                    or [ChatMessage(role="user", content=prompt)],
                )
                raise

    async def _persist_approval(
        self,
        signal: ApprovalRequired,
        trace_id: Optional[str],
        history: list[ChatMessage],
    ) -> None:
        if not self.persistence or not hasattr(self.persistence, "save_snapshot"):
            return
        h_list = [
            m.to_dict()
            if hasattr(m, "to_dict")
            else {
                "role": getattr(m, "role", "user"),
                "content": getattr(m, "content", ""),
            }
            for m in history
        ]
        action = signal.action
        prepared = json.loads(
            _ish_core.ish_invoke_json_py(
                "approval.snapshot.prepare",
                json.dumps(
                    {
                        "snapshot_id": signal.snapshot_id,
                        "history": h_list,
                        "action": action.model_dump() if action and hasattr(action, "model_dump") else action,
                    },
                    ensure_ascii=False,
                ),
            )
        )
        if not prepared.get("ok"):
            raise ValueError(prepared.get("error", "Approval snapshot preparation failed"))
        prepared = prepared["data"]
        await self.persistence.save_snapshot(
            snapshot_id=signal.snapshot_id,
            snapshot_data=prepared["snapshot_data"],
            status=prepared["status"],
            trace_id=trace_id or "tr_default",
            history_json=json.dumps(prepared["history"]),
            pending_actions_json=json.dumps(prepared["pending_actions"]),
            environment_json=json.dumps(capture_environment_fingerprint()),
            source_data_json=json.dumps(
                dict(
                    getattr(
                        signal, "source_data", getattr(self.runner, "source_data", {})
                    )
                )
            ),
            inherited_source_data_json=json.dumps(
                dict(
                    getattr(
                        signal,
                        "inherited_source_data",
                        getattr(self.runner, "inherited_source_data", {}),
                    )
                )
            ),
            step_index=0,
        )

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
            except ApprovalRequired as exc:
                await self._persist_approval(
                    exc,
                    trace_id,
                    list(
                        getattr(exc, "history", None)
                        or getattr(self.runner, "current_history", [])
                    )
                    or existing_history
                    or [
                        ChatMessage(
                            role="system", content=self._assemble_instructions()
                        ),
                        ChatMessage(role="user", content=prompt),
                    ],
                )
                raise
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

    serve_mcp = lambda self, name=None, version=None: (
        __import__("ish.integrations.protocols.mcp", fromlist=["MCPServer"])
        .MCPServer(agent=self, name=name or self.name, version=version)
        .serve_stdio(),
        None,
    )[-1]

    async def serve_mcp_async(
        self, name: Optional[str] = None, version: Optional[str] = None
    ) -> None:
        await (
            __import__("ish.integrations.protocols.mcp", fromlist=["MCPServer"])
            .MCPServer(agent=self, name=name or self.name, version=version)
            .run_stdio()
        )

    async def delegate_fleet(
        self, tasks: dict[str, str], context: Optional[Context] = None
    ) -> dict[str, Any]:
        async def _run_s(sname: str, pr: str) -> tuple[str, Any]:
            if not (
                sub := (self._subagent_map.get(sname) or self.primitives.get(sname))
            ):
                return (sname, f"Error: Unknown subagent '{sname}'")
            if isinstance(sub, Subagent):
                if getattr(sub, "agent_instance", None):
                    return (
                        sname,
                        (
                            await sub.agent_instance.run(
                                pr, worker_id=_current_worker_id.get()
                            )
                        ).content,
                    )
                try:
                    return (sname, await sub(task=pr))
                except TypeError:
                    return (sname, await sub(pr))
            return (
                (sname, (await sub.run(pr, worker_id=_current_worker_id.get())).content)
                if isinstance(sub, Agent)
                else (sname, str(await sub(pr)))
                if callable(sub)
                else (sname, f"Error: Cannot invoke '{sname}'")
            )

        return dict(await asyncio.gather(*(_run_s(n, p) for n, p in tasks.items())))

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

    async def resume(
        self,
        snapshot_id: str,
        approved: bool = True,
        feedback: Optional[str] = None,
        verify_environment: bool = True,
        on_drift: str = "warn",
    ) -> AgentResult:
        native_logger = getattr(self.persistence, "_native", None)
        handle = getattr(native_logger, "handle", None) or getattr(
            self.persistence, "handle", None
        )
        if not handle:
            raise RuntimeError(
                "Approval resume requires a Rust-backed persistence handle."
            )
        try:
            inspection = _invoke_data(
                "approval.resume.inspect",
                {
                    "handle": handle,
                    "snapshot_id": snapshot_id,
                    "verify_environment": verify_environment,
                    "on_drift": on_drift,
                    "base_dir": ".",
                },
            )
        except RuntimeError as error:
            if f"Snapshot '{snapshot_id}' not found" in str(error):
                raise ValueError(f"Snapshot '{snapshot_id}' not found.") from error
            raise
        snap, snapshot_revision, env_warn = (
            inspection["snapshot"],
            inspection["revision"],
            inspection.get("warning"),
        )
        if inspection.get("blocked"):
            drifted = {
                path: {"expected": values[0], "current": values[1]}
                for path, values in inspection.get("drift", {}).items()
            }
            raise EnvironmentDriftError(
                f"Environmental drift: {len(drifted)} files modified.",
                drifted_files=drifted,
            )
        prepared = _invoke_data(
            "approval.resume.begin",
            {
                "handle": handle,
                "snapshot_id": snapshot_id,
                "expected_revision": snapshot_revision,
                "approved": approved,
                "feedback": feedback,
            },
        )
        snap, snapshot_revision = prepared["snapshot"], prepared["revision"]
        plan, claim_token = prepared["plan"], prepared["claim_token"]
        try:
            result = await self._continue_approval_resume(
                handle,
                snapshot_id,
                snap,
                plan,
                env_warn,
                snapshot_revision,
                claim_token,
            )
        except ApprovalRequired as exc:
            history = list(getattr(exc, "history", []) or [])
            try:
                if exc.action is not None:
                    history_payload = [
                        message.model_dump(exclude_none=True)
                        if hasattr(message, "model_dump")
                        else message.to_dict()
                        if hasattr(message, "to_dict")
                        else message
                        for message in history
                    ]
                    _invoke_data(
                        "approval.resume.settle",
                        {
                            "handle": handle,
                            "snapshot_id": snapshot_id,
                            "claim_token": claim_token,
                            "outcome": "approval_required",
                            "previous_snapshot_id": snapshot_id,
                            "next_snapshot_id": exc.snapshot_id,
                            "trace_id": plan.get("trace_id") or "tr_default",
                            "history": history_payload,
                            "action": exc.action.model_dump(exclude_none=True),
                            "source_data": dict(
                                getattr(
                                    exc,
                                    "source_data",
                                    getattr(self.runner, "source_data", {}),
                                )
                            ),
                            "inherited_source_data": dict(
                                getattr(
                                    exc,
                                    "inherited_source_data",
                                    getattr(self.runner, "inherited_source_data", {}),
                                )
                            ),
                        },
                    )
                else:
                    await self._persist_approval(exc, plan.get("trace_id"), history)
                    _invoke_data(
                        "approval.resume.settle",
                        {
                            "handle": handle,
                            "snapshot_id": snapshot_id,
                            "claim_token": claim_token,
                            "outcome": "completed",
                        },
                    )
            except BaseException:
                try:
                    _invoke_data(
                        "approval.resume.settle",
                        {
                            "handle": handle,
                            "snapshot_id": snapshot_id,
                            "claim_token": claim_token,
                            "outcome": "failed",
                        },
                    )
                except BaseException:
                    pass
                raise
            raise
        except BaseException:
            try:
                _invoke_data(
                    "approval.resume.settle",
                    {
                        "handle": handle,
                        "snapshot_id": snapshot_id,
                        "claim_token": claim_token,
                        "outcome": "failed",
                    },
                )
            except BaseException:
                pass
            raise
        settled = _invoke_data(
            "approval.resume.settle",
            {
                "handle": handle,
                "snapshot_id": snapshot_id,
                "claim_token": claim_token,
                "outcome": "completed",
            },
        )
        if not settled.get("settled"):
            raise RuntimeError("Could not finalize approval resume claim")
        return result

    async def _continue_approval_resume(
        self,
        handle: str,
        snapshot_id: str,
        snap: dict[str, Any],
        plan: dict[str, Any],
        env_warn: Optional[str],
        snapshot_revision: int,
        claim_token: str,
    ) -> AgentResult:
        tr_id = plan["trace_id"]
        self.runner.source_data, self.runner.inherited_source_data = (
            json.loads(snap.get("source_data_json") or "{}"),
            json.loads(snap.get("inherited_source_data_json") or "{}"),
        )
        action_results = []
        for pa in plan["actions"]:
            act = ToolCall(id=pa["id"], name=pa["name"], arguments=pa["arguments"])
            if dispatcher := self.runner._wrapped_tools().get(act.name):
                dispatcher.approval_granted = True
                if hasattr(self.persistence, "execute_transactional_side_effect_sync"):
                    content = str(
                        await asyncio.to_thread(
                            self.persistence.execute_transactional_side_effect_sync,
                            intent_id=pa["intent_id"],
                            step_id=act.id,
                            idempotency_key=pa["idempotency_key"],
                            tool_name=act.name,
                            arguments=act.arguments,
                            capability_tier="Neither",
                            execute_fn=lambda a: dispatcher(**a),
                        )
                    )
                elif hasattr(self.persistence, "execute_transactional_side_effect"):

                    async def _exec(a: dict[str, Any]) -> str:
                        return str(await asyncio.to_thread(dispatcher, **a))

                    content = str(
                        await self.persistence.execute_transactional_side_effect(
                            intent_id=pa["intent_id"],
                            step_id=act.id,
                            idempotency_key=pa["idempotency_key"],
                            tool_name=act.name,
                            arguments=act.arguments,
                            capability_tier="Neither",
                            execute_fn=_exec,
                        )
                    )
                else:
                    content = str(await asyncio.to_thread(dispatcher, **act.arguments))
                action_results.append(
                    {"id": act.id, "content": content}
                )
        history_data = _invoke_data(
            "approval.resume.history",
            {
                "history": plan.get("history", []),
                "warning": env_warn,
                "actions": plan.get("actions", []),
                "action_results": action_results,
            },
        )
        hist = [ChatMessage(**message) for message in history_data["history"]]
        save_result = _invoke_data(
            "approval.resume.save_progress",
            {
                "handle": handle,
                "snapshot_id": snapshot_id,
                "expected_revision": snapshot_revision,
                "claim_token": claim_token,
                "approved": plan.get("approved", True),
                "history": [message.model_dump(exclude_none=True) for message in hist],
            },
        )
        if not save_result.get("saved", False):
            raise RuntimeError(
                "Approval snapshot changed or claim ownership was lost during resume."
            )
        return await self.runner.run(
            agent_name=self.name,
            system_prompt=self._assemble_instructions(),
            user_prompt="",
            trace_id=tr_id,
            existing_history=hist,
        )


class RemoteAgent:
    __init__ = lambda self, url, name=None, api_key=None, timeout=60.0: (
        (
            setattr(self, "url", url.rstrip("/")),
            setattr(self, "name", name or "remote_agent"),
            setattr(self, "api_key", api_key),
            setattr(self, "timeout", timeout),
        ),
        None,
    )[-1]

    async def __call__(self, task: str) -> str:
        return (await self.run(task)).content

    async def run(self, prompt: str) -> AgentResult:
        request = json.dumps(
            {"url": self.url, "prompt": prompt, "api_key": self.api_key, "timeout": self.timeout},
            separators=(",", ":"),
        )
        envelope = json.loads(
            await asyncio.to_thread(_ish_core.ish_invoke_json_py, "remote_agent.run", request)
        )
        if not envelope.get("ok"):
            raise RuntimeError(envelope.get("error", "RemoteAgent request failed"))
        data = envelope["data"]["result"]
        return AgentResult(
            trace_id=data.get("trace_id", ""),
            content=data.get("content", ""),
            history=data.get("history", []),
            tool_calls_count=data.get("tool_calls_count", 0),
            duration_ms=data.get("duration_ms", 0.0),
        )
