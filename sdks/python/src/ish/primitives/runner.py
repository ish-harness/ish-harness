import asyncio, inspect, json, math, os, threading, time


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


def _w(cm, fn):
    with cm:
        return fn()


def _override_provider_timeout(config, timeout):
    if not isinstance(config, dict):
        return config
    # Rust's model policy treats a request timeout as an override for a single
    # provider. Cascade members keep their own configured timeouts.
    if "providers" not in config and ("provider" in config or "model" in config):
        return {**config, "timeout": timeout}
    if not config:
        return {"timeout": timeout}
    return config


from concurrent.futures import ThreadPoolExecutor, TimeoutError as FutureTimeoutError
from contextvars import ContextVar, copy_context
from types import MappingProxyType
from typing import Any, AsyncIterator, Callable, Optional
from ish import _ish_core
from ish.context import BlobTable
from .base import _normalize_tool_execution_metadata, _provider_json_schema
from .types import (
    AgentResult,
    ApprovalRequired,
    ChatMessage,
    EntityType,
    LifecycleContext,
    StreamEvent,
    ToolCall,
)

_current_worker_id: ContextVar[Optional[int]] = ContextVar(
    "_current_worker_id", default=None
)
_current_approved_actions: ContextVar[list[dict[str, Any]]] = ContextVar(
    "_current_approved_actions", default=[]
)
_current_callback_loop: ContextVar[Optional[asyncio.AbstractEventLoop]] = ContextVar(
    "_current_callback_loop", default=None
)
_current_native_cancellation: ContextVar[Optional[Any]] = ContextVar(
    "_current_native_cancellation", default=None
)
_current_runner_agent_names: ContextVar[Optional[dict[int, str]]] = ContextVar(
    "_current_runner_agent_names", default=None
)
_current_runner_histories: ContextVar[Optional[dict[int, list[ChatMessage]]]] = (
    ContextVar("_current_runner_histories", default=None)
)
_current_register_state: ContextVar[
    Optional[
        dict[
            int,
            tuple[
                dict[Optional[int], dict[str, Any]], dict[Optional[int], dict[str, Any]]
            ],
        ]
    ]
] = ContextVar("_current_register_state", default=None)
_current_native_model_details: ContextVar[Optional[list[dict[str, Any]]]] = ContextVar(
    "_current_native_model_details", default=None
)
_inside_native_tool_callback: ContextVar[bool] = ContextVar(
    "_inside_native_tool_callback", default=False
)
_NATIVE_RUNNER_CACHE_LIMIT, _REGISTER_STATE_LOCK = (4, threading.RLock())
async def _await_result(
    awaitable: Any, completed: Optional[threading.Event] = None
) -> Any:
    try:
        return await awaitable
    finally:
        completed is not None and completed.set()


def _run_python_awaitable(awaitable: Any) -> Any:
    try:
        current_loop = asyncio.get_running_loop()
    except RuntimeError:
        current_loop = None
    callback_loop, owner = (
        current_loop or _current_callback_loop.get(),
        getattr(awaitable, "get_loop", None),
    )
    if callable(owner):
        try:
            callback_loop = owner()
        except RuntimeError:
            pass
    if callback_loop is not None and callback_loop.is_running():
        (
            inspect.iscoroutine(awaitable) and awaitable.close(),
            (_ for _ in ()).throw(
                RuntimeError(
                    "Cannot synchronously wait for an async Python callback on its running event-loop thread; use the async Agent API"
                )
            ),
        ) if current_loop is callback_loop else None
        completed = threading.Event()
        future = asyncio.run_coroutine_threadsafe(
            _await_result(awaitable, completed), callback_loop
        )
        cancellation = _current_native_cancellation.get()
        try:
            while True:
                try:
                    return future.result(timeout=0.05)
                except FutureTimeoutError:
                    if cancellation is not None and cancellation.is_cancelled():
                        future.cancel()
                        while not completed.wait(0.05) and callback_loop.is_running():
                            pass
                        raise asyncio.CancelledError()
        except BaseException:
            future.cancel()
            raise
    (callback_loop is not None and callable(owner)) and (_ for _ in ()).throw(
        RuntimeError(
            "Async Python callback is bound to an event loop that is not running"
        )
    )
    return asyncio.run(_await_result(awaitable))


def _checkpoint_execution_fingerprint(
    model: Any, explicit: Optional[str] = None
) -> str:
    if explicit is not None:
        return _ish_core.checkpoint_execution_fingerprint_py(None, explicit)
    getter = getattr(model, "_ish_rust_model_config", None)
    config_json = None
    if callable(getter):
        try:
            config = getter()
        except Exception as exc:
            raise ValueError(
                "Could not derive a checkpoint execution fingerprint from model config"
            ) from exc
        if isinstance(config, dict):
            try:
                config_json = json.dumps(config, separators=(",", ":"), allow_nan=False)
            except (TypeError, ValueError) as exc:
                raise ValueError(f"Checkpoint model config must be finite JSON: {exc}") from exc
    return _ish_core.checkpoint_execution_fingerprint_py(config_json, None)


_reset_contextvar = lambda var, token, previous: (
    _tc(lambda: var.reset(token), lambda _e: var.set(previous), ValueError),
    None,
)[-1]


def _freeze_cache_value(value: Any) -> Any:
    if isinstance(value, dict):
        return tuple(
            sorted(((str(k), _freeze_cache_value(v)) for k, v in value.items()))
        )
    if isinstance(value, (list, tuple)):
        return tuple((_freeze_cache_value(v) for v in value))
    if isinstance(value, set):
        return tuple(sorted((_freeze_cache_value(v) for v in value), key=repr))
    try:
        hash(value)
        return value
    except TypeError:
        return repr(value)


_new_run_history_messages = lambda history, previous_history, user_prompt: [
    ChatMessage(**m)
    for m in json.loads(
        _ish_core.new_run_history_messages_py(
            json.dumps([m.model_dump() for m in history], ensure_ascii=False),
            json.dumps([m.model_dump() for m in previous_history], ensure_ascii=False),
            user_prompt,
        )
    )
]
_messages_after_persisted_session_prefix = (
    lambda history, persisted_session_history, user_prompt, caller_history=None: [
        ChatMessage(**m)
        for m in json.loads(
            _ish_core.messages_after_persisted_session_prefix_py(
                json.dumps([m.model_dump() for m in history], ensure_ascii=False),
                json.dumps(
                    [m.model_dump() for m in persisted_session_history],
                    ensure_ascii=False,
                ),
                user_prompt,
                json.dumps(
                    [m.model_dump() for m in caller_history or []], ensure_ascii=False
                ),
            )
        )
    ]
)


