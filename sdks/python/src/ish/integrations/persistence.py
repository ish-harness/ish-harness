import asyncio, inspect, json, time


async def _c(_v=None):
    return _v


from pathlib import Path
from typing import Any, Optional, Protocol, Union
from ish import _ish_core

DEFAULT_DB_PATH = "data/traces/traces.db"


class StorageConnector(Protocol):
    """Host-owned flat JSON record store used by Rust persistence logic."""

    def get(self, collection: str, key: str) -> Optional[dict[str, Any]]: ...
    def put(self, collection: str, key: str, record: dict[str, Any]) -> Any: ...
    def put_if(self, collection: str, key: str, record: dict[str, Any], expected_revision: Optional[int]) -> bool: ...
    def query(self, collection: str, filters: dict[str, Any], order_by: Optional[str], descending: bool, limit: Optional[int]) -> list[dict[str, Any]]: ...
    def delete(self, collection: str, key: str) -> bool: ...


def _rust_operation(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
    envelope = json.loads(_ish_core.ish_invoke_json_py(operation, json.dumps(payload)))
    if not envelope.get("ok"):
        raise ValueError(envelope.get("error", f"Rust {operation} failed"))
    return envelope["data"]


class ApprovalResumeSupport:
    """Typed thin access to Rust approval resume operations."""

    def __init__(self, persistence_handle: str):
        self.persistence_handle = persistence_handle

    def begin(self, snapshot_id: str, **options: Any) -> dict[str, Any]:
        return _rust_operation("approval.resume.begin", {
            "handle": self.persistence_handle, "snapshot_id": snapshot_id, **options,
        })

    def inspect(self, snapshot_id: str, **options: Any) -> dict[str, Any]:
        return _rust_operation("approval.resume.inspect", {
            "handle": self.persistence_handle, "snapshot_id": snapshot_id, **options,
        })

    @staticmethod
    def history(history: list[Any], action_results: list[dict[str, Any]], **options: Any) -> dict[str, Any]:
        return _rust_operation("approval.resume.history", {
            "history": history, "action_results": action_results, **options,
        })

    def save_progress(self, snapshot_id: str, expected_revision: int, claim_token: str,
                      history: list[Any], approved: Optional[bool] = None) -> dict[str, Any]:
        payload = {
            "handle": self.persistence_handle, "snapshot_id": snapshot_id,
            "expected_revision": expected_revision, "claim_token": claim_token,
            "history": history,
        }
        if approved is not None:
            payload["approved"] = approved
        return _rust_operation("approval.resume.save_progress", payload)

    def finish(self, snapshot_id: str, claim_token: str, status: Optional[str] = None) -> dict[str, Any]:
        payload = {"handle": self.persistence_handle, "snapshot_id": snapshot_id,
                   "claim_token": claim_token}
        if status is not None:
            payload["status"] = status
        return _rust_operation("approval.resume.finish", payload)

    def settle(self, snapshot_id: str, claim_token: str, outcome: str,
               **details: Any) -> dict[str, Any]:
        return _rust_operation("approval.resume.settle", {
            "handle": self.persistence_handle, "snapshot_id": snapshot_id,
            "claim_token": claim_token, "outcome": outcome, **details,
        })


def _json_default(obj: Any) -> Any:
    if hasattr(obj, "model_dump") and callable(obj.model_dump):
        return obj.model_dump()
    raise TypeError(f"Object of type {obj.__class__.__name__} is not JSON serializable")


def _dump_finite_json(value: Any, label: str) -> str:
    try:
        return json.dumps(
            value,
            sort_keys=True,
            separators=(",", ":"),
            allow_nan=False,
            default=_json_default,
        )
    except (TypeError, ValueError) as exc:
        raise ValueError(f"{label} must contain finite JSON values: {exc}") from exc


def _resolve_callback_result(
    value: Any,
    loop: Optional[asyncio.AbstractEventLoop],
    reject_async: bool = False,
) -> Any:
    if not inspect.isawaitable(value):
        return value
    try:
        running_loop = asyncio.get_running_loop()
    except RuntimeError:
        running_loop = None
    if reject_async:
        if inspect.iscoroutine(value):
            value.close()
        raise RuntimeError(
            "Async transactional side-effect callbacks require the async API when called "
            "from a running event loop."
        )
    if loop is not None:
        if running_loop is loop:
            if inspect.iscoroutine(value):
                value.close()
            raise RuntimeError(
                "Async transactional side-effect callbacks cannot be awaited synchronously "
                "on their caller event loop; use execute_transactional_side_effect()."
            )
        if not loop.is_running():
            raise RuntimeError("The caller event loop is not running.")

        async def await_value() -> Any:
            return await value

        return asyncio.run_coroutine_threadsafe(await_value(), loop).result()
    if running_loop is not None:
        if inspect.iscoroutine(value):
            value.close()
        raise RuntimeError(
            "Async transactional side-effect callbacks require the async API when called "
            "from a running event loop."
        )

    async def await_value() -> Any:
        return await value

    return asyncio.run(await_value())


def _snapshot_payload(snapshot_data: Any, kwargs: dict[str, Any]) -> dict[str, Any]:
    if snapshot_data is not None and not isinstance(snapshot_data, dict):
        raise TypeError("snapshot_data must be a dictionary or None")
    data = dict(kwargs)
    if snapshot_data is not None:
        data.update(snapshot_data)
    return data


class WorkflowPersistenceAdapter(Protocol):
    async def initialize(self) -> None: ...
    async def get_step_result(
        self, workflow_id: str, step_name: str, step_key: Optional[str] = None
    ) -> Optional[dict[str, Any]]: ...
    async def claim_workflow_step(
        self,
        *,
        snapshot_id: str,
        workflow_id: str,
        step_name: str,
        step_key: str,
        input_payload: Any,
    ) -> bool: ...
    async def save_step_result(
        self,
        *,
        snapshot_id: str,
        workflow_id: str,
        step_name: str,
        step_key: Optional[str] = None,
        status: str = "completed",
        input_payload: Any = None,
        output_payload: Any = None,
        error: Optional[str] = None,
        duration_ms: float = 0.0,
    ) -> None: ...


class WorkflowAdapterPersistence:
    """Adapt host step storage to Rust's durable step state machine.

    The host implements only the three storage callbacks. Replay, approval,
    claims, and completion decisions are made by the shared Rust workflow core.
    """

    def __init__(self, adapter: WorkflowPersistenceAdapter):
        if adapter is None:
            raise ValueError("adapter is required")
        self._adapter = adapter
        self._loop: Optional[asyncio.AbstractEventLoop] = None

        def dispatch(method: str, payload: dict[str, Any]) -> Any:
            result = getattr(self._adapter, method)(**payload)
            if inspect.isawaitable(result):
                loop = self._loop
                if loop is None or not loop.is_running():
                    raise RuntimeError(
                        "Async workflow storage requires an active caller event loop"
                    )

                async def await_result() -> Any:
                    return await result

                return asyncio.run_coroutine_threadsafe(await_result(), loop).result()
            return result

        self._native = _ish_core.NativeWorkflowPersistenceAdapter(dispatch)

    @property
    def handle(self) -> str:
        return self._native.handle

    async def initialize(self) -> None:
        self._loop = asyncio.get_running_loop()
        initialize = getattr(self._adapter, "initialize", None)
        if initialize is not None:
            result = initialize()
            if inspect.isawaitable(result):
                await result

    async def close(self) -> None:
        self._native.close()


class EnvironmentDriftError(Exception):
    def __init__(self, message: str, drifted_files: Optional[dict[str, Any]] = None):
        super().__init__(message)
        self.drifted_files = drifted_files or {}


def capture_environment_fingerprint(base_dir=None, max_files=None):
    """Capture a Rust-backed file fingerprint with an optional file-count limit."""
    request = {}
    if base_dir is not None:
        request["base_dir"] = str(Path(base_dir))
    if max_files is not None:
        request["max_files"] = max_files
    response = json.loads(_ish_core.ish_invoke_json_py("env.fingerprint", json.dumps(request)))
    if not response.get("ok"):
        raise ValueError(response.get("error", "Environment fingerprint failed"))
    return response["data"]
def verify_environment_integrity(fingerprint, base_dir=None):
    return _ish_core.verify_env_integrity_py(
        fingerprint.get("file_hashes", {}),
        str(Path(base_dir) if base_dir else Path.cwd()),
    )


def _serialize_tool_calls(tool_calls: Any) -> Optional[str]:
    if not tool_calls:
        return None
    return json.dumps([
        c.model_dump() if hasattr(c, "model_dump") else getattr(c, "__dict__", c)
        for c in tool_calls
    ])


def _dump_optional_finite_json(value: Any, label: str) -> Optional[str]:
    return _dump_finite_json(value, label) if value is not None else None


def _span_entity_type(et: Any) -> str:
    return et.value if hasattr(et, "value") else str(et).lower()


class SQLiteLogger:
    def __init__(
        self,
        db_path=None,
        wal_mode=None,
        capacity=None,
        overflow_policy=None,
        diagnostic_capacity=None,
        **kwargs,
    ):
        self._closed = False
        self._native_logger = _ish_core.NativeSqliteWalLogger(
            db_path, wal_mode, capacity, overflow_policy
        )
        self.db_path = self._native_logger.db_path
        if diagnostic_capacity is not None:
            self._native_logger.set_diagnostic_capacity(diagnostic_capacity)


    @property
    def wal_mode(self):
        return self._native.wal_mode()

    @property
    def _native(self):
        if self._closed:
            raise RuntimeError("SQLiteLogger is closed")
        return self._native_logger

    def _bind_asyncio_loop(self, loop=None):
        """Bind async StorageConnector callbacks to the current caller loop."""
        binder = getattr(self._native, "_bind_asyncio_loop", None)
        if callable(binder):
            if loop is None:
                loop = asyncio.get_running_loop()
            binder(loop)

    @_native.setter
    def _native(self, value):
        self._native_logger = value

    def _record_diagnostic(self, operation: str, error: BaseException) -> None:
        self._native.record_diagnostic(
            operation, type(error).__name__, str(error), time.time()
        )

    @property
    def diagnostics(self) -> tuple[dict[str, Any], ...]:
        return tuple(json.loads(self._native.diagnostics_json()))

    def clear_diagnostics(self) -> None:
        self._native.clear_diagnostics()

    def set_diagnostic_capacity(self, capacity: int) -> None:
        self._native.set_diagnostic_capacity(capacity)

    def record_diagnostic(self, operation: str, error_type: str, message: str, timestamp=None) -> None:
        _rust_operation("persistence.telemetry", {
            "handle": self._native.handle, "action": "record_diagnostic",
            "operation": operation, "error_type": error_type, "message": message,
            **({} if timestamp is None else {"timestamp": timestamp}),
        })

    def record_commit_latency(self, elapsed_ms: float) -> None:
        self._native.record_commit_latency(elapsed_ms)

    def save_eval_run(self, run_id: str, artifact: dict[str, Any]) -> None:
        try:
            artifact_json = json.dumps(
                artifact, sort_keys=True, separators=(",", ":"), allow_nan=False
            )
        except (TypeError, ValueError) as exc:
            raise ValueError(
                f"Evaluation artifact must contain finite JSON values: {exc}"
            ) from exc
        self._native.save_eval_run(run_id, artifact_json)

    def claim_eval_run(self, run_id: str) -> None:
        self._native.claim_eval_run(run_id)

    def release_eval_run_claim(self, run_id: str) -> bool:
        return self._native.release_eval_run_claim(run_id)

    def save_claimed_eval_run(
        self, run_id: str, artifact: dict[str, Any]
    ) -> dict[str, Any]:
        try:
            artifact_json = json.dumps(
                artifact, sort_keys=True, separators=(",", ":"), allow_nan=False
            )
        except (TypeError, ValueError) as exc:
            raise ValueError(
                f"Evaluation artifact must contain finite JSON values: {exc}"
            ) from exc
        return json.loads(self._native.save_claimed_eval_run(run_id, artifact_json))

    def get_eval_run(self, run_id):
        return json.loads(p) if (p := self._native.get_eval_run(run_id)) is not None else None
    def list_eval_runs(self, limit=100):
        return json.loads(self._native.list_eval_runs(limit))
    def _record_commit_latency(self, elapsed_ms):
        return self._native.record_commit_latency(elapsed_ms)
    @property
    def traces(self):
        return {r[0]: {'trace_id': r[0], 'agent_name': r[1], 'status': r[2], 'input_prompt': r[3], 'start_time': r[4], 'end_time': r[5]} for r in self._native.list_traces()}
    @property
    def spans(self):
        return {trace_id: self._map_spans_with_parents(rows) for (trace_id, rows) in self._native.list_spans_by_trace()}
    @property
    def _spans(self):
        return self.spans
    def _map_row(self, r):
        return {'snapshot_id': r[0], 'workflow_id': r[1], 'step_name': r[2], 'step_key': r[3], 'status': r[4], 'input': json.loads(r[5]) if r[5] else None, 'output': json.loads(r[6]) if r[6] else None, 'error': r[7], 'duration_ms': r[8]}
    def initialize(self):
        return _c()
    def flush(self):
        return _c(self._native.flush())

    async def close(self) -> None:
        if self._closed:
            return
        native = self._native
        close_native = getattr(native, "close", None)
        if callable(close_native):
            try:
                close_native()
            except Exception as exc:
                self._record_diagnostic("close.flush", exc)
                raise
        self._closed = True
        self._native_logger = None

    async def claim_irreversible_intent(self, intent: dict[str, Any]) -> dict[str, Any]:
        """Atomically claim an irreversible side effect through the Rust WAL."""
        try:
            intent_json = json.dumps(
                intent, sort_keys=True, separators=(",", ":"), allow_nan=False
            )
        except (TypeError, ValueError) as exc:
            raise ValueError(
                f"Side-effect intent must contain finite JSON values: {exc}"
            ) from exc
        return json.loads(self._native.claim_irreversible_intent(intent_json))

    def await_durable_ack(self, seq, timeout_ms=None):
        self._native.await_durable_ack(seq, timeout_ms)
        return _c()
    def ring_buffer_stats(self):
        return self._native.ring_buffer_stats()
    def persist_intent(self, intent_id, step_id, idempotency_key, tool_name, arguments_json, capability_tier='StableIdempotency'):
        return _c(self._native.persist_intent(intent_id, step_id, idempotency_key, tool_name, arguments_json, capability_tier))
    def update_intent_status(self, intent_id, status, result_json=None, error=None):
        return _c(self._native.update_intent_status(intent_id, status, result_json, error))
    def get_intent(self, intent_id):
        return _c(self._native.get_intent(intent_id))
    def get_intent_by_idempotency_key(self, key):
        return _c(self._native.get_intent_by_idempotency_key(key))

    def execute_transactional_side_effect_sync(
        self,
        intent_id: str,
        step_id: str,
        idempotency_key: str,
        tool_name: str,
        arguments: Any,
        capability_tier: str,
        execute_fn: Any,
        status_fn: Optional[Any] = None,
    ) -> Any:
        try:
            asyncio.get_running_loop()
            reject_async = True
        except RuntimeError:
            reject_async = False
        return self._execute_transactional_side_effect(
            intent_id,
            step_id,
            idempotency_key,
            tool_name,
            arguments,
            capability_tier,
            execute_fn,
            status_fn,
            None,
            reject_async,
        )

    def _execute_transactional_side_effect(
        self,
        intent_id: str,
        step_id: str,
        idempotency_key: str,
        tool_name: str,
        arguments: Any,
        capability_tier: str,
        execute_fn: Any,
        status_fn: Optional[Any],
        callback_loop: Optional[asyncio.AbstractEventLoop],
        reject_async: bool = False,
    ) -> Any:
        args_json = (
            arguments
            if isinstance(arguments, str)
            else json.dumps(arguments, allow_nan=False)
        )

        def invoke(sa: str) -> str:
            res = execute_fn(json.loads(sa))
            return json.dumps(
                _resolve_callback_result(res, callback_loop, reject_async), allow_nan=False
            )

        def lookup(key: str) -> Optional[str]:
            if status_fn is None:
                return None
            res = status_fn(key)
            res = _resolve_callback_result(res, callback_loop, reject_async)
            return None if res is None else json.dumps(res, allow_nan=False)

        return json.loads(
            self._native.execute_transactional_side_effect_sync(
                intent_id,
                step_id,
                idempotency_key,
                tool_name,
                args_json,
                capability_tier,
                invoke,
                lookup if status_fn is not None else None,
            )
        )

    async def execute_transactional_side_effect(
        self,
        intent_id: str,
        step_id: str,
        idempotency_key: str,
        tool_name: str,
        arguments: Any,
        capability_tier: str,
        execute_fn: Any,
        status_fn: Optional[Any] = None,
    ) -> Any:
        loop = asyncio.get_running_loop()
        return await asyncio.to_thread(
            self._execute_transactional_side_effect,
            intent_id,
            step_id,
            idempotency_key,
            tool_name,
            arguments,
            capability_tier,
            execute_fn,
            status_fn,
            loop,
            False,
        )

    async def start_trace(
        self,
        trace_id: str,
        agent_name: str = "agent",
        input_prompt: str = "",
        start_time: Optional[float] = None,
        **kwargs: Any,
    ) -> None:
        try:
            self._native.start_trace(
                trace_id,
                agent_name,
                input_prompt,
                start_time,
            )
        except Exception as exc:
            self._record_diagnostic("start_trace", exc)
            raise

    async def end_trace(
        self,
        trace_id: str,
        output_response: Optional[str] = None,
        error: Optional[str] = None,
        end_time: Optional[float] = None,
        duration_ms: Optional[float] = None,
        status: str = "completed",
        **kwargs: Any,
    ) -> None:
        try:
            self._native.finish_trace(
                trace_id,
                end_time,
                status,
            )
        except Exception as exc:
            self._record_diagnostic("end_trace", exc)
            raise

    async def finish_trace(
        self, trace_id: str, end_time: Optional[float] = None, status: str = "completed"
    ) -> None:
        self._native.finish_trace(trace_id, end_time, status)

    def save_snapshot(self, snapshot_id, snapshot_data=None, updated_at=None, **kwargs):
        data = _snapshot_payload(snapshot_data, kwargs)
        self._native.save_snapshot(
            snapshot_id, _dump_finite_json(data, "Snapshot payload"), updated_at
        )
        return _c()

    def save_snapshot_claimed(self, snapshot_id, expected_revision, claim_token, updated_at=None, snapshot_data=None, **kwargs):
        payload_json = _dump_finite_json(
            _snapshot_payload(snapshot_data, kwargs), "Snapshot payload"
        )
        revision = self._native.save_snapshot_claimed(
            snapshot_id, expected_revision, claim_token, payload_json, updated_at
        )
        return _c({"saved": revision is not None, "revision": revision})
    def get_snapshot(self, snapshot_id):
        return _c(json.loads(raw) if (raw := self._native.get_snapshot(snapshot_id)) else None)
    def get_snapshot_with_revision(self, snapshot_id):
        return _c((json.loads(v[0]), v[1]) if (v := self._native.get_snapshot_with_revision(snapshot_id)) else None)
    def claim_approval_resume(self, snapshot_id, expected_revision, claim_token):
        return _c(self._native.claim_approval_resume(snapshot_id, expected_revision, claim_token))
    def finish_approval_resume(self, snapshot_id, claim_token, status):
        return _c(self._native.finish_approval_resume(snapshot_id, claim_token, status))
    def get_approval_resume_claim(self, snapshot_id):
        return _c({'status': v[0], 'updated_at': v[1]} if (v := self._native.get_approval_resume_claim(snapshot_id)) else None)
    def reconcile_approval_resume(self, snapshot_id, resolution, process_stopped=False, safe_to_retry=False):
        return _c(self._native.reconcile_approval_resume(snapshot_id, resolution, process_stopped, safe_to_retry))
    def save_session_message(self, session_id, role, content=None, tool_calls=None, tool_call_id=None, name=None, created_at=None):
        self._native.save_session_message(
            session_id, role, content, _serialize_tool_calls(tool_calls), tool_call_id, name, created_at
        )
        return _c()
    def get_session_history(self, session_id):
        from ish.primitives.types import ChatMessage

        messages = []
        for row in self._native.get_session_messages(session_id):
            messages.append(
                ChatMessage(
                    role=row[0],
                    content=row[1],
                    tool_calls=json.loads(row[2]) if row[2] else None,
                    tool_call_id=row[3],
                    name=row[4],
                )
            )
        return _c(messages)

    async def log_span(self, ctx: Any) -> None:
        tid, et, out_val = (
            getattr(ctx, "trace_id", "default"),
            getattr(ctx, "entity_type", "model"),
            getattr(ctx, "output_payload", None),
        )
        output_json = _dump_optional_finite_json(out_val, "Span output")
        try:
            self._native.log_span(
                getattr(ctx, "span_id", "sp_0"),
                tid,
                getattr(ctx, "entity_name", "entity"),
                _span_entity_type(et),
                output_json,
                getattr(ctx, "duration_ms", 0.0) or 0.0,
                getattr(ctx, "parent_span_id", None),
            )
        except Exception as exc:
            # Match the Rust persistence contract: a failed span write is an
            # error to the caller. Keep the bounded Rust diagnostic as
            # supplemental host-side context, but do not silently swallow it.
            self._record_diagnostic("log_span", exc)
            raise

    async def reject_workflow_step(
        self, snapshot_id: str, feedback: Optional[str] = None
    ) -> None:
        self._native.reject_workflow_step(snapshot_id, feedback)

    def save_step_result(
        self, snapshot_id, workflow_id, step_name, step_key=None, status="completed",
        input_payload=None, output_payload=None, error=None, duration_ms=0.0,
    ):
        self._native.save_step_snapshot(
            snapshot_id, workflow_id, step_name, step_key, status,
            _dump_finite_json(input_payload, "Step input"),
            _dump_finite_json(output_payload, "Step output"), error, duration_ms, None,
        )
        return _c()

    def get_step_result(self, workflow_id, step_name, step_key=None):
        return _c(self._map_row(r) if (r := self._native.get_step_result(workflow_id, step_name, step_key)) else None)
    def get_step_snapshot(self, snapshot_id):
        return _c(self._map_row(r) if (r := self._native.get_step_snapshot(snapshot_id)) else None)
    def get_workflow_steps(self, workflow_id):
        return _c([self._map_row(r) for r in self._native.get_workflow_steps(workflow_id)])
    def get_workflow_execution_claims(self, workflow_id):
        return _c([{'workflow_id': r[0], 'step_name': r[1], 'step_key': r[2], 'input': json.loads(r[3]), 'status': r[4], 'output': json.loads(r[5]) if r[5] else None, 'error': r[6], 'updated_at': r[7]} for r in self._native.get_workflow_step_claims(workflow_id)])
    def reconcile_workflow_execution_claim(self, workflow_id, step_name, step_key, resolution, output=None, process_stopped=False, safe_to_retry=False):
        return _c(self._native.reconcile_workflow_step_claim(workflow_id, step_name, step_key, resolution, _dump_finite_json(output, 'Workflow claim output') if resolution == 'completed' else None, process_stopped, safe_to_retry))

    def list_workflows(self, limit: int = 100):
        return _c(
            [
                {"workflow_id": wf_id, "step_count": count}
                for wf_id, count in self._native.list_workflows(limit)
            ]
        )

    def get_commit_latency_percentiles(self) -> dict[str, float]:
        result = json.loads(self._native.commit_latency_percentiles_json())
        return {"count": float(result["count"]), "p50": result["p50"], "p95": result["p95"], "p99": result["p99"]}

    def list_traces(self, limit: int = 100):
        return _c(
            [
                {
                    "trace_id": r[0],
                    "agent_name": r[1],
                    "status": r[2],
                    "input_prompt": r[3],
                    "start_time": r[4],
                    "end_time": r[5],
                }
                for r in self._native.list_traces(limit)
            ]
        )

    def _map_spans_with_parents(self, rows):
        return [{'span_id': r[0], 'trace_id': r[1], 'parent_span_id': r[2], 'entity_name': r[3], 'entity_type': r[4], 'status': 'completed', 'output_json': r[5], 'duration_ms': r[6]} for r in rows]
    def _list_spans_sync(self, trace_id):
        return self._map_spans_with_parents(detailed(trace_id)) if callable((detailed := getattr(self._native, 'list_spans_with_parents', None))) else [{'span_id': r[0], 'trace_id': r[1], 'entity_name': r[2], 'entity_type': r[3], 'status': 'completed', 'output_json': r[4], 'duration_ms': r[5]} for r in self._native.list_spans(trace_id)]
    def list_spans(self, trace_id):
        return _c(self._list_spans_sync(trace_id))


class RunnerCheckpointStore:
    """Inspect or reconcile Rust runner checkpoints owned by a SQLiteLogger."""

    def __init__(self, persistence: Any):
        native = getattr(persistence, "_native", None)
        if native is None:
            raise TypeError("RunnerCheckpointStore requires a Rust-backed SQLiteLogger")
        self._native = native

    def get(self, run_id: str) -> Optional[dict[str, Any]]:
        raw = self._native.get_runner_checkpoint_json(run_id)
        return json.loads(raw) if raw is not None else None

    def flush(self) -> None:
        self._native.flush()

    def reconcile(
        self, run_id: str, expected_revision: int, sequence: int, state: dict[str, Any]
    ) -> dict[str, Any]:
        try:
            state_json = json.dumps(
                state, sort_keys=True, separators=(",", ":"), allow_nan=False
            )
        except (TypeError, ValueError) as exc:
            raise ValueError(
                f"Checkpoint state must be finite JSON data: {exc}"
            ) from exc
        return json.loads(
            self._native.reconcile_runner_checkpoint_json(
                run_id, expected_revision, sequence, state_json
            )
        )


class ConnectorPersistence(SQLiteLogger):
    """Persistence store whose records are held by a host StorageConnector."""

    def __init__(self, connector: StorageConnector, wal_mode=None, capacity=None, overflow_policy=None, diagnostic_capacity=None):
        if connector is None:
            raise ValueError("connector is required")
        self._closed = False
        self.db_path = None
        self._native_logger = _ish_core.NativeSqliteWalLogger.from_connector(
            connector, wal_mode, capacity, overflow_policy
        )
        if diagnostic_capacity is not None:
            self._native_logger.set_diagnostic_capacity(diagnostic_capacity)

    async def end_trace(
        self,
        trace_id: str,
        output_response: Optional[str] = None,
        error: Optional[str] = None,
        end_time: Optional[float] = None,
        duration_ms: Optional[float] = None,
        status: str = "completed",
        **kwargs: Any,
    ) -> None:
        await super().end_trace(
            trace_id=trace_id,
            output_response=output_response,
            error=error,
            end_time=end_time,
            duration_ms=duration_ms,
            status=status,
            **kwargs,
        )


PersistenceProvider = Any


def resolve_persistence(val: Any) -> Any:
    if val is None:
        return SQLiteLogger()
    if not isinstance(val, str):
        return val
    if _ish_core.NativeSqliteWalLogger.path_is_memory(val):
        return SQLiteLogger(db_path=val)
    return SQLiteLogger(db_path=val)
