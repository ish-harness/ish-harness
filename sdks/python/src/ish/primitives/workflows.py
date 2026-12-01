import asyncio, inspect, json, time
from contextvars import ContextVar, copy_context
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

current_workflow_id: ContextVar[Optional[str]] = ContextVar(
    "current_workflow_id", default=None
)
current_workflow_persistence: ContextVar[Optional[Any]] = ContextVar(
    "current_workflow_persistence", default=None
)
current_workflow_positions: ContextVar[Optional[_ish_core.NativeWorkflowStepPositions]] = ContextVar(
    "current_workflow_positions", default=None
)
current_workflow_step_cache: ContextVar[Optional[dict[str, Any]]] = ContextVar(
    "current_workflow_step_cache", default=None
)


class Step:
    __init__ = lambda self, name, fn: (
        (setattr(self, "name", name), setattr(self, "fn", fn)),
        None,
    )[-1]


class BoundStepPrimitive:
    __init__ = lambda self, step, instance: (
        (setattr(self, "step", step), setattr(self, "instance", instance)),
        None,
    )[-1]

    async def __call__(self, *args: Any, **kwargs: Any) -> Any:
        return await self.step._call(self.instance, args, kwargs)

    name = property(lambda self: self.step.name)
    description = property(lambda self: self.step.description)


async def _run_rust_durable_callback_step(
    logger: Any,
    workflow_id: str,
    step_name: str,
    step_key: str,
    input_json: str,
    callback: Callable[[], Any],
    requires_approval: bool,
    retries: int,
    backoff_seconds: float,
    backoff_factor: float,
    arguments: dict[str, Any],
) -> Any:
    loop = asyncio.get_running_loop()
    callback_error: list[BaseException | None] = [None]
    callback_future: list[Any | None] = [None]

    def invoke(_payload: Any) -> Any:
        try:
            result = callback()
            if inspect.isawaitable(result):
                async def await_result() -> Any:
                    return await result

                future = asyncio.run_coroutine_threadsafe(await_result(), loop)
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
    native_run = asyncio.create_task(asyncio.to_thread(
        _ish_core.workflow_callback_step_run_py,
        logger.handle,
        workflow_id,
        step_name,
        step_key,
        input_json,
        invoke,
        requires_approval,
        retries,
        backoff_seconds,
        backoff_factor,
        cancellation_token,
    ))
    try:
        raw = await asyncio.shield(native_run)
    except asyncio.CancelledError:
        cancellation_token.cancel()
        if callback_future[0] is not None:
            callback_future[0].cancel()
        # Keep the host callback bridge and its user state alive until Rust
        # observes cancellation at an attempt/backoff boundary and returns.
        try:
            await asyncio.shield(native_run)
        except BaseException:
            pass
        raise
    except BaseException:
        raise_pending = getattr(logger, "raise_pending_error", None)
        if callable(raise_pending):
            raise_pending()
        if callback_error[0] is not None:
            raise callback_error[0]
        raise
    outcome = json.loads(raw)
    if outcome["status"] == "pending_approval":
        raise ApprovalRequired(
            reason=f"Workflow step '{step_name}' requires manual approval.",
            snapshot_id=outcome.get("snapshot_id") or "",
            action=ToolCall(name=step_name, arguments=arguments),
        )
    return outcome.get("output")


