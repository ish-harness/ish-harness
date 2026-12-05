import json
from dataclasses import dataclass
from typing import Any, Literal, Optional
from ish import _ish_core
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
