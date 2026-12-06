import asyncio, inspect, json
from contextvars import copy_context
from typing import Any, Callable, Optional, Union
from ish import _ish_core
from .base import BasePrimitive
from .types import ApprovalRequired, EntityType, ToolCall
from ish.integrations.persistence import resolve_persistence


def condition(op: str, path: str, value: Any = None) -> dict[str, Any]:
    """Build a JSON predicate evaluated by Rust during workflow routing."""
    return {"op": op, "path": path, **({} if value is None else {"value": value})}


class Condition:
    """JSON predicate builders for Rust-owned workflow routing."""
    eq = staticmethod(lambda path, value: condition("eq", path, value))
    ne = staticmethod(lambda path, value: condition("ne", path, value))
    gt = staticmethod(lambda path, value: condition("gt", path, value))
    gte = staticmethod(lambda path, value: condition("gte", path, value))
    lt = staticmethod(lambda path, value: condition("lt", path, value))
    lte = staticmethod(lambda path, value: condition("lte", path, value))
    contains = staticmethod(lambda path, value: condition("contains", path, value))
    in_ = staticmethod(lambda path, values: condition("in", path, values))
    not_in = staticmethod(lambda path, values: condition("not_in", path, values))
    starts_with = staticmethod(lambda path, value: condition("starts_with", path, value))
    exists = staticmethod(lambda path: condition("exists", path))
    is_empty = staticmethod(lambda path: condition("is_empty", path))
    all = staticmethod(lambda *items: {"all": list(items)})
    any = staticmethod(lambda *items: {"any": list(items)})
    not_ = staticmethod(lambda item: {"not": item})

class Step:
    __init__ = lambda self, name, fn: (
        (setattr(self, "name", name), setattr(self, "fn", fn)),
        None,
    )[-1]






class StepPrimitive(Step):
    def __init__(
        self,
        func: Callable[..., Any],
        name: Optional[str] = None,
        description: Optional[str] = None,
        requires_approval: Optional[bool] = None,
        retries: Optional[int] = None,
        backoff_seconds: Optional[float] = None,
        backoff_factor: Optional[float] = None,
    ):
        super().__init__(name or getattr(func, "__name__", "step"), func)
        self.func, self.name = (func, name or getattr(func, "__name__", "step"))
        (
            self.description,
            self.requires_approval,
            self.retries,
            self.backoff_seconds,
            self.backoff_factor,
        ) = (
            description or getattr(func, "__doc__", "") or f"Step: {self.name}",
            requires_approval,
            retries,
            backoff_seconds,
            backoff_factor,
        )

step = (
    lambda func=None, *, name=None, description=None, requires_approval=None, retries=None, backoff_seconds=None, backoff_factor=None: (
        (
            (
                dec := (
                    lambda fn: StepPrimitive(
                        fn,
                        name=name,
                        description=description,
                        requires_approval=requires_approval,
                        retries=retries,
                        backoff_seconds=backoff_seconds,
                        backoff_factor=backoff_factor,
                    )
                )
            ),
            dec if func is None else dec(func),
        )[-1]
    )
)