class _WrappedTool:
    def __init__(
        self,
        name,
        desc,
        func,
        rref,
        req,
        raw_handles=False,
        secret_inputs=None,
        unfoldable=False,
        unfold_strategy=None,
        exposed_to_model=True,
        parameters_schema=None,
        return_direct=False,
        read_only=None,
        defer_source_publication=False,
        mutates=None,
        parallel_safe_override=None,
    ):
        metadata = _normalize_tool_execution_metadata(
            read_only, mutates, parallel_safe_override
        )
        read_only, mutates, parallel_safe_override = (
            metadata["read_only"],
            metadata["mutates"],
            metadata["parallel_safe"],
        )
        self.name, self.description, self.func, self.rref, self.req = (
            name,
            desc,
            func,
            rref,
            req,
        )
        self.exposed_to_model = exposed_to_model
        self.return_direct = return_direct
        self.read_only, self.mutates = read_only, mutates
        self._parallel_safe_override = parallel_safe_override
        self.defer_source_publication = bool(defer_source_publication)
        self._pending_source_values = []
        self.parameters_schema = parameters_schema
        self.raw_handles = bool(raw_handles)
        self.approval_granted = False
        self._declared_approval = req
        self.secret_inputs = list(secret_inputs or [])
        self.unfoldable = unfoldable
        self.unfold_strategy = unfold_strategy

    @property
    def parallel_safe(self):
        if self._parallel_safe_override is not None:
            return self._parallel_safe_override
        return self.read_only

    accepts_secret_at_path = lambda self, path: _ish_core.accepts_secret_path_py(
        json.dumps(self.secret_inputs),
        json.dumps(self.to_openai_tool(), default=str),
        path,
    )

    def to_openai_tool(self, minify: bool = True) -> dict[str, Any]:
        if hasattr(self.func, "to_openai_tool") and callable(self.func.to_openai_tool):
            return self.func.to_openai_tool(minify=minify)
        return {
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                **(
                    {"parameters": _provider_json_schema(self.parameters_schema)}
                    if self.parameters_schema is not None
                    else {}
                ),
            },
        }

    is_approval_required = lambda self: self._declared_approval

    def approval_granted_for(self, arguments: dict[str, Any]) -> bool:
        actions = _current_approved_actions.get()
        if not actions:
            return False
        index = _ish_core.approved_action_index_py(
            self.name,
            json.dumps(arguments, ensure_ascii=False, sort_keys=True),
            json.dumps(actions, ensure_ascii=False, sort_keys=True),
        )
        if index is None:
            return False
        actions.pop(index)
        return True

    finish_tool_output = lambda self, publish: (
        (
            self._pending_source_values
            and (val := self._pending_source_values.pop(0)) is not None
            and publish
        )
        and self._publish_source_value(val),
        None,
    )[-1]
    _publish_source_value = lambda self, source_value: (
        _w(
            _REGISTER_STATE_LOCK,
            lambda: setattr(
                self.rref,
                "source_data",
                {**dict(self.rref.source_data), self.name: source_value},
            ),
        ),
        None,
    )[-1]

    def __call__(self, *args, **kwargs):
        ak = dict(kwargs)
        ak.update(args[0]) if args and isinstance(args[0], dict) else None
        if (wid := ak.get("worker_id")) is None:
            return self._invoke(*args, **kwargs)
        try:
            worker_id = int(wid)
        except (TypeError, ValueError):
            return self._invoke(*args, **kwargs)
        token = _current_worker_id.set(worker_id)
        try:
            return self._invoke(*args, **kwargs)
        finally:
            _current_worker_id.reset(token)

    _invoke = lambda self, *args, **kwargs: (
        (ak := dict(kwargs)),
        ak.update(args[0]) if args and isinstance(args[0], dict) else None,
        (state := self._prepare_invocation(ak)),
        self._normalize_invocation(state),
        self._finish_invocation(state, self._execute_prepared_invocation(state)),
    )[-1]
    _ish_uses_staged_invocation = lambda self: True
    _ish_prepare_invocation = lambda self, arguments: self._prepare_invocation(
        dict(arguments)
    )
    _ish_normalize_invocation = lambda self, state: self._normalize_invocation(state)
    _ish_before_invocation = lambda self, state: None
    _ish_invoke_prepared = lambda self, state: self._execute_prepared_invocation(state)
    _ish_after_invocation = lambda self, state, output: self._finish_invocation(
        state, output
    )
    _prepare_invocation = lambda self, ak: (
        (
            wid := (
                ak.get("worker_id", _current_worker_id.get())
                if isinstance(ak, dict)
                else _current_worker_id.get()
            )
        ),
        {
            "arguments": ak,
            "worker_id": wid,
        },
    )[-1]
    _normalize_invocation = lambda self, state: None

    def _execute_prepared_invocation(self, state: dict[str, Any]) -> str:
        dk = state["arguments"]
        callback_token = _inside_native_tool_callback.set(True)
        try:
            r = self.func(**dk)
            r = _run_python_awaitable(r) if inspect.isawaitable(r) else r
        finally:
            _inside_native_tool_callback.reset(callback_token)
        # All SDKs cross this callback boundary with JSON text. Preserve plain
        # text as-is and encode other JSON values with the shared wire shape.
        sr = source_value = (
            r if isinstance(r, str) else json.dumps(r, ensure_ascii=False, separators=(",", ":"))
        )
        self._pending_source_values.append(
            source_value
        ) if self.defer_source_publication else state.__setitem__(
            "source_value", source_value
        )
        return sr

    _finish_invocation = lambda self, state, sr: (
        not self.defer_source_publication
        and (sv := state.get("source_value")) is not None
        and self._publish_source_value(sv),
        sr,
    )[-1]


class _WrappedModel:
    def __init__(self, inner, rref, timeout=None):
        self.inner, self.rref, self.timeout = (inner, rref, timeout)
        self._sync_generate, self._async_generate = (
            getattr(inner, "_generate_sync", None),
            getattr(inner, "generate", None),
        )

    def _ish_rust_model_config(self):
        if not callable((cfg := getattr(self.inner, "_ish_rust_model_config", None))):
            return None
        val = cfg()
        val = (
            _override_provider_timeout(val, self.timeout)
            if self.timeout is not None
            else val
        )
        # Provider recognition belongs to PyNativeRunner/Rust. This wrapper only
        # forwards the host model's JSON config and the caller's timeout override.
        return val

    # PyO3 probes these optional host hooks on provider adapters. The shared
    # native_lifecycle callback is the only lifecycle integration exposed here.
    def _before_native_model(self, _messages):
        return None

    def _after_native_model(self, _response):
        return None

    def _on_native_model_error(self, _event):
        return None

    def _generate_sync(self, messages, tools=None, **kwargs):
        return self.generate(messages, tools=tools, **kwargs)

    def generate(self, messages, tools=None, **kwargs):
        if hasattr(messages, "messages") and hasattr(messages, "output_schema"):
            request_type = type(messages)
            request = request_type(
                messages=messages.messages,
                tools=messages.tools,
                output_schema=messages.output_schema,
                options=messages.options,
            )
            result = self._async_generate(request)
            return _run_python_awaitable(result) if inspect.isawaitable(result) else result
        if callable(self._sync_generate):
            return self._sync_generate(messages, tools=tools, **kwargs)
        if callable(self._async_generate):
            result = self._async_generate(messages, tools=tools, **kwargs)
            return _run_python_awaitable(result) if inspect.isawaitable(result) else result
        raise TypeError("Model must provide a callable generate method")

    __getattr__ = lambda self, name: getattr(self.inner, name)


