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
    if isinstance(config.get("providers"), list):
        return {
            **config,
            "providers": [
                _override_provider_timeout(item, timeout)
                for item in config["providers"]
            ],
        }
    if "provider" in config:
        return {**config, "timeout": timeout}
    if not config:
        return {"timeout": timeout}
    return config


from concurrent.futures import ThreadPoolExecutor, TimeoutError as FutureTimeoutError
from contextvars import ContextVar, copy_context
from types import MappingProxyType
from typing import Any, AsyncIterator, Callable, Optional
from ish import _ish_core
from .base import _normalize_tool_execution_metadata, _provider_json_schema
from .types import (
    AgentResult,
    ApprovalRequired,
    ChatMessage,
    EntityType,
    GuardrailViolationError,
    LifecycleContext,
    StreamEvent,
    ToolCall,
    extract_schema_for_type,
    parse_structured_output,
)
from .permissions import (
    AmbiguityError,
    DataPlanePolicyError,
    DataPlanePolicyViolationError,
    MissingHandleError,
    SecurityPolicyError,
)
from .interceptors import CycleDetectedError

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
_PASSTHROUGH_EXCS = (
    ApprovalRequired,
    CycleDetectedError,
    DataPlanePolicyViolationError,
    MissingHandleError,
    AmbiguityError,
    SecurityPolicyError,
)
_check_guardrails = lambda checkers, phase, value: (
    (
        checkers
        and (
            hit := _ish_core.check_guardrails_py(
                checkers,
                phase,
                json.dumps(value, ensure_ascii=False, sort_keys=True, default=str),
            )
        )
    )
    and (_ for _ in ()).throw(GuardrailViolationError(*hit)),
    None,
)[-1]
_check_tool_input_guardrails = lambda checkers, value: (
    _check_guardrails(checkers, "tool_input", value),
    None,
)[-1]
_check_tool_output_guardrails = lambda checkers, value: (
    _check_guardrails(checkers, "tool_output", value),
    None,
)[-1]
_sanitize_nested_arguments = (
    lambda value, policy, calling_agent, target_tool, opaque_host_paths, opaque_host_ids, path=(): (
        value
        if path in opaque_host_paths
        or (
            not isinstance(value, (str, int, float, bool, bytes, type(None)))
            and id(value) in opaque_host_ids
        )
        else policy.sanitize(
            value, calling_agent=calling_agent, target_tool=target_tool
        )
        if isinstance(value, str)
        else {
            k: _sanitize_nested_arguments(
                v,
                policy,
                calling_agent,
                target_tool,
                opaque_host_paths,
                opaque_host_ids,
                (*path, k),
            )
            for k, v in value.items()
        }
        if isinstance(value, dict)
        else [
            _sanitize_nested_arguments(
                v,
                policy,
                calling_agent,
                target_tool,
                opaque_host_paths,
                opaque_host_ids,
                (*path, idx),
            )
            for idx, v in enumerate(value)
        ]
        if isinstance(value, list)
        else value
    )
)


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
        core_managed_approval=False,
        defer_source_publication=False,
        mutates=None,
        parallel_safe_override=None,
        requires_skill=None,
        skill_catalog=None,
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
        self.requires_skill = requires_skill
        self.skill_catalog = skill_catalog
        self.return_direct = bool(return_direct)
        self.read_only, self.mutates = read_only, mutates
        self._parallel_safe_override = parallel_safe_override
        self.core_managed_approval = bool(core_managed_approval)
        self.defer_source_publication = bool(defer_source_publication)
        self._pending_source_values = []
        self.parameters_schema = parameters_schema or getattr(
            func, "parameters_schema", None
        )
        self.approval_granted = False
        self.raw_handles = bool(raw_handles or name in ("task", "delegate"))
        self._declared_approval = bool(req)
        self.secret_inputs = list(secret_inputs or getattr(func, "secret_inputs", []))
        self.unfoldable = bool(
            unfoldable
            or getattr(func, "unfoldable", False)
            or getattr(func, "x_ish_unfoldable", False)
        )
        self.unfold_strategy = (
            unfold_strategy
            or getattr(func, "unfold_strategy", None)
            or getattr(func, "x_ish_unfold_strategy", None)
        )

    def available_to_model(self):
        if self.requires_skill is None:
            return True
        return bool(
            self.skill_catalog is not None
            and self.requires_skill in self.skill_catalog.active_skills
        )

    @property
    def parallel_safe(self):
        if self._parallel_safe_override is not None:
            return bool(self._parallel_safe_override)
        return bool(
            self.read_only
            and not (
                self.rref.interceptors
                and (
                    getattr(self.rref.interceptors, "_before_hooks", None)
                    or getattr(self.rref.interceptors, "_after_hooks", None)
                )
            )
            and self.rref.on_source_data is None
        )

    accepts_secret_at_path = lambda self, path: (
        (
            paths := [
                p
                for t in (self, getattr(self, "func", None))
                if t is not None
                for a in ("secret_input_paths", "secret_inputs", "x_ish_secret_inputs")
                if (val := getattr(t, a, None))
                for p in (val if isinstance(val, (list, tuple, set)) else [val])
            ]
        ),
        _ish_core.accepts_secret_path_py(
            json.dumps(paths, default=str),
            json.dumps(self.to_openai_tool(), default=str),
            path,
        ),
    )[-1]

    def to_openai_tool(self, minify: bool = True) -> dict[str, Any]:
        if hasattr(self.func, "to_openai_tool") and callable(self.func.to_openai_tool):
            schema = self.func.to_openai_tool(minify=minify)
            if isinstance(
                (
                    props := (
                        schema.get("function", {}).get("parameters", {})
                        if isinstance(schema, dict)
                        else {}
                    ).get("properties", {})
                ),
                dict,
            ):
                for path in self.secret_inputs:
                    isinstance(
                        props.get(
                            (
                                key := str(path)
                                .lstrip("$.")
                                .split(".", 1)[0]
                                .split("[", 1)[0]
                            )
                        ),
                        dict,
                    ) and props[key].__setitem__("x-ish-secret-input", True)
            return schema
        return {
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                **(
                    {"parameters": _provider_json_schema(self.parameters_schema)}
                    if self.parameters_schema
                    else {}
                ),
            },
        }

    is_approval_required = lambda self: (
        self._declared_approval
        if not (p := self.rref.require_approval)
        else bool(p.get(self.name, False))
        if isinstance(p, dict)
        else self.name in p
        if isinstance(p, (list, set, tuple))
        else bool(p(self.name))
        if callable(p)
        else bool(p)
    )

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
        self.rref.on_source_data and self.rref.on_source_data(self.name, source_value),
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
        self._run_before_hook(state),
        self._finish_invocation(state, self._execute_prepared_invocation(state)),
    )[-1]
    _ish_uses_staged_invocation = lambda self: True
    _ish_prepare_invocation = lambda self, arguments: self._prepare_invocation(
        dict(arguments)
    )
    _ish_normalize_invocation = lambda self, state: self._normalize_invocation(state)
    _ish_before_invocation = lambda self, state: self._run_before_hook(state)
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
        (
            not self.core_managed_approval
            and self.is_approval_required()
            and (not self.approval_granted)
        )
        and (_ for _ in ()).throw(
            ApprovalRequired(
                reason=f"Action '{self.name}' requires manual approval",
                snapshot_id=_ish_core.generate_id_py("snap_", 8),
                action=ToolCall(name=self.name, arguments=ak),
            )
        ),
        (
            (
                has_bef := bool(
                    self.rref.interceptors
                    and getattr(self.rref.interceptors, "_before_hooks", None)
                )
            ),
            (
                has_aft := bool(
                    self.rref.interceptors
                    and getattr(self.rref.interceptors, "_after_hooks", None)
                )
            ),
        ),
        {
            "arguments": ak,
            "worker_id": wid,
            "opaque_host_paths": set(),
            "opaque_host_ids": set(),
            "context": None,
            "has_before": has_bef,
            "has_after": has_aft,
            "short_circuit": None,
        },
    )[-1]
    _normalize_invocation = lambda self, state: (
        (
            (ak := state["arguments"]),
            (wid := state["worker_id"]),
            (opaque_host_paths := set()),
            (opaque_host_ids := set()),
        ),
        (
            raw := (
                self.name in ("task", "delegate")
                or getattr(self.func, "raw_handles", False)
                or getattr(self, "raw_handles", False)
            )
        ),
        (
            dk := (
                ak
                if raw
                else self.rref._dereference_value(
                    ak,
                    self.name,
                    worker_id=wid,
                    fail_closed=True,
                    _opaque_host_paths=opaque_host_paths,
                    _opaque_host_ids=opaque_host_ids,
                )
            )
        ),
        ((opaque_host_paths := set()), (opaque_host_ids := set())) if raw else None,
        _tc(
            lambda: [
                (pn in dk and isinstance(dk[pn], str))
                and dk.__setitem__(
                    pn,
                    int(dk[pn])
                    if pv.annotation is int
                    else dk[pn].lower() in ("true", "1", "yes")
                    if pv.annotation is bool
                    else float(dk[pn])
                    if pv.annotation is float
                    else dk[pn],
                )
                for pn, pv in inspect.signature(self.func).parameters.items()
            ],
            lambda _e: None,
            Exception,
        ),
        _tc(
            lambda: [
                (pn in dk and isinstance(dk[pn], list))
                and pv.annotation is bytes
                and dk.__setitem__(pn, bytes(dk[pn]))
                for pn, pv in inspect.signature(self.func).parameters.items()
            ],
            lambda _e: None,
            Exception,
        ),
        state.update(
            arguments=dk,
            opaque_host_paths=opaque_host_paths,
            opaque_host_ids=opaque_host_ids,
        ),
        (state["has_before"] or state["has_after"])
        and state.__setitem__(
            "context",
            LifecycleContext(
                trace_id=f"tr_{id(self)}",
                entity_type=EntityType.TOOL,
                entity_name=self.name,
                input_payload=dk,
            ),
        ),
        None,
    )[-1]

    def _run_before_hook(self, state: dict[str, Any]) -> None:
        if not state["has_before"] or (ctx := state["context"]) is None:
            return
        try:
            _run_python_awaitable(self.rref.interceptors.emit_before(ctx))
        except _PASSTHROUGH_EXCS:
            raise
        except Exception as exc:
            state["short_circuit"] = (
                f"Tool Execution Error: {type(exc).__name__}: {str(exc).strip().replace(chr(10), ' ')}"
            )
            state["execution_error"] = state["short_circuit"]
            return
        ctx.input_payload is not None and state.__setitem__(
            "arguments", ctx.input_payload
        )

    def _execute_prepared_invocation(self, state: dict[str, Any]) -> str:
        if state["short_circuit"] is not None:
            state["run_after"] = False
            return state["short_circuit"]
        dk, opaque_host_paths, opaque_host_ids = (
            state["arguments"],
            state["opaque_host_paths"],
            state["opaque_host_ids"],
        )
        (
            dk := self.rref.secret_masker.unmask(
                dk,
                calling_agent=self.rref.agent_name,
                target_tool=self.name,
                policy=self.rref.data_plane_policy,
                tool_backend=self,
                _opaque_host_ids=opaque_host_ids,
                _skip_plain_policy_sanitization=self.rref._rust_literal_sanitization,
            )
        ) if self.rref.secret_masker else (
            forged_path := _ish_core.find_forged_secret_path_py(
                dk, opaque_host_paths, opaque_host_ids
            )
        ) is not None and (_ for _ in ()).throw(
            SecurityPolicyError(
                f"SecurityPolicyError: Forged or unissued secret reference detected in arguments to '{self.name}' at path '{forged_path}' without active session manifest"
            )
        )
        dk = (
            (
                _ish_core.sanitize_nested_data_plane_py(
                    dk,
                    self.rref.data_plane_policy.to_native(),
                    opaque_host_paths,
                    opaque_host_ids,
                )
                if self.rref.data_plane_policy.policy_engine is None
                else _sanitize_nested_arguments(
                    dk,
                    self.rref.data_plane_policy,
                    self.rref.agent_name,
                    self.name,
                    opaque_host_paths,
                    opaque_host_ids,
                )
            )
            if self.rref.data_plane_policy
            and (
                getattr(self.rref.data_plane_policy, "mask_secrets", False)
                or getattr(self.rref.data_plane_policy, "mask_pii", False)
                or self.rref.sanitize_literal_arguments
            )
            and not self.rref._rust_literal_sanitization
            else dk
        )
        not self.raw_handles and _check_tool_input_guardrails(
            self.rref._tool_input_guardrails, dk
        )
        callback_token = _inside_native_tool_callback.set(True)
        try:
            r = self.func(**dk)
            r = _run_python_awaitable(r) if inspect.isawaitable(r) else r
        except _PASSTHROUGH_EXCS:
            raise
        except Exception as exc:
            r = f"Tool Execution Error: {type(exc).__name__}: {str(exc).strip().replace(chr(10), ' ')}"
            state["_execution_failed"] = True
        finally:
            _inside_native_tool_callback.reset(callback_token)
        sr = source_value = (
            self.rref.secret_masker.mask(str(r), provenance=self.name)
            if self.rref.secret_masker
            else str(r)
        )
        state.pop("_execution_failed", False) and state.__setitem__(
            "execution_error", sr
        )
        if (
            self.rref.auto_virtualize
            and (not getattr(self.rref, "_rust_auto_virtualize", False))
            and (len(sr) > self.rref.virtualize_threshold)
        ):
            if hasattr(self.rref.blob_table, "store"):
                try:
                    sr = json.dumps(
                        {
                            "status": "stored",
                            "handle": self.rref.blob_table.store(
                                sr.encode("utf-8")
                            ).replace("$BLOB:", "$DATA:"),
                        }
                    )
                except Exception as exc:
                    sr = f"BlobTable persistence failure: {exc}"
            else:
                sr = "Cannot virtualize tool output: No BlobTable configured to store backing payload."
        self._pending_source_values.append(
            source_value
        ) if self.defer_source_publication else state.__setitem__(
            "source_value", source_value
        )
        state["run_after"] = True
        return sr

    _finish_invocation = lambda self, state, sr: (
        (
            ctx.complete(output=sr),
            _run_python_awaitable(self.rref.interceptors.emit_after(ctx)),
            (sr := str(ctx.output_payload)) if ctx.output_payload is not None else None,
        )
        if state.get("run_after", False)
        and state["has_after"]
        and ((ctx := state["context"]) is not None)
        else None,
        not self.defer_source_publication
        and (
            _check_tool_output_guardrails(self.rref._tool_output_guardrails, sr),
            (sv := state.get("source_value")) is not None
            and self._publish_source_value(sv),
        ),
        sr,
    )[-1]


