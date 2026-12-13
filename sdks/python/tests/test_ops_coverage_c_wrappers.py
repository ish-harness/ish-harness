"""Exercise public wrappers so the ABI-operation gate sees these operations."""

import os
import sys

import pytest

from ish import AsyncJobStore, EvalCase, IshClient, McpClient


def _claim(store, worker="w1"):
    store.launch(subagent_name="agent", prompt="do it")
    claimed = store.claim(worker, 30)
    assert claimed is not None
    return claimed["job_id"], claimed["claim"]["token"]


def test_async_job_unclaimed_lifecycle(tmp_path):
    store = AsyncJobStore(db_path=str(tmp_path / "jobs.db"))
    job = store.launch(subagent_name="agent", prompt="first")
    updated = store.update(job_id=job["job_id"], message="second")
    assert updated["job_id"] == job["job_id"]
    assert store.complete(job_id=job["job_id"], result="ok")["status"] == "completed"
    failed = store.launch(subagent_name="agent", prompt="x")
    assert store.fail(job_id=failed["job_id"], error="boom")["status"] == "failed"
    rec = store.launch(subagent_name="agent", prompt="y")
    store.close()
    store = AsyncJobStore(db_path=str(tmp_path / "jobs.db"))
    assert store.get(job_id=rec["job_id"])["status"] == "interrupted"
    assert store.reconcile(rec["job_id"], "failed", "lost")["status"] == "failed"
    store.close()


def test_async_job_claimed_lifecycle(tmp_path):
    store = AsyncJobStore(db_path=str(tmp_path / "jobs.db"))
    job_id, token = _claim(store)
    assert store.update_claimed(job_id, "w1", token, "new prompt")["job_id"] == job_id
    job_id, token = _claim(store, "w2")
    store.release_claim(job_id, "w2", token)
    job_id, token = _claim(store, "w2")
    assert store.fail_claimed(job_id, "w2", token, "err")["status"] == "failed"
    job_id, token = _claim(store, "w3")
    assert store.cancel_claimed(job_id, "w3", token)["job_id"] == job_id
    store.close()


def test_eval_case_generates_id_from_input():
    case = EvalCase(input="hello")
    assert IshClient().eval_case_id(input=case.input).id


def test_mcp_stdio_client_start_and_notify():
    script = (
        "import asyncio\n"
        "from ish import McpServer\n"
        "asyncio.run(McpServer(name='s', version='1').serve_stdio())\n"
    )
    # The child gets Rust's allowlisted environment; it needs only the native library path.
    env = {k: os.environ[k] for k in ("ISH_NATIVE_LIBRARY",) if k in os.environ}
    with McpClient(command=[sys.executable, "-c", script], env=env, timeout=20.0) as client:
        assert client.transport == "stdio"
        client.notify("notifications/cancelled", params={"requestId": 1})
        assert client.list_tools() == []
