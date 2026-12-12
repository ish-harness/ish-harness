import pytest

from ish import PersistenceStore
from ish._kernel import IshError
from ish.integrations import ApprovalResumeSession


def _pending_snapshot(store, snapshot_id="snap_session"):
    store.save_snapshot(
        snapshot_id=snapshot_id,
        payload={
            "snapshot_id": snapshot_id,
            "trace_id": "tr_session",
            "status": "pending_approval",
            "step_index": 0,
            "history_json": "[]",
            "pending_actions_json": '[{"id":"call_1","name":"write","arguments":{}}]',
        },
    )


def test_approval_resume_session_state_is_held_in_rust():
    store = PersistenceStore(path=":memory:")
    _pending_snapshot(store)
    session = ApprovalResumeSession("snap_session", persistence=store)
    first = session.state()
    assert first["revision"] == 1
    assert first["claim_token"]
    assert first["finished"] is False
    assert first["plan"]["status"] == "resumed"
    assert [action["id"] for action in first["plan"]["actions"]] == ["call_1"]

    with pytest.raises(IshError):
        ApprovalResumeSession("snap_session", persistence=store)

    saved = [session.save_progress(first["plan"]["history"]) for _ in range(2)]
    assert [result["revision"] for result in saved] == [2, 3]
    now = session.state()
    assert now["revision"] == 3
    assert now["claim_token"] == first["claim_token"]

    assert session.finish(status="completed") is True
    with pytest.raises(IshError, match="already finished"):
        session.finish()
    assert store.get_resume_claim("snap_session")["status"] == "completed"
    session.close()
    with pytest.raises(IshError, match="Invalid approval session handle"):
        session.state()
    store.close()