class Runner:
    def __init__(
        self,
        model: Any,
        primitives: Optional[dict[str, Any]] = None,
        persistence: Optional[Any] = None,
        context_store: Optional[Any] = None,
        max_turns: Optional[int] = None,
        artifact_barrier: bool = False,
        expected_artifacts: Optional[list[str]] = None,
        max_artifact_retries: int = 2,
        auto_virtualize: Optional[bool] = None,
        virtualize_threshold: Optional[int] = None,
        tombstone_observations: Optional[bool] = None,
        tombstone_threshold: Optional[int] = None,
        data_plane_policy: Optional[Any] = None,
        blob_table: Optional[Any] = None,
        object_table: Optional[Any] = None,
        max_unfolded_calls: Optional[int] = None,
        **kwargs: Any,
    ):
        _ish_core.validate_agent_config_options_py(json.dumps({
            "max_unfolded_calls": max_unfolded_calls,
            "context_window_tokens": kwargs.get("context_window_tokens"),
        }))
        self.max_unfolded_calls = max_unfolded_calls
        if object_table is not None and not isinstance(
            object_table, _ish_core.NativeObjectTable
        ):
            raise TypeError("object_table must be a Rust-backed NativeObjectTable")
        if isinstance(blob_table, BlobTable):
            blob_table = blob_table._native
        if blob_table is not None and not isinstance(
            blob_table, _ish_core.NativeBlobTable
        ):
            raise TypeError("blob_table must be a Rust-backed NativeBlobTable")
        self.context_window_tokens = kwargs.get("context_window_tokens")
        self.skill_catalog = None
        self.resolve_source_data_in_rust_override = kwargs.get(
            "resolve_source_data_in_rust"
        )
        self.skip_rust_deref_override = kwargs.get("skip_rust_deref")
        self.structured_output_schema = kwargs.get("structured_output_schema")
        self.structured_output_retries = kwargs.get("structured_output_retries")
        self.timeout = kwargs.get("timeout")
        (
            self.model,
            self.primitives,
            self.persistence,
            self.max_turns,
        ) = (model, primitives or {}, persistence, max_turns)
        self.context_offload = kwargs.get("context_offload")
        self.sanitize_literal_arguments = kwargs.get("sanitize_literal_arguments")
        self.native_lifecycle = kwargs.get("native_lifecycle")
        self.lifecycle_observers = kwargs.get("lifecycle_observers")
        self.context_store = context_store
        (
            self.artifact_barrier,
            self.expected_artifacts,
            self.max_artifact_retries,
        ) = (
            artifact_barrier,
            expected_artifacts or [],
            max_artifact_retries,
        )
        (
            self.auto_virtualize,
            self.virtualize_threshold,
            self.tombstone_observations,
            self.tombstone_threshold,
        ) = (
            auto_virtualize,
            virtualize_threshold,
            tombstone_observations,
            tombstone_threshold,
        )
        (
            self.data_plane_policy,
            self.blob_table,
            self.object_table,
        ) = (
            data_plane_policy,
            blob_table or _ish_core.NativeBlobTable(),
            object_table if object_table is not None else _ish_core.NativeObjectTable(),
        )
        (
            self.max_cost_usd,
            self.max_total_tokens,
            self.on_budget_exceeded,
            self.enable_circuit_breaker,
        ) = (
            kwargs.get("max_cost_usd"),
            kwargs.get("max_total_tokens"),
            kwargs.get("on_budget_exceeded"),
            kwargs.get("enable_circuit_breaker"),
        )
        self.prompt_cost_per_million_tokens, self.completion_cost_per_million_tokens = (
            kwargs.get("prompt_cost_per_million_tokens"),
            kwargs.get("completion_cost_per_million_tokens"),
        )
        (
            self.cached_prompt_cost_per_million_tokens,
            self.cache_write_cost_per_million_tokens,
            self.cost_rate_provenance,
        ) = (
            kwargs.get("cached_prompt_cost_per_million_tokens"),
            kwargs.get("cache_write_cost_per_million_tokens"),
            kwargs.get("cost_rate_provenance"),
        )
        self.guardrails = kwargs.get("guardrails")
        self.native_subagents = kwargs.get("native_subagents") or []
        self.max_depth = kwargs.get("max_depth")
        self.pass_by_reference = kwargs.get("pass_by_reference")
        self.preset = kwargs.get("preset")
        self.sovereign = kwargs.get("sovereign")
        (
            self.secret_masker,
            self.speculative_draft_model,
            self.speculative_gate,
            self.context_compaction,
        ) = (
            kwargs.get("secret_masker"),
            kwargs.get("speculative_draft_model"),
            kwargs.get("speculative_gate"),
            kwargs.get("context_compaction"),
        )
        self.known_secrets = kwargs.get("known_secrets")
        self.compaction_turn_threshold, self._agent_name = (
            kwargs.get("compaction_turn_threshold"),
            kwargs.get("agent_name", "agent"),
        )
        (
            self._inherited_source_data,
            self._source_data,
            self._worker_inherited,
            self._worker_source,
            self._native_cache,
            self._native_cache_refs,
        ) = ({}, {}, {}, {}, {}, {})
        self._rust_literal_sanitization = self.sanitize_literal_arguments
        (
            self._last_current_history,
            self._native_executor_lock,
            self._native_executor,
        ) = ([], threading.Lock(), self._new_native_executor())

    _new_native_executor = lambda self: ThreadPoolExecutor(
        max_workers=min(32, (os.cpu_count() or 1) + 4),
        thread_name_prefix=f"ish-runner-{id(self):x}",
    )

    def _get_native_executor(self) -> ThreadPoolExecutor:
        with self._native_executor_lock:
            self._native_executor is None and setattr(
                self, "_native_executor", self._new_native_executor()
            )
            return self._native_executor

    def close(self, wait: bool = True) -> None:
        with self._native_executor_lock:
            executor, self._native_executor = (self._native_executor, None)
        executor is not None and executor.shutdown(wait=wait, cancel_futures=not wait)

    @property
    def agent_name(self) -> str:
        return (
            names.get(id(self), self._agent_name)
            if (names := _current_runner_agent_names.get()) is not None
            else self._agent_name
        )

    @agent_name.setter
    def agent_name(self, value: str) -> None:
        setattr(self, "_agent_name", value) if (
            names := _current_runner_agent_names.get()
        ) is None else _current_runner_agent_names.set({**names, id(self): value})

    @property
    def current_history(self) -> list[ChatMessage]:
        return (
            h.get(id(self), self._last_current_history)
            if (h := _current_runner_histories.get()) is not None
            else self._last_current_history
        )

    @current_history.setter
    def current_history(self, value: list[ChatMessage]) -> None:
        setattr(self, "_last_current_history", list(value)) if (
            h := _current_runner_histories.get()
        ) is None else _current_runner_histories.set({**h, id(self): list(value)})

    @property
    def inherited_source_data(self) -> MappingProxyType:
        wid = _current_worker_id.get()
        return MappingProxyType(
            pair[1]
            if (pair := self._active_register_pair(wid)) is not None
            else self._worker_inherited[wid]
            if wid is not None and wid in self._worker_inherited
            else self._inherited_source_data
        )

    @inherited_source_data.setter
    def inherited_source_data(self, val: Any) -> None:
        d = dict(val) if val else {}
        not self._set_active_register_map(1, _current_worker_id.get(), d) and (
            setattr(self, "_inherited_source_data", d),
            (wid := _current_worker_id.get()) is not None
            and self._worker_inherited.__setitem__(wid, d),
        )

    @property
    def source_data(self) -> MappingProxyType:
        wid = _current_worker_id.get()
        return MappingProxyType(
            pair[0]
            if (pair := self._active_register_pair(wid)) is not None
            else self._worker_source[wid]
            if wid is not None and wid in self._worker_source
            else self._source_data
        )

    @source_data.setter
    def source_data(self, val: Any) -> None:
        d = dict(val) if val else {}
        not self._set_active_register_map(0, _current_worker_id.get(), d) and (
            setattr(self, "_source_data", d),
            (wid := _current_worker_id.get()) is not None
            and self._worker_source.__setitem__(wid, d),
        )

    _base_register_scopes = lambda self: (
        {
            None: dict(self._source_data),
            **{w: dict(v) for w, v in self._worker_source.items()},
        },
        {
            None: dict(self._inherited_source_data),
            **{w: dict(v) for w, v in self._worker_inherited.items()},
        },
    )

    def _active_register_pair(self, worker_id: Optional[int] = None):
        if (state := _current_register_state.get()) is None or id(self) not in state:
            return None
        loc, inh = state[id(self)]
        return (
            loc.get(worker_id, loc.get(None, {})),
            inh.get(worker_id, inh.get(None, {})),
        )

    def _set_active_register_map(
        self, index: int, worker_id: Optional[int], value: dict[str, Any]
    ) -> bool:
        with _REGISTER_STATE_LOCK:
            if (state := _current_register_state.get()) is None:
                return False
            pair = state.get(id(self)) or self._base_register_scopes()
            loc, inh = (dict(pair[0]), dict(pair[1]))
            (loc if index == 0 else inh)[worker_id] = value
            state[id(self)] = (loc, inh)
            return True

    _copy_register_scopes = lambda self: (
        (
            pair := (
                (
                    s.get(id(self))
                    if (s := _current_register_state.get()) is not None
                    else None
                )
                or self._base_register_scopes()
            )
        ),
        (
            {w: dict(v) for w, v in pair[0].items()},
            {w: dict(v) for w, v in pair[1].items()},
        ),
    )[-1]



    def _build_native_runner(
        self,
        barrier_active: bool,
        artifacts: list[str],
        structured_output_schema: Optional[dict[str, Any]] = None,
        structured_output_retries: Optional[int] = None,
        timeout: Optional[float] = None,
        known_secrets: Optional[list[str]] = None,
    ) -> Any:
        effective_known_secrets = (
            self.known_secrets if known_secrets is None else known_secrets
        )
        native_masker = (
            getattr(self.secret_masker, "_native", None) if self.secret_masker else None
        )
        native_policy = (
            self.data_plane_policy.to_native()
            if self.data_plane_policy
            and getattr(self.data_plane_policy, "policy_engine", None) is None
            and hasattr(self.data_plane_policy, "to_native")
            else None
        )
        self._rust_policy_enforced = native_policy is not None or (
            self.data_plane_policy is not None
            and getattr(self.data_plane_policy, "policy_engine", None) is not None
        )
        native_blob_table = self.blob_table
        native_object_table = self.object_table
        native_persistence = (
            getattr(self.persistence, "_native", None)
            if isinstance(
                getattr(self.persistence, "_native", None),
                _ish_core.NativeSqliteWalLogger,
            )
            else None
        )
        self._rust_auto_virtualize = rust_auto_virtualize = self.auto_virtualize
        resolve_source_data_in_rust = self.resolve_source_data_in_rust_override
        skip_rust_deref = self.skip_rust_deref_override
        has_ro = any(
            (
                bool(
                    getattr(
                        p,
                        "read_only",
                        getattr(getattr(p, "func", p), "read_only", False),
                    )
                )
                for p in self.primitives.values()
            )
        )
        allow_event_loop_sync = (
            hasattr(self.model, "_generate_sync")
            and (not has_ro)
            and all(
                (
                    not inspect.iscoroutinefunction(getattr(p, "func", p))
                    for p in self.primitives.values()
                )
            )
            and (not _inside_native_tool_callback.get())
            and (
                self.data_plane_policy is None
                or getattr(self.data_plane_policy, "policy_engine", None) is None
            )
        )
        model_config = None
        model_config_raw = None
        if callable((mcg := getattr(self.model, "_ish_rust_model_config", None))):
            try:
                model_config_raw = mcg()
                model_config = _freeze_cache_value(model_config_raw)
            except Exception:
                model_config = None
                model_config_raw = None
        tool_signature = (
            tuple(
                (
                    (
                        name,
                        id(p),
                        id((f := getattr(p, "func", p))),
                        getattr(p, "description", ""),
                        getattr(getattr(p, "entity_type", None), "value", None),
                        getattr(p, "requires_approval", False),
                        bool(getattr(p, "raw_handles", False)),
                        tuple(getattr(p, "secret_inputs", ()) or ()),
                        bool(getattr(p, "unfoldable", False)),
                        getattr(p, "unfold_strategy", None),
                        getattr(p, "return_direct", False),
                        getattr(p, "read_only", None),
                        getattr(p, "mutates", None),
                        id(getattr(p, "parameters_schema", None)),
                    )
                    for name, p in sorted(self.primitives.items())
                )
            )
            if self.primitives
            else ()
        )
        try:
            loop_id = id(asyncio.get_running_loop())
        except RuntimeError:
            loop_id = None
        reg_id = id(rs) if (rs := _current_register_state.get()) is not None else None
        ck = (
            id(self.model),
            loop_id,
            reg_id,
            model_config,
            timeout,
            self.preset,
            json.dumps(self.context_offload, sort_keys=True, separators=(",", ":"))
            if self.context_offload is not None
            else None,
            id(self.speculative_draft_model)
            if self.speculative_draft_model is not None
            else None,
            self.speculative_gate,
            self.context_window_tokens,
            tuple(sorted(((n, id(p)) for n, p in self.primitives.items()))),
            self.max_turns,
            self.sovereign,
            None if effective_known_secrets is None else tuple(effective_known_secrets),
            self.prompt_cost_per_million_tokens,
            self.completion_cost_per_million_tokens,
            self.cached_prompt_cost_per_million_tokens,
            self.cache_write_cost_per_million_tokens,
            json.dumps(
                self.cost_rate_provenance,
                sort_keys=True,
                separators=(",", ":"),
                allow_nan=False,
            )
            if self.cost_rate_provenance is not None
            else None,
            barrier_active,
            tuple(artifacts),
            self.max_artifact_retries,
            self.context_compaction,
            self.compaction_turn_threshold,
            self.tombstone_observations,
            self.auto_virtualize,
            self.virtualize_threshold,
            rust_auto_virtualize,
            resolve_source_data_in_rust,
            self.tombstone_threshold,
            self.enable_circuit_breaker,
            self._rust_literal_sanitization,
            id(self.secret_masker) if self.secret_masker else None,
            id(self.data_plane_policy) if self.data_plane_policy else None,
            id(self.native_lifecycle) if self.native_lifecycle else None,
            json.dumps(self.lifecycle_observers, sort_keys=True, separators=(",", ":")),
            id(self.context_store) if self.context_store is not None else None,
            json.dumps(self.guardrails, sort_keys=True, separators=(",", ":")),
            json.dumps(self.native_subagents, sort_keys=True, separators=(",", ":")),
            self.max_depth,
            self.pass_by_reference,
            id(native_blob_table) if native_blob_table is not None else None,
            id(native_object_table) if native_object_table is not None else None,
            id(native_persistence) if native_persistence is not None else None,
            skip_rust_deref,
            allow_event_loop_sync,
            tuple(sorted(dict(self.inherited_source_data).items())),
            tuple(sorted(dict(self.source_data).items())),
            _current_worker_id.get(),
            self.agent_name,
            self.max_total_tokens,
            self.max_cost_usd,
            self.on_budget_exceeded,
            self.max_unfolded_calls,
            tool_signature,
            json.dumps(structured_output_schema, sort_keys=True, separators=(",", ":"))
            if structured_output_schema is not None
            else None,
            structured_output_retries,
        )
        if ck in self._native_cache:
            self._native_cache[ck] = cached = self._native_cache.pop(ck)
            return cached
        rust_draft_model = (
            self.speculative_draft_model._ish_rust_model_config()
            if callable(
                getattr(self.speculative_draft_model, "_ish_rust_model_config", None)
            )
            else None
        )
        cfg = {
            "preset": self.preset,
            **({"sovereign": self.sovereign} if self.sovereign is not None else {}),
            **(
                {"known_secrets": effective_known_secrets}
                if effective_known_secrets is not None
                else {}
            ),
            "speculative_draft_model": rust_draft_model,
            **(
                {"speculative_gate": self.speculative_gate}
                if self.speculative_gate is not None
                else {}
            ),
            **(
                {"context_compaction": self.context_compaction}
                if self.context_compaction is not None
                else {}
            ),
            "context_offload": self.context_offload,
            "compaction_turn_threshold": self.compaction_turn_threshold,
            "context_window_tokens": self.context_window_tokens,
            **(
                {"tombstone_observations": self.tombstone_observations}
                if self.tombstone_observations is not None
                else {}
            ),
            "tombstone_threshold": self.tombstone_threshold,
            **(
                {"auto_virtualize": rust_auto_virtualize}
                if rust_auto_virtualize is not None
                else {}
            ),
            **(
                {"virtualize_threshold": self.virtualize_threshold}
                if self.virtualize_threshold is not None
                else {}
            ),
            **(
                {"enable_circuit_breaker": self.enable_circuit_breaker}
                if self.enable_circuit_breaker is not None
                else {}
            ),
            **(
                {"agent_name": self.agent_name}
                if self.agent_name != "agent"
                else {}
            ),
            **(
                {"max_unfolded_calls": self.max_unfolded_calls}
                if self.max_unfolded_calls is not None
                else {}
            ),
            "max_total_tokens": self.max_total_tokens,
            "max_cost_usd": self.max_cost_usd,
            "prompt_cost_per_million_tokens": self.prompt_cost_per_million_tokens,
            "completion_cost_per_million_tokens": self.completion_cost_per_million_tokens,
            "cached_prompt_cost_per_million_tokens": self.cached_prompt_cost_per_million_tokens,
            "cache_write_cost_per_million_tokens": self.cache_write_cost_per_million_tokens,
            "cost_rate_provenance": self.cost_rate_provenance,
            **(
                {"on_budget_exceeded": self.on_budget_exceeded}
                if self.on_budget_exceeded is not None
                else {}
            ),
            **({"guardrails": self.guardrails} if self.guardrails is not None else {}),
            **(
                {"skip_rust_deref": skip_rust_deref}
                if skip_rust_deref is not None
                else {}
            ),
            **(
                {"resolve_source_data_in_rust": resolve_source_data_in_rust}
                if resolve_source_data_in_rust is not None
                else {}
            ),
            "inherited_source_data": dict(self.inherited_source_data),
            "initial_source_data": dict(self.source_data),
            "worker_id": _current_worker_id.get(),
            "allow_event_loop_sync": allow_event_loop_sync,
            "structured_output_schema": structured_output_schema,
            **(
                {"structured_output_retries": structured_output_retries}
                if structured_output_retries is not None
                else {}
            ),
            "subagents": self.native_subagents,
            "lifecycle_observers": self.lifecycle_observers,
            **({"max_depth": self.max_depth} if self.max_depth is not None else {}),
            **(
                {"pass_by_reference": self.pass_by_reference}
                if self.pass_by_reference is not None
                else {}
            ),
            **(
                {"sanitize_literal_arguments": self._rust_literal_sanitization}
                if self._rust_literal_sanitization is not None
                else {}
            ),
        }
        native_options = {}
        if barrier_active:
            native_options["artifact_barrier"] = True
        if artifacts:
            native_options["expected_artifacts"] = artifacts
        if (
            barrier_active
            and self.max_artifact_retries is not None
            and self.max_artifact_retries != 2
        ):
            native_options["max_artifact_retries"] = self.max_artifact_retries
        nr = _ish_core.NativeRunner(
            model=_WrappedModel(self.model, self, timeout),
            tools=list(self._wrapped_tools().values()),
            max_turns=self.max_turns,
            config_json=json.dumps(cfg),
            secret_masker=native_masker,
            policy=native_policy,
            blob_table=native_blob_table,
            object_table=native_object_table,
            persistence=native_persistence,
            speculative_draft_model=(
                self.speculative_draft_model
                if self.speculative_draft_model is not None
                and not callable(
                    getattr(
                        self.speculative_draft_model, "_ish_rust_model_config", None
                    )
                )
                else None
            ),
            policy_engine=getattr(self.data_plane_policy, "policy_engine", None)
            if self.data_plane_policy is not None
            else None,
            lifecycle_observer=self.native_lifecycle,
            context_store=self.context_store,
            **native_options,
        )
        self._native_cache[ck], self._native_cache_refs[ck] = (
            nr,
            (native_blob_table, native_object_table),
        )
        while len(self._native_cache) > _NATIVE_RUNNER_CACHE_LIMIT:
            ek = next(iter(self._native_cache))
            self._native_cache.pop(ek)
            self._native_cache_refs.pop(ek, None)
        return nr

    _wrapped_tools = lambda self: {
        name: _WrappedTool(
            getattr(p, "name", str(p)),
            getattr(p, "description", ""),
            (f := getattr(p, "func", p)),
            self,
            getattr(p, "requires_approval", False),
            raw_handles=getattr(p, "raw_handles", False),
            secret_inputs=getattr(p, "secret_inputs", None),
            unfoldable=getattr(p, "unfoldable", False),
            unfold_strategy=getattr(p, "unfold_strategy", None),
            exposed_to_model=getattr(p, "entity_type", None) != EntityType.SUBAGENT,
            parameters_schema=getattr(p, "parameters_schema", None),
            return_direct=getattr(p, "return_direct", False),
            read_only=getattr(p, "read_only", None),
            defer_source_publication=True,
            mutates=getattr(p, "mutates", None),
            parallel_safe_override=getattr(p, "parallel_safe", None),
        )
        for name, p in self.primitives.items()
    }
    _get_active_tool_schemas = lambda self: [
        self.primitives[n].to_openai_tool()
        if hasattr(self.primitives[n], "to_openai_tool")
        else {
            "type": "function",
            "function": {
                "name": n,
                "description": getattr(self.primitives[n], "description", ""),
            },
        }
        for n in sorted(self.primitives.keys())
        if getattr(self.primitives[n], "entity_type", None) != EntityType.SUBAGENT
    ]
    _native_trace_logger = lambda self: (
        native
        if isinstance(
            (native := getattr(self.persistence, "_native", None)),
            _ish_core.NativeSqliteWalLogger,
        )
        else None
    )

    @staticmethod
    def _prepare_trace_context(
        trace_context: Optional[dict[str, Any]],
    ) -> tuple[Optional[str], Optional[str]]:
        if trace_context is None:
            return None, None
        return _ish_core.prepare_runner_trace_context_py(trace_context)

    def _validate_checkpoint(
        self,
        checkpoint_run_id: Optional[str],
        resume_checkpoint: bool,
        execution_fingerprint: Optional[str],
        native_trace_logger: Any,
    ) -> Optional[str]:
        _ish_core.validate_runner_checkpoint_controls_py(
            checkpoint_run_id,
            resume_checkpoint,
            execution_fingerprint,
        )
        if checkpoint_run_id is None:
            return None
        if native_trace_logger is None:
            raise ValueError(
                "Runner checkpointing requires a native SQLiteLogger persistence store"
            )
        return _checkpoint_execution_fingerprint(self.model, execution_fingerprint)

    async def _finalize_persistence(
        self,
        native_trace_logger: Any,
        trace_id: str,
        start_t: float,
        history: list[ChatMessage],
        history_before_run: list[ChatMessage],
        user_prompt: str,
        run_model_usages: list[dict[str, Any]],
        final_content: str,
        session_id: Optional[str],
        persisted_session_history: list[ChatMessage],
        caller_existing_history: list[ChatMessage],
    ) -> None:
        if not self.persistence or native_trace_logger is not None:
            return
        run_history = _new_run_history_messages(
            history, history_before_run, user_prompt
        )
        history_payload = [
            msg.model_dump() if hasattr(msg, "model_dump") else msg.to_dict()
            for msg in run_history
        ]
        plan = json.loads(
            _ish_core.ish_invoke_json_py(
                "persistence.plan_run_spans",
                json.dumps({"history": history_payload, "model_usages": run_model_usages}),
            )
        )
        if not plan.get("ok"):
            raise RuntimeError(plan.get("error", "Could not plan persistence spans"))
        for span in plan["data"]["spans"]:
            span_index = span["index"]
            span_id = _ish_core.generate_id_py(
                f"sp_{span['entity_type']}_{trace_id}_{span_index}_", 6
            )
            ctx = LifecycleContext(
                trace_id=trace_id,
                span_id=span_id,
                entity_type=EntityType(span["entity_type"]),
                entity_name=span["entity_name"],
                input_payload={},
            )
            ctx.output_payload = span["output"]
            if hasattr(self.persistence, "log_span"):
                await self.persistence.log_span(ctx)
        if hasattr(self.persistence, "end_trace"):
            end_t = time.perf_counter()
            try:
                await self.persistence.end_trace(
                    trace_id=trace_id,
                    output_response=final_content,
                    end_time=end_t,
                    duration_ms=(end_t - start_t) * 1000.0,
                )
            except Exception:
                pass
        if session_id and hasattr(self.persistence, "save_session_message"):
            for m in _messages_after_persisted_session_prefix(
                history, persisted_session_history, user_prompt, caller_existing_history
            ):
                await self.persistence.save_session_message(
                    session_id=session_id,
                    role=m.role,
                    content=m.content,
                    tool_calls=m.tool_calls,
                    tool_call_id=m.tool_call_id,
                    name=m.name,
                )

    async def run(
        self,
        agent_name: str,
        system_prompt: str,
        user_prompt: str,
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
        parent_trace_id, trace_context_json = self._prepare_trace_context(trace_context)
        trace_id = parent_trace_id or trace_id or _ish_core.generate_id_py("tr_", 16)
        start_t, native_trace_logger = (
            time.perf_counter(),
            self._native_trace_logger(),
        )
        checkpoint_fingerprint = self._validate_checkpoint(
            checkpoint_run_id,
            resume_checkpoint,
            execution_fingerprint,
            native_trace_logger,
        )
        (worker_id := _current_worker_id.get()) if worker_id is None else (
            isinstance(worker_id, bool) or not isinstance(worker_id, int)
        ) and (_ for _ in ()).throw(ValueError("worker_id must be an integer or None"))
        if (
            self.persistence
            and native_trace_logger is None
            and hasattr(self.persistence, "start_trace")
        ):
            try:
                await self.persistence.start_trace(
                    trace_id=trace_id,
                    agent_name=agent_name,
                    input_prompt=user_prompt,
                    start_time=start_t,
                )
            except Exception:
                pass
        ba, art = (
            self.artifact_barrier if artifact_barrier is None else artifact_barrier,
            expected_artifacts
            if expected_artifacts is not None
            else self.expected_artifacts,
        )
        caller_existing_history, persisted_session_history = (
            list(existing_history or []),
            [],
        )
        if (
            session_id
            and native_trace_logger is None
            and self.persistence
            and hasattr(self.persistence, "get_session_history")
        ):
            if persisted_session_history := list(
                await self.persistence.get_session_history(session_id) or []
            ):
                existing_history = persisted_session_history + caller_existing_history
        approved_actions is not None and _ish_core.validate_approved_actions_py(
            json.dumps(
                approved_actions,
                ensure_ascii=False,
                sort_keys=True,
                separators=(",", ":"),
                allow_nan=False,
            )
        )
        worker_token = (
            _current_worker_id.set(worker_id) if worker_id is not None else None
        )
        approved_token = _current_approved_actions.set(list(approved_actions or []))
        register_token = _current_register_state.set(
            {
                **(_current_register_state.get() or {}),
                id(self): self._copy_register_scopes(),
            }
        )
        agent_token = _current_runner_agent_names.set(
            {**(_current_runner_agent_names.get() or {}), id(self): agent_name}
        )
        history_token = _current_runner_histories.set(
            {
                **(_current_runner_histories.get() or {}),
                id(self): list(existing_history or []),
            }
        )
        native_details: list[dict[str, Any]] = []
        details_token = _current_native_model_details.set(native_details)
        native_cancellation = _ish_core.NativeCancellationToken()
        cancellation_token = _current_native_cancellation.set(native_cancellation)
        history_before_run = list(existing_history or [])
        try:
            effective_schema = (
                structured_output_schema
                if structured_output_schema is not None
                else self.structured_output_schema
            )
            effective_retries = (
                structured_output_retries
                if structured_output_retries is not None
                else self.structured_output_retries
            )
            effective_timeout = timeout if timeout is not None else self.timeout
            (
                effective_timeout is not None
                and (
                    isinstance(effective_timeout, bool)
                    or not isinstance(effective_timeout, (int, float))
                    or not math.isfinite(effective_timeout)
                    or effective_timeout <= 0
                )
            ) and (_ for _ in ()).throw(
                ValueError("timeout must be a positive finite number")
            )
            nr, worker_context = (
                self._build_native_runner(
                    ba,
                    art,
                    structured_output_schema=effective_schema,
                    structured_output_retries=effective_retries,
                    timeout=effective_timeout,
                    known_secrets=known_secrets,
                ),
                copy_context(),
            )
        finally:
            _current_native_cancellation.reset(cancellation_token)
            _current_native_model_details.reset(details_token)
            _current_runner_agent_names.reset(agent_token)
            _current_runner_histories.reset(history_token)
            _current_register_state.reset(register_token)
            worker_token is not None and _current_worker_id.reset(worker_token)
            _current_approved_actions.reset(approved_token)
        # Keep async runs on the executor path so task cancellation can signal
        # the Rust runner even when the configured model has a sync adapter.
        inline_native = False
        worker_context.run(_current_callback_loop.set, asyncio.get_running_loop())
        native_session_id = session_id if native_trace_logger is not None else None
        native_run_args: tuple[Any, ...] = (
            trace_id,
            system_prompt,
            user_prompt,
            existing_history,
        )
        if trace_context_json is not None:
            native_run_args += (
                native_session_id,
                checkpoint_run_id,
                resume_checkpoint,
                checkpoint_fingerprint,
                trace_context_json,
            )
        else:
            if native_session_id is not None or checkpoint_run_id is not None:
                native_run_args += (native_session_id,)
            if checkpoint_run_id is not None:
                native_run_args += (
                    checkpoint_run_id,
                    resume_checkpoint,
                    checkpoint_fingerprint,
                )
        native_call = lambda: nr.run_sync(
            *native_run_args, cancellation_token=native_cancellation
        )
        try:
            res_dict = (
                worker_context.run(native_call)
                if inline_native
                else await asyncio.get_running_loop().run_in_executor(
                    self._get_native_executor(), worker_context.run, native_call
                )
            )
        except asyncio.CancelledError:
            native_cancellation.cancel()
            raise
        except ApprovalRequired as exc:
            _tc(
                lambda: (
                    setattr(
                        exc,
                        "history",
                        worker_context.run(lambda: list(self.current_history)),
                    ),
                    setattr(
                        exc,
                        "source_data",
                        worker_context.run(lambda: dict(self.source_data)),
                    ),
                    setattr(
                        exc,
                        "inherited_source_data",
                        worker_context.run(lambda: dict(self.inherited_source_data)),
                    ),
                ),
                lambda _e: setattr(exc, "history", list(existing_history or [])),
                Exception,
            )
            raise
        run_model_usages = [
            dict(u)
            for u in res_dict.get("_model_usages", res_dict.get("model_usages", []))
        ]
        [
            u.update({k: v for k, v in d.items() if v is not None})
            for u, d in zip(run_model_usages, native_details)
        ]
        history = [
            ChatMessage(
                role=m.get("role", "user"),
                content=m.get("content"),
                name=m.get("name"),
                tool_calls=m.get("tool_calls"),
                tool_call_id=m.get("tool_call_id"),
            )
            for m in res_dict.get("history", [])
        ]
        self.current_history, self._last_current_history, final_content = (
            list(history),
            list(history),
            res_dict.get("content", ""),
        )
        await self._finalize_persistence(
            native_trace_logger,
            trace_id,
            start_t,
            history,
            history_before_run,
            user_prompt,
            run_model_usages,
            final_content,
            session_id,
            persisted_session_history,
            caller_existing_history,
        )
        return AgentResult(
            trace_id=trace_id,
            content=final_content,
            history=history,
            tool_calls_count=res_dict.get("tool_calls_count", 0),
            duration_ms=res_dict.get("duration_ms", 0.0),
            total_tokens=res_dict.get("total_tokens", 0),
            prompt_tokens=res_dict.get("prompt_tokens", 0),
            completion_tokens=res_dict.get("completion_tokens", 0),
            reasoning_tokens=res_dict.get("reasoning_tokens", 0),
            total_cost_usd=res_dict.get("total_cost_usd", 0.0),
            cost_is_estimate=res_dict.get("cost_is_estimate", True),
            cost_estimate_complete=res_dict.get("cost_estimate_complete", True),
            model_usages=run_model_usages,
            verification=res_dict.get("verification", {}),
        )

    async def stream(
        self,
        agent_name: str,
        system_prompt: str,
        user_prompt: str,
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
        callback_loop = asyncio.get_running_loop()
        parent_trace_id, trace_context_json = self._prepare_trace_context(trace_context)
        trace_id = parent_trace_id or trace_id
        (worker_id := _current_worker_id.get()) if worker_id is None else (
            isinstance(worker_id, bool) or not isinstance(worker_id, int)
        ) and (_ for _ in ()).throw(ValueError("worker_id must be an integer or None"))
        prev_wid, worker_token = (
            _current_worker_id.get(),
            _current_worker_id.set(worker_id) if worker_id is not None else None,
        )
        prev_reg, register_token = (
            _current_register_state.get(),
            _current_register_state.set(
                {
                    **(_current_register_state.get() or {}),
                    id(self): self._copy_register_scopes(),
                }
            ),
        )
        prev_det, details_token = (
            _current_native_model_details.get(),
            _current_native_model_details.set([]),
        )
        prev_names, name_token = (
            _current_runner_agent_names.get(),
            _current_runner_agent_names.set(
                {**(_current_runner_agent_names.get() or {}), id(self): agent_name}
            ),
        )
        prev_hist, history_token = (
            _current_runner_histories.get(),
            _current_runner_histories.set(
                {
                    **(_current_runner_histories.get() or {}),
                    id(self): list(existing_history) if existing_history else [],
                }
            ),
        )
        prev_loop, loop_token = (
            _current_callback_loop.get(),
            _current_callback_loop.set(callback_loop),
        )
        inner_stream = self._stream_inner(
            agent_name,
            system_prompt,
            user_prompt,
            trace_id,
            existing_history,
            session_id,
            expected_artifacts,
            artifact_barrier,
            checkpoint_run_id,
            resume_checkpoint,
            execution_fingerprint,
            trace_context_json,
            known_secrets,
        )
        stream_completed, consumer_task, cleanup_task = (
            False,
            asyncio.current_task(),
            None,
        )

        def close_on_consumer_exit(_: asyncio.Task[Any]) -> None:
            nonlocal cleanup_task
            if stream_completed or cleanup_task is not None:
                return

            def schedule_close() -> None:
                nonlocal cleanup_task
                (
                    (cleanup_task := callback_loop.create_task(inner_stream.aclose())),
                    cleanup_task.add_done_callback(
                        lambda t: t.exception() if not t.cancelled() else None
                    ),
                ) if cleanup_task is None else None

            callback_loop.call_soon_threadsafe(schedule_close)

        consumer_task is not None and consumer_task.add_done_callback(
            close_on_consumer_exit
        )
        try:
            try:
                async for event in inner_stream:
                    yield event
                stream_completed = True
                self._last_current_history = list(self.current_history)
            except ApprovalRequired as exc:
                exc.history, exc.source_data, exc.inherited_source_data = (
                    list(self.current_history),
                    dict(self.source_data),
                    dict(self.inherited_source_data),
                )
                raise
        finally:
            if not stream_completed:
                await (
                    cleanup_task if cleanup_task is not None else inner_stream.aclose()
                )
            else:
                consumer_task is not None and consumer_task.remove_done_callback(
                    close_on_consumer_exit
                )
            _reset_contextvar(_current_runner_histories, history_token, prev_hist)
            _reset_contextvar(_current_runner_agent_names, name_token, prev_names)
            _reset_contextvar(_current_native_model_details, details_token, prev_det)
            _reset_contextvar(_current_register_state, register_token, prev_reg)
            worker_token is not None and _reset_contextvar(
                _current_worker_id, worker_token, prev_wid
            )
            _reset_contextvar(_current_callback_loop, loop_token, prev_loop)

    async def _stream_inner(
        self,
        agent_name: str,
        system_prompt: str,
        user_prompt: str,
        trace_id: Optional[str] = None,
        existing_history: Optional[list[ChatMessage]] = None,
        session_id: Optional[str] = None,
        expected_artifacts: Optional[list[str]] = None,
        artifact_barrier: Optional[bool] = None,
        checkpoint_run_id: Optional[str] = None,
        resume_checkpoint: bool = False,
        execution_fingerprint: Optional[str] = None,
        trace_context_json: Optional[str] = None,
        known_secrets: Optional[list[str]] = None,
    ) -> AsyncIterator[StreamEvent]:
        trace_id = trace_id or _ish_core.generate_id_py("tr_", 16)
        native_trace_logger, start_t = (
            self._native_trace_logger(),
            time.perf_counter(),
        )
        checkpoint_fingerprint = self._validate_checkpoint(
            checkpoint_run_id,
            resume_checkpoint,
            execution_fingerprint,
            native_trace_logger,
        )
        if (
            self.persistence
            and native_trace_logger is None
            and hasattr(self.persistence, "start_trace")
        ):
            try:
                await self.persistence.start_trace(
                    trace_id=trace_id,
                    agent_name=agent_name,
                    input_prompt=user_prompt,
                    start_time=start_t,
                )
            except Exception:
                pass
        caller_existing_history, persisted_session_history = (
            list(existing_history or []),
            [],
        )
        if (
            session_id
            and native_trace_logger is None
            and self.persistence
            and hasattr(self.persistence, "get_session_history")
        ):
            if persisted_session_history := list(
                await self.persistence.get_session_history(session_id) or []
            ):
                existing_history = persisted_session_history + caller_existing_history
                self.current_history = list(existing_history)
        history_before_run = list(existing_history or [])
        native = self._build_native_runner(
            self.artifact_barrier if artifact_barrier is None else artifact_barrier,
            expected_artifacts
            if expected_artifacts is not None
            else self.expected_artifacts,
            known_secrets=known_secrets,
        )
        history_json = json.dumps(
            [
                m.model_dump() if hasattr(m, "model_dump") else m.__dict__
                for m in existing_history or []
            ],
            default=str,
        )
        loop, queue, sentinel, native_cancellation, consumer_closed = (
            asyncio.get_running_loop(),
            asyncio.Queue(),
            object(),
            _ish_core.NativeCancellationToken(),
            threading.Event(),
        )
        enqueue_event = lambda ev: (
            queue.put_nowait(ev) if not consumer_closed.is_set() else None
        )
        on_event = lambda ev: loop.call_soon_threadsafe(enqueue_event, ev)

        async def invoke() -> dict[str, Any]:
            native_session_id = session_id if native_trace_logger is not None else None
            s_args: tuple[Any, ...] = (
                trace_id,
                system_prompt,
                user_prompt,
                on_event,
                history_json,
                native_cancellation,
            )
            if trace_context_json is not None:
                s_args += (
                    native_session_id,
                    checkpoint_run_id,
                    resume_checkpoint,
                    checkpoint_fingerprint,
                    trace_context_json,
                )
            else:
                if native_session_id is not None or checkpoint_run_id is not None:
                    s_args += (native_session_id,)
                if checkpoint_run_id is not None:
                    s_args += (
                        checkpoint_run_id,
                        resume_checkpoint,
                        checkpoint_fingerprint,
                    )
            worker_submitted = False

            def _run_native_stream() -> dict[str, Any]:
                try:
                    return native.stream_sync(*s_args)
                finally:
                    loop.call_soon_threadsafe(enqueue_event, sentinel)

            try:
                executor_future = asyncio.get_running_loop().run_in_executor(
                    self._get_native_executor(), _run_native_stream
                )
                worker_submitted = True
                return await executor_future
            finally:
                if not worker_submitted:
                    loop.call_soon(enqueue_event, sentinel)

        task = asyncio.create_task(invoke())
        consumer_cancelled = False
        try:
            while (event := (await queue.get())) is not sentinel:
                data = event.get("data")
                (
                    event.get("event_type") == "tool_start"
                    and isinstance(data, dict)
                    and data.get("history")
                ) and setattr(
                    self,
                    "current_history",
                    [ChatMessage(**m) for m in data.pop("history")],
                )
                yield StreamEvent(
                    event_type=event.get("event_type", "message"),
                    data=data,
                    event_id=event.get("event_id"),
                    trace_id=event.get("trace_id"),
                    session_id=event.get("session_id"),
                    sequence=event.get("sequence"),
                    tool_call_id=event.get("tool_call_id"),
                )
            result = await task
        except (GeneratorExit, asyncio.CancelledError):
            consumer_cancelled = True
            raise
        finally:
            (consumer_cancelled or not task.done()) and consumer_closed.set()
            if not task.done():
                native_cancellation.cancel()
                try:
                    await asyncio.shield(task)
                except BaseException:
                    pass
            if (
                consumer_cancelled
                and self.persistence
                and (native_trace_logger is None)
                and hasattr(self.persistence, "end_trace")
            ):
                try:
                    end_t = time.perf_counter()
                    await self.persistence.end_trace(
                        trace_id=trace_id,
                        error="StreamCancelled: consumer closed the stream",
                        status="cancelled",
                        end_time=end_t,
                        duration_ms=(end_t - start_t) * 1000.0,
                    )
                except Exception:
                    pass
        run_model_usages = [
            dict(u) for u in result.get("_model_usages", result.get("model_usages", []))
        ]
        [
            u.update({k: v for k, v in d.items() if v is not None})
            for u, d in zip(run_model_usages, _current_native_model_details.get() or [])
        ]
        self.current_history = [ChatMessage(**m) for m in result.get("history", [])]
        await self._finalize_persistence(
            native_trace_logger,
            trace_id,
            start_t,
            list(self.current_history),
            history_before_run,
            user_prompt,
            run_model_usages,
            result.get("content", ""),
            session_id,
            persisted_session_history,
            caller_existing_history,
        )