class StepPrimitive(Step):
    def __init__(
        self,
        func: Callable[..., Any],
        name: Optional[str] = None,
        description: Optional[str] = None,
        requires_approval: bool = False,
        retries: int = 0,
        backoff_seconds: float = 0.5,
        backoff_factor: float = 2.0,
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

    __get__ = lambda self, instance, owner=None: (
        self if instance is None else BoundStepPrimitive(self, instance)
    )

    async def __call__(self, *args: Any, **kwargs: Any) -> Any:
        return await self._call(None, args, kwargs)

    async def _call(
        self, instance: Any, args: tuple[Any, ...], kwargs: dict[str, Any]
    ) -> Any:
        invocation_args = ((instance,) if instance is not None else ()) + args
        wf_id, pers = (current_workflow_id.get(), current_workflow_persistence.get())
        if wf_id and pers:
            sk = kwargs.pop("_key", None) or kwargs.pop("step_key", None)
            in_pl, scache = (
                {"args": list(args), "kwargs": kwargs},
                current_workflow_step_cache.get(),
            )
            try:
                encoded_input = json.dumps(
                    in_pl, sort_keys=True, separators=(",", ":"), allow_nan=False
                )
            except (TypeError, ValueError) as exc:
                raise ValueError(
                    f"Workflow step '{self.name}' inputs must be JSON serializable for durable replay: {exc}"
                ) from exc
            if sk is None:
                positions = current_workflow_positions.get()
                pos = positions.next_position(self.name) if positions is not None else 0
                sk = _ish_core.workflow_step_replay_key_py(
                    self.name, pos, encoded_input
                )
            cache_key = _ish_core.workflow_step_cache_key_py(
                self.name, sk, encoded_input
            )
            if scache is not None and cache_key in scache:
                return scache[cache_key]
            nl = getattr(pers, "_native", None)
            if nl is None or not hasattr(nl, "prepare_host_callback_step"):
                loop = asyncio.get_running_loop()

                async def await_result(value):
                    return await value

                def dispatch(method, payload):
                    # Only host invocation and event-loop affinity live here.
                    # Rust constructs the payload and owns all step decisions.
                    callback = getattr(pers, method)
                    result = callback(**payload)
                    if inspect.isawaitable(result):
                        return asyncio.run_coroutine_threadsafe(await_result(result), loop).result()
                    return result

                nl = _ish_core.NativeWorkflowPersistenceAdapter(dispatch)
            callback = lambda: self.func(*invocation_args, **kwargs)
            out = await _run_rust_durable_callback_step(
                nl, wf_id, self.name, sk, encoded_input, callback,
                self.requires_approval, self.retries, self.backoff_seconds,
                self.backoff_factor, kwargs,
            )
            if scache is not None:
                scache[cache_key] = out
            return out
        r = self.func(*invocation_args, **kwargs)
        return await r if inspect.isawaitable(r) else r


step = (
    lambda func=None, *, name=None, description=None, requires_approval=False, retries=0, backoff_seconds=0.5, backoff_factor=2.0: (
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
        func_or_class_or_steps: Union[Callable[..., Any], type, list[Any], None] = None,
        name: Optional[str] = None,
        description: Optional[str] = None,
        persistence: Optional[Any] = None,
        workflow_id: Optional[str] = None,
        entry: Optional[str] = None,
        **kwargs: Any,
    ):
        (
            setattr(self, "steps", func_or_class_or_steps),
            (
                native_steps := [
                    (
                        getattr(s, "name", "step"),
                        getattr(s, "func", getattr(s, "fn", s)),
                    )
                    for s in self.steps
                ]
            ),
            setattr(self, "_native", _ish_core.NativeWorkflow(native_steps)),
            setattr(
                self,
                "_native_eligible",
                all(
                    (
                        not isinstance(si, StepPrimitive)
                        and (not inspect.iscoroutinefunction(fn))
                        for si, (_, fn) in zip(self.steps, native_steps)
                    )
                ),
            ),
            (
                (
                    tf := (
                        lambda *a, **k: self._native.run_sync(
                            a[0] if a and isinstance(a[0], dict) else {}
                        )
                    )
                ),
                (wn := (name or "workflow")),
                (wd := (description or "Workflow pipeline")),
            ),
        ) if isinstance(func_or_class_or_steps, list) else (
            (inst := func_or_class_or_steps()),
            not getattr(inst, "run", None)
            and (_ for _ in ()).throw(
                ValueError(
                    f"Workflow class '{func_or_class_or_steps.__name__}' must implement a 'run' method."
                )
            ),
            (
                setattr(self, "_native_eligible", False),
                (tf := inst.run),
                setattr(self, "steps", []),
                setattr(self, "_native", None),
                (wn := (name or func_or_class_or_steps.__name__)),
                (
                    wd := (
                        description
                        or func_or_class_or_steps.__doc__
                        or "Class-based workflow"
                    )
                ),
            ),
        ) if inspect.isclass(func_or_class_or_steps) else (
            setattr(self, "_native_eligible", False),
            (tf := func_or_class_or_steps),
            setattr(self, "steps", []),
            setattr(self, "_native", None),
            (wn := (name or getattr(func_or_class_or_steps, "__name__", "workflow"))),
            (
                wd := (
                    description
                    or getattr(func_or_class_or_steps, "__doc__", "")
                    or f"Workflow: {name or 'workflow'}"
                )
            ),
        )
        self._target_func = tf
        super().__init__(
            func=self._invoke, name=wn, description=wd, entity_type=EntityType.WORKFLOW
        )
        self.persistence = resolve_persistence(persistence)
        self._owns_persistence = persistence is None or isinstance(persistence, str)
        self.workflow_id = workflow_id or _ish_core.generate_id_py("wf_", 10)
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
            wf_id = workflow_id or self.workflow_id
            handler = kwargs.pop("handler", None)
            if handler is None and len(args) > 1:
                handler = args[1]
            state = args[0] if args and isinstance(args[0], dict) else {}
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

        pwf = current_workflow_id.get()
        wf_id = workflow_id or (
            f"{pwf}/{self.name}_{_ish_core.generate_id_py('', 6)}"
            if pwf
            else _ish_core.generate_id_py("wf_", 10)
        )
        if self.persistence:
            await self.persistence.initialize()
        wt, pt, ct, kct = (
            current_workflow_id.set(wf_id),
            current_workflow_persistence.set(self.persistence),
            current_workflow_positions.set(_ish_core.NativeWorkflowStepPositions()),
            current_workflow_step_cache.set({}),
        )
        try:
            if (self._native and self._native_eligible) or self.steps:
                state = args[0] if args and isinstance(args[0], dict) else {}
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
                if callable(bind_loop):
                    bind_loop(caller_loop)
                native_persistence = getattr(self.persistence, "_native", None)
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
                    sequence_steps.append(
                        {
                            "name": name,
                            "handler_id": handler_id,
                            "durable": isinstance(item, StepPrimitive),
                            "requires_approval": getattr(item, "requires_approval", False),
                            "retries": getattr(item, "retries", 0),
                            "backoff_seconds": getattr(item, "backoff_seconds", 0.5),
                            "backoff_factor": getattr(item, "backoff_factor", 2.0),
                        }
                    )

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
                return outcome.get("output")

            res = self._target_func(*args, **kwargs)
            return await res if inspect.isawaitable(res) else res
        finally:
            current_workflow_id.reset(wt)
            current_workflow_persistence.reset(pt)
            current_workflow_positions.reset(ct)
            current_workflow_step_cache.reset(kct)

    async def execution_claims(self, workflow_id: str) -> list[dict[str, Any]]:
        get_claims = getattr(self.persistence, "get_workflow_execution_claims", None)
        if not callable(get_claims):
            raise TypeError(
                "Workflow persistence must expose get_workflow_execution_claims(workflow_id)"
            )
        claims = get_claims(workflow_id)
        return await claims if inspect.isawaitable(claims) else claims

    async def reject(self, snapshot_id: str, feedback: Optional[str] = None) -> None:
        if not self.persistence:
            raise ValueError("Workflow persistence is required to reject an approval.")
        await self.persistence.initialize()
        reject = getattr(self.persistence, "reject_workflow_step", None)
        if not callable(reject):
            raise TypeError(
                "Workflow persistence must expose reject_workflow_step(snapshot_id, feedback)"
            )
        result = reject(snapshot_id, feedback)
        if inspect.isawaitable(result):
            await result

    async def resume(
        self,
        snapshot_id: str,
        *args: Any,
        approved: bool = True,
        feedback: Optional[str] = None,
        **kwargs: Any,
    ) -> Any:
        if not self.persistence:
            return None
        await self.persistence.initialize()
        not (row := (await self.persistence.get_step_snapshot(snapshot_id))) and (
            _ for _ in ()
        ).throw(ValueError(f"Snapshot '{snapshot_id}' not found."))
        wf_id, sname, sk = (
            row["workflow_id"],
            row["step_name"],
            row.get("step_key", row["step_name"]),
        )
        if not approved:
            await self.reject(snapshot_id, feedback)
            raise ValueError(f"Workflow '{wf_id}' rejected at step '{sname}'.")
        await self.persistence.save_step_result(
            snapshot_id=snapshot_id,
            workflow_id=wf_id,
            step_name=sname,
            step_key=sk,
            status="approved",
            input_payload=row.get("input"),
        )
        return await self.run(*args, workflow_id=wf_id, **kwargs)

    async def __call__(self, *args: Any, **kwargs: Any) -> Any:
        return await self.run(*args, **kwargs)


Workflow = DurableWorkflow
workflow = lambda func_or_class=None, *, name=None, description=None, persistence=None: (
    (
        (
            dec := (
                lambda target: DurableWorkflow(
                    target, name=name, description=description, persistence=persistence
                )
            )
        ),
        dec if func_or_class is None else dec(func_or_class),
    )[-1]
)