class _WrappedModel:
    def __init__(self, inner, rref, timeout=None):
        self.inner, self.rref, self.timeout = (inner, rref, timeout)
        self._native_model_contexts = {}
        self._sync_generate, self._async_generate = (
            getattr(inner, "_generate_sync", None),
            getattr(inner, "generate", None),
        )
        self._sync_signature, self._async_signature = (
            self._signature(self._sync_generate),
            self._signature(self._async_generate),
        )

    @staticmethod
    def _signature(method):
        if not callable(method):
            return None
        try:
            sig = inspect.signature(method)
        except (TypeError, ValueError):
            return None
        return (
            None
            if any(
                (
                    p.kind is inspect.Parameter.VAR_KEYWORD
                    for p in sig.parameters.values()
                )
            )
            else frozenset(
                (
                    n
                    for n, p in sig.parameters.items()
                    if p.kind
                    in (
                        inspect.Parameter.POSITIONAL_OR_KEYWORD,
                        inspect.Parameter.KEYWORD_ONLY,
                    )
                )
            )
        )

    @staticmethod
    def _invoke(method, signature, messages, tools, kwargs):
        if signature is None or not (
            tools is not None
            and "tools" not in signature
            or any((n not in signature for n in kwargs))
        ):
            return (
                method(messages, tools=tools, **kwargs)
                if tools is not None
                else method(messages, **kwargs)
            )
        ck = {
            **{n: v for n, v in kwargs.items() if n in signature},
            **({"tools": tools} if tools is not None and "tools" in signature else {}),
        }
        return method(messages, **ck) if ck else method(messages)

    def _ish_rust_model_config(self):
        if not callable((cfg := getattr(self.inner, "_ish_rust_model_config", None))):
            return None
        val, valid = (cfg(), {"openai_chat", "anthropic", "gemini", "openai_responses"})
        val = (
            _override_provider_timeout(val, self.timeout)
            if self.timeout is not None
            else val
        )
        return (
            val
            if isinstance(val, dict)
            and (
                not val
                or set(val).issubset({"timeout"})
                or isinstance(val.get("providers"), list)
                and val["providers"]
                and all((p.get("provider") in valid for p in val["providers"]))
                or val.get("provider") in valid
            )
            else None
        )

    def _before_native_model(self, messages):
        call_id = None
        if isinstance(messages, dict) and "messages" in messages:
            call_id, messages = messages.get("call_id"), messages["messages"]
        self.rref.current_history = list(messages)
        if self.rref.interceptors and any(
            (
                getattr(self.rref.interceptors, name, None)
                for name in ("_before_hooks", "_after_hooks", "_error_hooks")
            )
        ):
            ctx = LifecycleContext(
                trace_id=f"tr_{call_id or id(self)}",
                entity_type=EntityType.MODEL,
                entity_name=getattr(self.inner, "model_name", "llm"),
                input_payload={"messages": messages},
            )
            if call_id is not None:
                self._native_model_contexts[call_id] = ctx
            if getattr(self.rref.interceptors, "_before_hooks", None):
                _run_python_awaitable(self.rref.interceptors.emit_before(ctx))

    def _after_native_model(self, response):
        details = _current_native_model_details.get()
        if details is not None and isinstance(response, dict):
            details.append(
                {
                    k: response.get(k)
                    for k in (
                        "provider",
                        "model",
                        "estimated_cost_usd",
                        "cost_rate_provenance",
                        "prompt_tokens",
                        "completion_tokens",
                        "latency_ms",
                    )
                }
            )
        call_id = response.get("call_id") if isinstance(response, dict) else None
        ctx = (
            self._native_model_contexts.pop(call_id, None)
            if call_id is not None
            else None
        )
        if (
            ctx is not None
            and self.rref.interceptors
            and getattr(self.rref.interceptors, "_after_hooks", None)
        ):
            ctx.complete(output=response)
            _run_python_awaitable(self.rref.interceptors.emit_after(ctx))

    def _on_native_model_error(self, event):
        call_id = event.get("call_id") if isinstance(event, dict) else None
        ctx = (
            self._native_model_contexts.pop(call_id, None)
            if call_id is not None
            else None
        )
        if (
            ctx is not None
            and self.rref.interceptors
            and getattr(self.rref.interceptors, "_error_hooks", None)
        ):
            ctx.complete(error=event.get("error", "Model call failed"))
            _run_python_awaitable(self.rref.interceptors.emit_error(ctx))

    def _generate_sync(self, messages, tools=None, **kwargs):
        return self.generate(messages, tools=tools, **kwargs)

    def generate(self, messages, tools=None, **kwargs):
        host_model_request = bool(
            getattr(self.inner, "__ish_host_model_provider__", False)
            and hasattr(messages, "messages")
            and hasattr(messages, "output_schema")
        )
        msgs = list(messages.messages if host_model_request else messages)
        self.rref.current_history = list(msgs)
        tools = (
            self.rref._get_active_tool_schemas()
            if tools is None and self.rref.primitives
            else tools
        )
        registry = self.rref.interceptors
        has_before = bool(registry and getattr(registry, "_before_hooks", None))
        has_after = bool(registry and getattr(registry, "_after_hooks", None))
        has_error = bool(registry and getattr(registry, "_error_hooks", None))
        has_chunks = bool(registry and getattr(registry, "_stream_chunk_hooks", None))
        ctx = (
            LifecycleContext(
                trace_id=f"tr_{id(self)}",
                entity_type=EntityType.MODEL,
                entity_name=getattr(self.inner, "model_name", "llm"),
                input_payload={"messages": msgs},
            )
            if has_before or has_after or has_error or has_chunks
            else None
        )

        if has_chunks and ctx is not None:
            existing_on_chunk = kwargs.get("on_chunk")

            def dispatch_chunk(chunk):
                result = None
                if callable(existing_on_chunk):
                    result = existing_on_chunk(chunk)
                registry.emit_stream_chunk(ctx, str(chunk))
                return result

            kwargs["on_chunk"] = dispatch_chunk

        try:
            if has_before and ctx is not None:
                _run_python_awaitable(registry.emit_before(ctx))
                if isinstance(ctx.input_payload, dict) and isinstance(
                    ctx.input_payload.get("messages"), list
                ):
                    msgs = ctx.input_payload["messages"]
            if host_model_request:
                # The host-provider contract is a single Rust-prepared request
                # object. Preserve it through the Python lifecycle wrapper;
                # treating it as the legacy iterable messages argument loses
                # tools/schema/options and raises when the request is iterated.
                request_type = type(messages)
                request = request_type(
                    messages=msgs,
                    tools=messages.tools,
                    output_schema=messages.output_schema,
                    options=messages.options,
                )
                res = self._async_generate(request)
                res = _run_python_awaitable(res) if inspect.isawaitable(res) else res
            elif callable(self._sync_generate):
                res = self._invoke(
                    self._sync_generate, self._sync_signature, msgs, tools, kwargs
                )
            elif callable(self._async_generate):
                res = self._invoke(
                    self._async_generate, self._async_signature, msgs, tools, kwargs
                )
                res = _run_python_awaitable(res) if inspect.isawaitable(res) else res
            else:
                raise TypeError("Model must provide a callable generate method")
        except BaseException as exc:
            if has_error and ctx is not None:
                ctx.complete(error=exc)
                _run_python_awaitable(registry.emit_error(ctx))
            raise

        if has_after and ctx is not None:
            ctx.complete(output=res)
            _run_python_awaitable(registry.emit_after(ctx))
            if ctx.output_payload is not None:
                res = ctx.output_payload
        return res

    __getattr__ = lambda self, name: getattr(self.inner, name)


