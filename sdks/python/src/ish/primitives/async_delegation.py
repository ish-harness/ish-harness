import json
import asyncio
import inspect
from dataclasses import dataclass
from typing import Any, Callable, Literal, Optional
from ish import _ish_core
from ish.abi import abi_invoke
from .base import Tool
from .types import _BaseTypeMixin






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
    """Schedule host subagent callbacks around Rust-owned durable job actions."""

    def __init__(
        self,
        subagents: Optional[dict[str, Callable[[str], Any]]] = None,
        persistence_path: Optional[str] = None,
    ):
        payload = {} if persistence_path is None else {"db_path": persistence_path}
        self._handle = abi_invoke("async_jobs.create", payload)["handle"]
        self._subagents: dict[str, Callable[[str], Any]] = {}
        self._tasks: dict[str, asyncio.Task[None]] = {}
        self._closed = False
        for name, callback in (subagents or {}).items():
            self.register_subagent(name, callback)

    def register_subagent(self, name: str, callback: Callable[[str], Any]) -> None:
        abi_invoke("async_job.format", {"action": "validate_name", "subagent_name": name})
        if not callable(callback):
            raise TypeError("subagent callback must be callable")
        self._subagents[name] = callback

    def get_tools(self) -> list[Tool]:
        definitions = abi_invoke("async_job.tool_definitions", {})["tools"]
        tools: list[Tool] = []
        for definition in definitions:
            tool_name = definition["name"]

            def invoke_tool(_name=tool_name, **arguments):
                return self._tool_action(_name, arguments)

            tools.append(
                Tool(
                    func=invoke_tool,
                    name=tool_name,
                    description=definition.get("description"),
                    parameters_schema=definition.get("parameters"),
                )
            )
        return tools

    async def _run_callback(self, job: dict[str, Any], callback: Callable[[str], Any]) -> None:
        job_id = job["job_id"]
        try:
            result = callback(job["prompt"])
            if inspect.isawaitable(result):
                result = await result
            if hasattr(result, "content"):
                result = result.content
            if not isinstance(result, str):
                raise TypeError("subagent callback must return str")
            abi_invoke(
                "async_jobs.callback_result",
                {"handle": self._handle, "job_id": job_id, "result": result},
            )
        except asyncio.CancelledError:
            abi_invoke(
                "async_jobs.callback_result",
                {"handle": self._handle, "job_id": job_id, "cancelled": True},
            )
        except Exception as error:
            abi_invoke(
                "async_jobs.callback_result",
                {"handle": self._handle, "job_id": job_id, "error": str(error)},
            )
        finally:
            self._tasks.pop(job_id, None)

    def _tool_action(self, tool_name: str, arguments: dict[str, Any]) -> str:
        result = abi_invoke(
            "async_jobs.tool_action",
            {
                "handle": self._handle,
                "tool_name": tool_name,
                "arguments": arguments,
                "subagents": list(self._subagents),
            },
        )
        if result["action"] == "launch":
            job = result["job"]
            callback = self._subagents[job["subagent_name"]]
            task = asyncio.create_task(self._run_callback(job, callback))
            self._tasks[job["job_id"]] = task
        elif result["action"] == "cancel" and result.get("cancel_callback"):
            task = self._tasks.get(arguments.get("job_id", ""))
            if task is not None:
                task.cancel()
        return result["text"]

    async def close(self) -> None:
        if self._closed:
            return
        for job_id, task in list(self._tasks.items()):
            abi_invoke(
                "async_jobs.cancel",
                {"handle": self._handle, "job_id": job_id},
            )
            task.cancel()
        if self._tasks:
            await asyncio.gather(*list(self._tasks.values()), return_exceptions=True)
        abi_invoke("handle.close", {"handle": self._handle})
        self._closed = True

    async def __aenter__(self) -> "AsyncDelegationFleet":
        return self

    async def __aexit__(self, *_: Any) -> None:
        await self.close()