class DurableWorkflow(BasePrimitive):
    def __init__(
        self,
        func_or_class_or_steps: Optional[list[Any]] = None,
        name: Optional[str] = None,
        description: Optional[str] = None,
        persistence: Optional[Any] = None,
        workflow_id: Optional[str] = None,
        entry: Optional[str] = None,
    ):
        if func_or_class_or_steps is not None and not isinstance(func_or_class_or_steps, list):
            raise TypeError("DurableWorkflow accepts a list of steps or a graph entry")
        self.steps = func_or_class_or_steps or []
        native_steps = [
            (getattr(s, "name", "step"), getattr(s, "func", getattr(s, "fn", s)))
            for s in self.steps
        ]
        self._native = _ish_core.NativeWorkflow(native_steps) if self.steps else None
        self._native_eligible = all(
            not isinstance(item, StepPrimitive) and not inspect.iscoroutinefunction(fn)
            for item, (_, fn) in zip(self.steps, native_steps)
        )
        wn, wd = name or "workflow", description or "Workflow pipeline"
        super().__init__(
            func=self._invoke, name=wn, description=wd, entity_type=EntityType.WORKFLOW
        )
        self.persistence = resolve_persistence(persistence) if persistence is not None else None
        self._owns_persistence = isinstance(persistence, str)
        self.workflow_id = (
            workflow_id
            if workflow_id is not None
            else _ish_core.generate_id_py("wf_", 10)
        )
        self._graph_spec = ({"entry": entry, "nodes": [], "edges": {},
                             "conditional_edges": {}, "parallel_edges": {}, "reducers": {}}
                            if entry else None)
        self._graph_handlers: dict[str, Callable[..., Any]] = {}

    def entry(self, step_id: str) -> "DurableWorkflow":
        self._graph().update(entry=step_id)
        return self

    def _graph(self) -> dict[str, Any]:
        if self._graph_spec is None:
            self._graph_spec = {"entry": "", "nodes": [], "edges": {},
                                "conditional_edges": {}, "parallel_edges": {}, "reducers": {}}
        return self._graph_spec

    def add_step(self, step_id: str, handler: Union[str, Callable[..., Any]], **options: Any) -> "DurableWorkflow":
        name = handler if isinstance(handler, str) else step_id
        if not isinstance(handler, str):
            self._graph_handlers[name] = handler
        self._graph()["nodes"].append({"id": step_id, "kind": "step", "handler": name, **options})
        return self

    def add_node(self, step_id: str, handler: Union[str, Callable[..., Any]], **options: Any) -> "DurableWorkflow":
        return self.add_step(step_id, handler, **options)

    def add_join_step(self, step_id: str, handler: Union[str, Callable[..., Any]], **options: Any) -> "DurableWorkflow":
        return self.add_step(step_id, handler, join=True, **options)

    def add_join_node(self, step_id: str, handler: Union[str, Callable[..., Any]]) -> "DurableWorkflow":
        return self.add_join_step(step_id, handler)

    def add_map_step(self, step_id: str, handler: Union[str, Callable[..., Any]], items_path: str,
                     output_key: str, max_concurrency: int = 1, **options: Any) -> "DurableWorkflow":
        name = handler if isinstance(handler, str) else step_id
        if not isinstance(handler, str):
            self._graph_handlers[name] = handler
        self._graph()["nodes"].append({"id": step_id, "kind": "map_fan_out", "handler": name,
                                       "items_path": items_path, "output_key": output_key,
                                       "max_concurrency": max_concurrency, **options})
        return self

    def add_map_node(self, step_id: str, handler: Union[str, Callable[..., Any]], items_path: str,
                     output_key: str, max_concurrency: int = 1) -> "DurableWorkflow":
        return self.add_map_step(step_id, handler, items_path, output_key, max_concurrency)

    def add_edge(self, source: str, target: str) -> "DurableWorkflow":
        self._graph()["edges"].setdefault(source, []).append(target)
        return self

    def add_parallel(self, source: str, *targets: str) -> "DurableWorkflow":
        self._graph()["parallel_edges"][source] = list(targets)
        return self

    def add_parallel_edges(self, source: str, *targets: str) -> "DurableWorkflow":
        return self.add_parallel(source, *targets)

    def add_conditional(self, source: str, branches: list[dict[str, Any]], default: str) -> "DurableWorkflow":
        self._graph()["conditional_edges"][source] = {"branches": branches, "default": default}
        return self

    def add_conditional_edges(self, source: str, branches: list[dict[str, Any]], default: str) -> "DurableWorkflow":
        return self.add_conditional(source, branches, default)

    def set_reducer(self, field: str, reducer: str) -> "DurableWorkflow":
        self._graph()["reducers"][field] = reducer
        return self

    def max_steps(self, value: int) -> "DurableWorkflow":
        self._graph()["max_steps"] = value
        return self

    def with_max_steps(self, value: int) -> "DurableWorkflow":
        return self.max_steps(value)

    def compensate_on_failure(self, enabled: bool = True) -> "DurableWorkflow":
        self._graph()["compensate_on_failure"] = enabled
        return self

    def validate(self) -> dict[str, Any]:
        envelope = json.loads(_ish_core.ish_invoke_json_py(
            "workflow.graph.validate", json.dumps({"graph": self._graph_spec})
        ))
        if not envelope.get("ok"):
            raise ValueError(envelope.get("error", "Workflow validation failed"))
        return envelope["data"]

    async def close(self) -> None:
        if self._owns_persistence and self.persistence is not None:
            close = getattr(self.persistence, "close", None)
            if callable(close):
                result = close()
                if inspect.isawaitable(result):
                    await result

    async def _invoke(self, *args: Any, **kwargs: Any) -> Any:
        return await self.run(*args, **kwargs)

    async def run(
        self, *args: Any, workflow_id: Optional[str] = None, **kwargs: Any
    ) -> Any:
        if self._graph_spec is not None:
            caller_loop = asyncio.get_running_loop()
            bind_loop = getattr(self.persistence, "_bind_asyncio_loop", None)
            if callable(bind_loop):
                bind_loop(caller_loop)
            wf_id = workflow_id if workflow_id is not None else self.workflow_id
            handler = kwargs.pop("handler", None)
            if handler is None and len(args) > 1:
                handler = args[1]
            state = args[0] if args else {}
            state = {**state, **kwargs} if kwargs else dict(state)
            handlers = dict(self._graph_handlers)

            def dispatch(name: str, payload: dict[str, Any]) -> Any:
                fn = handlers.get(name)
                if fn is not None:
                    result = fn(payload)
                elif handler is not None:
                    result = handler(name, payload)
                else:
                    raise ValueError(f"No callback registered for workflow step '{name}'")
                if inspect.isawaitable(result):
                    if caller_loop.is_running():
                        return asyncio.run_coroutine_threadsafe(result, caller_loop).result()
                    return asyncio.run(result)
                return result

            if self.persistence is not None:
                await self.persistence.initialize()
            raw = await asyncio.to_thread(
                _ish_core.workflow_graph_run_py,
                json.dumps(self._graph_spec),
                wf_id,
                json.dumps(state),
                self.persistence._native,
                dispatch,
            )
            return json.loads(raw)

        wf_id = workflow_id if workflow_id is not None else self.workflow_id
        if self.steps:
            if self.persistence is not None:
                await self.persistence.initialize()
            state = args[0] if args else {}
            state = (
                dict(kwargs)
                if not args and kwargs
                else {**state, **kwargs}
                if kwargs
                else state
            )
            if self._native and self._native_eligible:
                return await asyncio.get_running_loop().run_in_executor(
                    None, self._native.run_sync, state
                )

            caller_loop = asyncio.get_running_loop()
            bind_loop = getattr(self.persistence, "_bind_asyncio_loop", None)
            native_persistence = getattr(self.persistence, "_native", None)
            if callable(bind_loop):
                bind_loop(caller_loop)
            owns_native_persistence = False
            if native_persistence is None or not hasattr(
                native_persistence, "prepare_host_callback_step"
            ):
                async def await_persistence_result(value: Any) -> Any:
                    return await value

                def persistence_dispatch(method: str, payload: dict[str, Any]) -> Any:
                    result = getattr(self.persistence, method)(**payload)
                    if inspect.isawaitable(result):
                        return asyncio.run_coroutine_threadsafe(
                            await_persistence_result(result), caller_loop
                        ).result()
                    return result

                native_persistence = _ish_core.NativeWorkflowPersistenceAdapter(
                    persistence_dispatch
                )
                owns_native_persistence = True
            callbacks: dict[str, Callable[..., Any]] = {}
            sequence_steps = []
            for index, item in enumerate(self.steps):
                fn = (
                    item.func
                    if isinstance(item, StepPrimitive)
                    else getattr(item, "func", getattr(item, "fn", item))
                )
                handler_id = str(index)
                name = getattr(item, "name", getattr(fn, "__name__", f"step_{index}"))
                callbacks[handler_id] = fn
                sequence_step = {
                    "name": name,
                    "handler_id": handler_id,
                    "durable": isinstance(item, StepPrimitive),
                }
                for option, attribute in (
                    ("requires_approval", "requires_approval"),
                    ("retries", "retries"),
                    ("backoff_seconds", "backoff_seconds"),
                    ("backoff_factor", "backoff_factor"),
                ):
                    value = getattr(item, attribute, None)
                    if value is not None:
                        sequence_step[option] = value
                sequence_steps.append(sequence_step)

            callback_error: list[BaseException | None] = [None]
            callback_future: list[Any | None] = [None]
            callback_context = copy_context()

            def dispatch(handler_id: str, payload: dict[str, Any]) -> Any:
                try:
                    fn = callbacks[handler_id]

                    async def call_on_loop() -> Any:
                        result = fn(payload)
                        return await result if inspect.isawaitable(result) else result

                    future = callback_context.copy().run(
                        asyncio.run_coroutine_threadsafe,
                        call_on_loop(),
                        caller_loop,
                    )
                    callback_future[0] = future
                    try:
                        result = future.result()
                    finally:
                        callback_future[0] = None
                    json.dumps(result, separators=(",", ":"), allow_nan=False)
                    callback_error[0] = None
                    return result
                except BaseException as error:
                    callback_error[0] = error
                    raise

            cancellation_token = _ish_core.NativeCancellationToken()
            try:
                native_run = asyncio.create_task(
                    asyncio.to_thread(
                        _ish_core.workflow_sequence_run_py,
                        wf_id,
                        json.dumps(state, separators=(",", ":"), allow_nan=False),
                        json.dumps(sequence_steps, separators=(",", ":"), allow_nan=False),
                        native_persistence.handle,
                        dispatch,
                        cancellation_token,
                    )
                )
                try:
                    raw = await asyncio.shield(native_run)
                except asyncio.CancelledError:
                    cancellation_token.cancel()
                    if callback_future[0] is not None:
                        callback_future[0].cancel()
                    try:
                        await asyncio.shield(native_run)
                    except BaseException:
                        pass
                    raise
                except BaseException:
                    raise_pending = getattr(native_persistence, "raise_pending_error", None)
                    if callable(raise_pending):
                        raise_pending()
                    if callback_error[0] is not None:
                        raise callback_error[0]
                    raise
            finally:
                if owns_native_persistence:
                    native_persistence.close()

            outcome = json.loads(raw)
            if outcome.get("status") == "pending_approval":
                step_name = outcome.get("step_name", "step")
                raise ApprovalRequired(
                    reason=f"Workflow step '{step_name}' requires manual approval.",
                    snapshot_id=outcome.get("snapshot_id", ""),
                    action=ToolCall(name=step_name, arguments={}),
                )
            return outcome["output"]

        raise ValueError("DurableWorkflow requires a step list or graph entry")

    async def __call__(self, *args: Any, **kwargs: Any) -> Any:
        return await self.run(*args, **kwargs)