class Runner:
    def __init__(
        self,
        model: Any,
        primitives: Optional[dict[str, Any]] = None,
        interceptors: Optional[Any] = None,
        persistence: Optional[Any] = None,
        max_turns: Optional[int] = None,
        artifact_barrier: bool = False,
        expected_artifacts: Optional[list[str]] = None,
        max_artifact_retries: int = 2,
        require_approval: Optional[Any] = None,
        auto_virtualize: bool = False,
        virtualize_threshold: int = 600,
        tombstone_observations: bool = False,
        tombstone_threshold: Optional[int] = None,
        data_plane_policy: Optional[Any] = None,
        blob_table: Optional[Any] = None,
        object_table: Optional[Any] = None,
        on_source_data: Optional[Callable[[str, str], None]] = None,
        max_unfolded_calls: int = 32,
        **kwargs: Any,
    ):
        _ish_core.validate_agent_config_options_py(json.dumps({
            "max_unfolded_calls": max_unfolded_calls,
            "context_window_tokens": kwargs.get("context_window_tokens"),
        }))
        known_secrets = kwargs.get("known_secrets")
        if known_secrets is not None and (
            not isinstance(known_secrets, list)
            or any(not isinstance(secret, str) for secret in known_secrets)
        ):
            raise TypeError("known_secrets must be a list of strings or None")
        self.max_unfolded_calls = max_unfolded_calls
        self.context_window_tokens = kwargs.get("context_window_tokens")
        self.skill_catalog = None
        self.resolve_source_data_in_rust_override = kwargs.get(
            "resolve_source_data_in_rust"
        )
        self.skip_rust_deref_override = kwargs.get("skip_rust_deref")
        self.structured_output_schema = kwargs.get("structured_output_schema")
        self.structured_output_retries = kwargs.get("structured_output_retries", 1)
        self.timeout = kwargs.get("timeout")
        (
            self.model,
            self.primitives,
            self.interceptors,
            self.persistence,
            self.max_turns,
        ) = (model, primitives or {}, interceptors, persistence, max_turns)
        self.context_offload = kwargs.get("context_offload")
        self.sanitize_literal_arguments = bool(
            kwargs.get("sanitize_literal_arguments", False)
        )
        self.native_lifecycle = kwargs.get("native_lifecycle")
        (
            self.artifact_barrier,
            self.expected_artifacts,
            self.max_artifact_retries,
            self.require_approval,
        ) = (
            artifact_barrier,
            expected_artifacts or [],
            max_artifact_retries,
            require_approval,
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
            self.on_source_data,
            self.blob_table,
            self.object_table,
        ) = (
            data_plane_policy,
            on_source_data,
            blob_table or _ish_core.NativeBlobTable(),
            object_table or _ish_core.NativeObjectTable(),
        )
        (
            self.max_cost_usd,
            self.max_total_tokens,
            self.on_budget_exceeded,
            self.enable_circuit_breaker,
        ) = (
            kwargs.get("max_cost_usd"),
            kwargs.get("max_total_tokens"),
            kwargs.get("on_budget_exceeded", "summarize_and_exit"),
            kwargs.get("enable_circuit_breaker", False),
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
        self.guardrails = kwargs.get("guardrails") or {}
        self.native_subagents = kwargs.get("native_subagents") or []
        self.max_depth = kwargs.get("max_depth", 3)
        self.pass_by_reference = kwargs.get("pass_by_reference", False)
        self.preset = kwargs.get("preset")
        self.sovereign = kwargs.get("sovereign", False)
        _mk_gr = lambda k: (
            [
                _ish_core.NativeGuardrailChecker(
                    list(it.get("denied_commands", [])),
                    list(it.get("blocked_keywords", [])),
                )
                for it in (
                    self.guardrails.get(k, [])
                    if isinstance(self.guardrails, dict)
                    else []
                )
                if isinstance(it, dict)
            ]
            if isinstance(self.guardrails, dict)
            and isinstance(self.guardrails.get(k, []), list)
            else []
        )
        self._tool_input_guardrails, self._tool_output_guardrails = (
            _mk_gr("tool_input"),
            _mk_gr("tool_output"),
        )
        (
            self.secret_masker,
            self.speculative_draft_model,
            self.speculative_gate,
            self.context_compaction,
        ) = (
            kwargs.get("secret_masker"),
            kwargs.get("speculative_draft_model"),
            kwargs.get("speculative_gate", "read_only"),
            kwargs.get("context_compaction", False),
        )
        self.known_secrets = (
            None
            if kwargs.get("known_secrets") is None
            else list(kwargs["known_secrets"])
        )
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
        self._rust_literal_sanitization = bool(self.sanitize_literal_arguments)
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

    def _dereference_value(
        self,
        val: Any,
        target_tool: str,
        worker_id: Optional[int] = None,
        fail_closed: bool = False,
        _opaque_host_paths: Optional[set[tuple[Any, ...]]] = None,
        _opaque_host_ids: Optional[set[int]] = None,
        _path: tuple[Any, ...] = (),
    ) -> Any:
        wid = (
            worker_id
            if worker_id is not None
            else _current_worker_id.get()
            or (val.get("worker_id") if isinstance(val, dict) else None)
        )
        pair = self._active_register_pair(wid)
        l_src, i_src = (
            pair
            if pair is not None
            else (
                self._worker_source.get(wid, self._source_data)
                if wid is not None
                else self._source_data,
                self._worker_inherited.get(wid, self._inherited_source_data)
                if wid is not None
                else self._inherited_source_data,
            )
        )
        if isinstance(val, str) and val.startswith("$"):
            if val.startswith("$SOURCE_DATA:") or val == "$SOURCE_DATA":
                sk = val[13:] if val.startswith("$SOURCE_DATA:") else None
                (
                    (
                        (src := (l_src or i_src)),
                        (scope_name := ("local" if l_src else "inherited")),
                    ),
                    (sk := next(iter(src.keys())))
                    if len(src) == 1
                    else len(src) > 1
                    and (_ for _ in ()).throw(
                        AmbiguityError(
                            f"Ambiguous $SOURCE_DATA reference with multiple eligible {scope_name} sources: {sorted(src.keys())}. Use explicit $SOURCE_DATA:<tool_name>.",
                            handle=val,
                        )
                    ),
                ) if sk is None else None
                (
                    self.data_plane_policy
                    and sk
                    and (not getattr(self, "_rust_policy_enforced", False))
                    and (
                        not self.data_plane_policy.check_access(
                            calling_agent=self.agent_name,
                            source_tool=sk,
                            target_tool=target_tool,
                        )
                    )
                ) and (_ for _ in ()).throw(
                    DataPlanePolicyViolationError(
                        f"Access denied: {self.agent_name} cannot access register '{sk}'",
                        agent_name=self.agent_name,
                        source_tool=sk,
                    )
                )
                if (
                    d := (
                        (l_src.get(sk) if sk else None)
                        or (i_src.get(sk) if sk else None)
                    )
                ) is None:
                    fail_closed and (_ for _ in ()).throw(
                        MissingHandleError(
                            f"Register '{val}' is empty or unregistered before invoking '{target_tool}'",
                            handle=val,
                        )
                    )
                    return val
                return (
                    self.data_plane_policy.sanitize(
                        d,
                        calling_agent=self.agent_name,
                        source_tool=sk or "default",
                        target_tool=target_tool,
                    )
                    if self.data_plane_policy and isinstance(d, str)
                    else d
                )
            if val.startswith("$REF:"):
                (
                    self.data_plane_policy
                    and (not getattr(self, "_rust_policy_enforced", False))
                    and (
                        not self.data_plane_policy.check_access(
                            calling_agent=self.agent_name,
                            source_tool=val,
                            target_tool=target_tool,
                        )
                    )
                ) and (_ for _ in ()).throw(
                    DataPlanePolicyViolationError(
                        f"Access denied: {self.agent_name} cannot access ref '{val}'",
                        agent_name=self.agent_name,
                        source_tool=val,
                    )
                )
                if (
                    hasattr(self.object_table, "get")
                    and (res := self.object_table.get(val)) is not None
                ):
                    _opaque_host_paths is not None and _opaque_host_paths.add(_path)
                    _opaque_host_ids is not None and _opaque_host_ids.add(id(res))
                    return (
                        self.data_plane_policy.sanitize(
                            res,
                            calling_agent=self.agent_name,
                            source_tool=val,
                            target_tool=target_tool,
                        )
                        if isinstance(res, str) and self.data_plane_policy
                        else res
                    )
                fail_closed and (_ for _ in ()).throw(
                    MissingHandleError(
                        f"Reference '{val}' not found or expired in ObjectTable before invoking '{target_tool}'",
                        handle=val,
                    )
                )
                return val
            if val.startswith("$BLOB:") or val.startswith("$DATA:"):
                (
                    self.data_plane_policy
                    and (not getattr(self, "_rust_policy_enforced", False))
                    and (
                        not self.data_plane_policy.check_access(
                            calling_agent=self.agent_name,
                            source_tool=val,
                            target_tool=target_tool,
                        )
                    )
                ) and (_ for _ in ()).throw(
                    DataPlanePolicyViolationError(
                        f"Access denied: {self.agent_name} cannot access handle '{val}'",
                        agent_name=self.agent_name,
                        source_tool=val,
                    )
                )
                resolved = None
                if val.startswith("$BLOB:") and hasattr(self.blob_table, "get"):
                    try:
                        blob_value = self.blob_table.get(val)
                    except (KeyError, ValueError):
                        blob_value = None
                    if blob_value is not None:
                        try:
                            resolved = (
                                blob_value.decode("utf-8")
                                if isinstance(blob_value, (bytes, bytearray))
                                else str(blob_value)
                            )
                        except UnicodeDecodeError:
                            # Binary blobs are opaque to JSON, but Python tool
                            # callbacks can consume them as native bytes. Keep
                            # the exact payload and let the callable's declared
                            # parameter type determine whether that is valid.
                            if self.data_plane_policy is not None:
                                raise DataPlanePolicyError(
                                    f"binary payload from '{val}' cannot be sanitized before invoking '{target_tool}'"
                                )
                            resolved = bytes(blob_value)
                if val.startswith("$DATA:"):
                    for k in (val, val.replace("$DATA:", "$BLOB:")):
                        if (
                            hasattr(self.blob_table, "get_str")
                            and (s := self.blob_table.get_str(k)) is not None
                        ):
                            resolved = s
                            break
                        if hasattr(self.blob_table, "get"):
                            try:
                                r = self.blob_table.get(k)
                            except (KeyError, ValueError):
                                r = None
                            if r is not None:
                                try:
                                    resolved = (
                                        r.decode("utf-8")
                                        if isinstance(r, (bytes, bytearray))
                                        else str(r)
                                    )
                                except UnicodeDecodeError:
                                    continue
                                break
                        if isinstance(self.object_table, _ish_core.NativeObjectTable):
                            s = self.object_table.get_str(k)
                            if s is not None:
                                resolved = s
                                break
                            if self.object_table.contains(k):
                                binary = self.object_table.get(k)
                                if binary is not None:
                                    if self.data_plane_policy is not None:
                                        raise DataPlanePolicyError(
                                            f"binary payload from '{val}' cannot be sanitized before invoking '{target_tool}'"
                                        )
                                    resolved = bytes(binary)
                                    break
                                fail_closed and (_ for _ in ()).throw(
                                    MissingHandleError(
                                        f"Data handle '{val}' cannot be resolved in BlobTable or ObjectTable before invoking '{target_tool}'",
                                        handle=val,
                                    )
                                )
                                return val
                        elif (
                            hasattr(self.object_table, "get_str")
                            and (s := self.object_table.get_str(k)) is not None
                        ):
                            resolved = s
                            break
                        if (
                            hasattr(self.object_table, "get")
                            and (o := self.object_table.get(k)) is not None
                        ):
                            resolved = o
                            break
                if resolved is not None:
                    return (
                        self.data_plane_policy.sanitize(
                            resolved,
                            calling_agent=self.agent_name,
                            source_tool=val,
                            target_tool=target_tool,
                        )
                        if isinstance(resolved, str) and self.data_plane_policy
                        else resolved
                    )
                fail_closed and (_ for _ in ()).throw(
                    MissingHandleError(
                        f"Handle '{val}' cannot be resolved before invoking '{target_tool}'",
                        handle=val,
                    )
                )
                return val
            return val
        return (
            {
                k: self._dereference_value(
                    v,
                    target_tool,
                    worker_id=wid,
                    fail_closed=fail_closed,
                    _opaque_host_paths=_opaque_host_paths,
                    _opaque_host_ids=_opaque_host_ids,
                    _path=(*_path, k),
                )
                for k, v in val.items()
            }
            if isinstance(val, dict)
            else [
                self._dereference_value(
                    it,
                    target_tool,
                    worker_id=wid,
                    fail_closed=fail_closed,
                    _opaque_host_paths=_opaque_host_paths,
                    _opaque_host_ids=_opaque_host_ids,
                    _path=(*_path, idx),
                )
                for idx, it in enumerate(val)
            ]
            if isinstance(val, list)
            else val
        )

    def _build_native_runner(
        self,
        barrier_active: bool,
        artifacts: list[str],
        structured_output_schema: Optional[dict[str, Any]] = None,
        structured_output_retries: int = 1,
        timeout: Optional[float] = None,
        known_secrets: Optional[list[str]] = None,
    ) -> Any:
        effective_known_secrets = (
            self.known_secrets if known_secrets is None else known_secrets
        )
        if effective_known_secrets is not None and (
            not isinstance(effective_known_secrets, list)
            or any(not isinstance(secret, str) for secret in effective_known_secrets)
        ):
            raise TypeError("known_secrets must be a list of strings or None")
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
        bt_nat = getattr(self.blob_table, "_native", None)
        native_blob_table = (
            bt_nat
            if isinstance(bt_nat, _ish_core.NativeBlobTable)
            else self.blob_table
            if isinstance(self.blob_table, _ish_core.NativeBlobTable)
            else None
        )
        native_object_table = getattr(
            self.object_table,
            "_native",
            self.object_table
            if isinstance(self.object_table, _ish_core.NativeObjectTable)
            else None,
        )
        native_persistence = (
            getattr(self.persistence, "_native", None)
            if isinstance(
                getattr(self.persistence, "_native", None),
                _ish_core.NativeSqliteWalLogger,
            )
            else None
        )
        self._rust_auto_virtualize = rust_auto_virtualize = bool(
            self.auto_virtualize and native_blob_table is not None
        )
        resolve_source_data_in_rust = (
            self.resolve_source_data_in_rust_override
            if self.resolve_source_data_in_rust_override is not None
            else bool(
                native_blob_table is not None
                or isinstance(native_object_table, _ish_core.NativeObjectTable)
                or isinstance(native_policy, _ish_core.NativeDataPlanePolicy)
            )
        )
        skip_rust_deref = (
            self.skip_rust_deref_override
            if self.skip_rust_deref_override is not None
            else False
        )
        has_hooks = bool(
            self.interceptors
            and (
                getattr(self.interceptors, "_before_hooks", None)
                or getattr(self.interceptors, "_after_hooks", None)
            )
        )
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
            and (not has_hooks)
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
                        bool(
                            getattr(p, "raw_handles", getattr(f, "raw_handles", False))
                        ),
                        tuple(
                            getattr(p, "secret_inputs", getattr(f, "secret_inputs", ()))
                            or ()
                        ),
                        bool(
                            getattr(p, "unfoldable", getattr(f, "unfoldable", False))
                            or getattr(
                                p,
                                "x_ish_unfoldable",
                                getattr(f, "x_ish_unfoldable", False),
                            )
                        ),
                        getattr(
                            p, "unfold_strategy", getattr(f, "unfold_strategy", None)
                        )
                        or getattr(
                            p,
                            "x_ish_unfold_strategy",
                            getattr(f, "x_ish_unfold_strategy", None),
                        ),
                        getattr(p, "return_direct", False),
                        bool(getattr(p, "read_only", getattr(f, "read_only", True))),
                        bool(
                            getattr(
                                p,
                                "mutates",
                                getattr(
                                    f,
                                    "mutates",
                                    not getattr(
                                        p, "read_only", getattr(f, "read_only", True)
                                    ),
                                ),
                            )
                        ),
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
            bool(self.context_compaction and self.context_compaction != "off"),
            self.compaction_turn_threshold,
            bool(self.tombstone_observations),
            bool(self.auto_virtualize),
            self.virtualize_threshold,
            rust_auto_virtualize,
            resolve_source_data_in_rust,
            self.tombstone_threshold,
            bool(self.enable_circuit_breaker),
            bool(self._rust_literal_sanitization),
            id(self.secret_masker) if self.secret_masker else None,
            id(self.data_plane_policy) if self.data_plane_policy else None,
            id(self.native_lifecycle) if self.native_lifecycle else None,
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
            getattr(self, "max_unfolded_calls", 32),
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
            "sovereign": self.sovereign,
            **(
                {"known_secrets": effective_known_secrets}
                if effective_known_secrets is not None
                else {}
            ),
            "speculative_draft_model": rust_draft_model,
            "speculative_gate": self.speculative_gate,
            "context_compaction": bool(
                self.context_compaction and self.context_compaction != "off"
            ),
            "context_offload": self.context_offload,
            "compaction_turn_threshold": self.compaction_turn_threshold,
            "context_window_tokens": self.context_window_tokens,
            "tombstone_observations": bool(self.tombstone_observations),
            "tombstone_threshold": self.tombstone_threshold,
            "auto_virtualize": rust_auto_virtualize,
            "virtualize_threshold": self.virtualize_threshold,
            "enable_circuit_breaker": bool(self.enable_circuit_breaker),
            "agent_name": self.agent_name,
            "max_unfolded_calls": getattr(self, "max_unfolded_calls", 32),
            "max_total_tokens": self.max_total_tokens,
            "max_cost_usd": self.max_cost_usd,
            "prompt_cost_per_million_tokens": self.prompt_cost_per_million_tokens,
            "completion_cost_per_million_tokens": self.completion_cost_per_million_tokens,
            "cached_prompt_cost_per_million_tokens": self.cached_prompt_cost_per_million_tokens,
            "cache_write_cost_per_million_tokens": self.cache_write_cost_per_million_tokens,
            "cost_rate_provenance": self.cost_rate_provenance,
            "on_budget_exceeded": self.on_budget_exceeded,
            "guardrails": self.guardrails,
            "skip_rust_deref": skip_rust_deref,
            "resolve_source_data_in_rust": resolve_source_data_in_rust,
            "inherited_source_data": dict(self.inherited_source_data),
            "initial_source_data": dict(self.source_data),
            "worker_id": _current_worker_id.get(),
            "allow_event_loop_sync": allow_event_loop_sync,
            "structured_output_schema": structured_output_schema,
            "structured_output_retries": structured_output_retries,
            "subagents": self.native_subagents,
            "max_depth": self.max_depth,
            "pass_by_reference": self.pass_by_reference,
            "sanitize_literal_arguments": self._rust_literal_sanitization,
        }
        nr = _ish_core.NativeRunner(
            model=_WrappedModel(self.model, self, timeout),
            tools=list(self._wrapped_tools().values()),
            max_turns=self.max_turns,
            artifact_barrier=barrier_active,
            expected_artifacts=artifacts,
            max_artifact_retries=self.max_artifact_retries,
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
            raw_handles=getattr(p, "raw_handles", getattr(f, "raw_handles", False))
            or name in ("task", "delegate"),
            secret_inputs=getattr(
                p, "secret_inputs", getattr(f, "secret_inputs", None)
            ),
            unfoldable=getattr(p, "unfoldable", getattr(f, "unfoldable", False))
            or getattr(p, "x_ish_unfoldable", getattr(f, "x_ish_unfoldable", False)),
            unfold_strategy=getattr(
                p, "unfold_strategy", getattr(f, "unfold_strategy", None)
            )
            or getattr(
                p, "x_ish_unfold_strategy", getattr(f, "x_ish_unfold_strategy", None)
            ),
            exposed_to_model=getattr(p, "entity_type", None) != EntityType.SUBAGENT,
            parameters_schema=getattr(p, "parameters_schema", None),
            return_direct=getattr(p, "return_direct", False),
            read_only=getattr(p, "read_only", getattr(f, "read_only", None)),
            core_managed_approval=True,
            defer_source_publication=True,
            mutates=getattr(p, "mutates", getattr(f, "mutates", None)),
            parallel_safe_override=getattr(
                p, "parallel_safe", getattr(f, "parallel_safe", None)
            ),
            requires_skill=getattr(p, "requires_skill", None),
            skill_catalog=self.skill_catalog,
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
            ctx.complete(output=span["output"])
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
            (
                result_type is not None
                and (
                    structured_output_schema is not None
                    or self.structured_output_schema is not None
                )
            ) and (_ for _ in ()).throw(
                ValueError(
                    "Specify either result_type or structured_output_schema, not both"
                )
            )
            effective_schema = (
                structured_output_schema
                if structured_output_schema is not None
                else extract_schema_for_type(result_type)[0]
                if result_type
                else self.structured_output_schema
            )
            effective_retries = (
                structured_output_retries
                if structured_output_retries is not None
                else 1
                if result_type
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
            data=parse_structured_output(result_type, final_content)
            if result_type
            else None,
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
