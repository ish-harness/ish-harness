import asyncio, json, time
from dataclasses import dataclass
from typing import Any, Literal, Optional
from ish import _ish_core
from ish.abi import abi_invoke
from .base import Tool, tool
from .types import _BaseTypeMixin


def _async_job_operation(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
    envelope = json.loads(_ish_core.ish_invoke_json_py(operation, json.dumps(payload, separators=(",", ":"))))
    if not envelope.get("ok"):
        raise RuntimeError(envelope.get("error", f"Rust {operation} failed"))
    return envelope["data"]


def _async_job_format(action: str, **payload: Any) -> str:
    return _async_job_operation("async_job.format", {"action": action, "now": time.time(), **payload})["text"]


@dataclass(slots=True)
class AsyncJob(_BaseTypeMixin):
    job_id: str
    subagent_name: str
    prompt: str
    started_at: float
    status: Literal["running", "completed", "failed", "cancelled", "interrupted"] = (
        "running"
    )
    result: Optional[str] = None
    error: Optional[str] = None
    completed_at: Optional[float] = None


class AsyncJobStore:
    """Direct access to Rust's durable async delegation job store."""

    def __init__(self, persistence_path: Optional[str] = None):
        self._native = _ish_core.NativeAsyncJobStore(persistence_path)
        self._closed = False

    def _ensure_open(self) -> None:
        if self._closed:
            raise RuntimeError("AsyncJobStore is closed")

    def launch(self, subagent_name: str, prompt: str) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(self._native.create_json(subagent_name, prompt))

    def get(self, job_id: str) -> Optional[dict[str, Any]]:
        self._ensure_open()
        raw = self._native.get_json(job_id)
        return json.loads(raw) if raw else None

    def list(self) -> list[dict[str, Any]]:
        self._ensure_open()
        return json.loads(self._native.list_json())

    def update(self, job_id: str, message: str) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(self._native.update_prompt_json(job_id, message))

    def complete(self, job_id: str, result: str) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(self._native.complete_json(job_id, result))

    def fail(self, job_id: str, error: str) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(self._native.fail_json(job_id, error))

    def cancel(self, job_id: str) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(self._native.cancel_json(job_id))

    def reconcile(
        self,
        job_id: str,
        outcome: Literal["completed", "failed", "cancelled"],
        detail: str,
    ) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(self._native.reconcile_json(job_id, outcome, detail))

    def claim(
        self, worker_id: str, lease_seconds: Optional[float] = None
    ) -> Optional[dict[str, Any]]:
        self._ensure_open()
        raw = self._native.claim_next_json(worker_id) if lease_seconds is None else self._native.claim_next_json(worker_id, lease_seconds)
        return json.loads(raw) if raw else None

    def renew(
        self, job_id: str, worker_id: str, claim_token: str, lease_seconds: Optional[float] = None
    ) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(
            self._native.renew_claim_json(job_id, worker_id, claim_token, lease_seconds)
        )

    def release(self, job_id: str, worker_id: str, claim_token: str) -> None:
        self._ensure_open()
        self._native.release_claim(job_id, worker_id, claim_token)

    def complete_claimed(
        self, job_id: str, worker_id: str, claim_token: str, result: str
    ) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(
            self._native.complete_claimed_json(job_id, worker_id, claim_token, result)
        )

    def fail_claimed(
        self, job_id: str, worker_id: str, claim_token: str, error: str
    ) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(
            self._native.fail_claimed_json(job_id, worker_id, claim_token, error)
        )

    def cancel_claimed(
        self, job_id: str, worker_id: str, claim_token: str
    ) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(
            self._native.cancel_claimed_json(job_id, worker_id, claim_token)
        )

    def update_claimed(
        self, job_id: str, worker_id: str, claim_token: str, message: str
    ) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(
            self._native.update_prompt_claimed_json(
                job_id, worker_id, claim_token, message
            )
        )

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        self._native = None


class AsyncDelegationFleet:
    def __init__(
        self,
        subagents: Optional[list[Any]] = None,
        persistence_path: Optional[str] = None,
    ):
        self._subagent_map: dict[str, Any] = {}
        self._tasks: dict[str, asyncio.Task[None]] = {}
        self._native = _ish_core.NativeAsyncJobStore(persistence_path)
        self._closed = False
        self._transition_error: RuntimeError | None = None
        [self.register_subagent(s) for s in subagents or []]

    def _ensure_open(self) -> None:
        if self._closed:
            raise RuntimeError("AsyncDelegationFleet is closed")

    def register_subagent(self, subagent: Any) -> None:
        self._ensure_open()
        if subagent is None or not (
            callable(subagent) or callable(getattr(subagent, "run", None))
        ):
            raise TypeError("Subagent must be callable or expose a callable run method")
        name = getattr(subagent, "name", str(subagent))
        abi_invoke("async_job.format", {"action": "validate_name", "subagent_name": name})
        self._subagent_map[name] = subagent

    def claim_next(self, worker_id, lease_seconds=None):
        raw = (
            self._native.claim_next_json(worker_id)
            if lease_seconds is None
            else self._native.claim_next_json(worker_id, lease_seconds)
        )
        return json.loads(raw) if raw else None

    def renew_claim(self, job_id, worker_id, claim_token, lease_seconds=None):
        raw = (
            self._native.renew_claim_json(job_id, worker_id, claim_token)
            if lease_seconds is None
            else self._native.renew_claim_json(job_id, worker_id, claim_token, lease_seconds)
        )
        return json.loads(raw)
    release_claim = lambda self, job_id, worker_id, claim_token: (
        self._native.release_claim(job_id, worker_id, claim_token),
        None,
    )[-1]
    complete_claimed = lambda self, job_id, worker_id, claim_token, result: json.loads(
        self._native.complete_claimed_json(job_id, worker_id, claim_token, result)
    )
    fail_claimed = lambda self, job_id, worker_id, claim_token, error: json.loads(
        self._native.fail_claimed_json(job_id, worker_id, claim_token, error)
    )
    cancel_claimed = lambda self, job_id, worker_id, claim_token: json.loads(
        self._native.cancel_claimed_json(job_id, worker_id, claim_token)
    )
    update_prompt_claimed = lambda self, job_id, worker_id, claim_token, message: (
        json.loads(
            self._native.update_prompt_claimed_json(
                job_id, worker_id, claim_token, message
            )
        )
    )
    _job = lambda self, job_id: (
        json.loads(raw) if (raw := self._native.get_json(job_id)) else None
    )

    def get_tools(self) -> list[Tool]:
        self._ensure_open()

        @tool(
            name="launch_subagent",
            description="Launch a subagent asynchronously in the background. Returns a job_id immediately.",
        )
        async def launch_subagent(subagent_name: str, prompt: str) -> str:
            self._ensure_open()
            if (sub := self._subagent_map.get(subagent_name)) is None:
                return _async_job_format("unknown_subagent", subagent_name=subagent_name, available=list(self._subagent_map))
            job = json.loads(self._native.create_json(subagent_name, prompt))

            async def run_job() -> None:
                result = ""
                callback_error: str | None = None
                cancelled = False
                try:
                    res = (
                        await sub.run(job["prompt"])
                        if hasattr(sub, "run")
                        else await sub(job["prompt"])
                    )
                    result = str(getattr(res, "content", str(res)))
                except asyncio.CancelledError:
                    cancelled = True
                except Exception as error:
                    callback_error = str(error)
                try:
                    self._native._record_callback_result_json(
                        job["job_id"], result, callback_error, cancelled
                    )
                except Exception as transition_error:
                    self._transition_error = RuntimeError(
                        f"Failed to persist async subagent callback transition: {transition_error}"
                    )

            self._tasks[job["job_id"]] = asyncio.create_task(run_job())
            return _async_job_format("launch", subagent_name=subagent_name, job_id=job["job_id"])

        @tool(
            name="check_subagent",
            description="Check the execution status and output of a background subagent by job_id.",
        )
        async def check_subagent(job_id: str) -> str:
            self._ensure_open()
            return _async_job_format("describe", job_id=job_id, job=self._job(job_id))

        @tool(
            name="reconcile_subagent",
            description="Record an externally verified outcome for a job interrupted by process restart.",
        )
        async def reconcile_subagent(
            job_id: str,
            outcome: Literal["completed", "failed", "cancelled"],
            detail: str,
        ) -> str:
            self._ensure_open()
            try:
                self._native.reconcile_json(job_id, outcome, detail)
                return f"Recorded verified outcome '{outcome}' for job '{job_id}'."
            except RuntimeError as error:
                return f"Error: {error}."

        @tool(
            name="update_subagent",
            description="Append guidance to the durable job record. This does not inject instructions into an already running callback.",
        )
        async def update_subagent(job_id: str, message: str) -> str:
            self._ensure_open()
            try:
                self._native.update_prompt_json(job_id, message)
                return f"Successfully sent update to job '{job_id}'."
            except RuntimeError as error:
                return f"Error: {error}."

        @tool(
            name="cancel_subagent",
            description="Cancel a running background subagent task.",
        )
        async def cancel_subagent(job_id: str) -> str:
            self._ensure_open()
            transition = json.loads(
                self._native._record_callback_result_json(job_id, "", None, True)
            )
            task = self._tasks.get(job_id)
            job = transition.get("job")
            if not job:
                return _async_job_format("describe", job_id=job_id, job=None)
            if not transition.get("updated") or not task:
                return _async_job_format("already_finished", job_id=job_id, status=transition.get("status", ""))
            task.cancel()
            return _async_job_format("cancelled", job_id=job_id)

        @tool(
            name="list_subagents",
            description="List all background subagent jobs and their statuses.",
        )
        async def list_subagents() -> str:
            self._ensure_open()
            return _async_job_format("describe_all", jobs=json.loads(self._native.list_json()))

        tools = [
            launch_subagent,
            check_subagent,
            update_subagent,
            cancel_subagent,
            list_subagents,
            reconcile_subagent,
        ]
        definitions = {item["name"]: item for item in _async_job_operation("async_job.tool_definitions", {})["tools"]}
        for item in tools:
            spec = definitions[item.name]
            item.description = spec["description"]
            item.parameters_schema = spec["parameters"]
        return tools

    async def close(self) -> None:
        if self._closed:
            return
        self._closed, tasks = (True, list(self._tasks.items()))
        for jid, task in tasks:
            try:
                transition = json.loads(self._native._record_callback_result_json(jid, "", None, True))
                if transition.get("updated"):
                    task.cancel()
            except Exception as transition_error:
                self._transition_error = RuntimeError(
                    f"Failed to cancel async subagent during close: {transition_error}"
                )
                task.cancel()
        if tasks:
            await asyncio.gather(*(t for _, t in tasks), return_exceptions=True)
        self._tasks.clear()
        self._native = None
        if self._transition_error:
            raise self._transition_error
