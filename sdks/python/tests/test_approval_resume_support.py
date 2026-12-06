from ish.integrations import ApprovalResumeSupport
import ish.integrations.persistence as persistence


def test_approval_resume_helpers_delegate_to_rust(monkeypatch):
    calls = []

    def invoke(operation, payload):
        calls.append((operation, payload))
        return {"operation": operation}

    monkeypatch.setattr(persistence, "_rust_operation", invoke)
    support = ApprovalResumeSupport("wal_test")

    assert support.history([], []) == {"operation": "approval.resume.history"}
    assert support.inspect("snapshot-1") == {"operation": "approval.resume.inspect"}
    assert support.settle("snapshot-1", "claim-1", "completed") == {
        "operation": "approval.resume.settle"
    }

    assert [operation for operation, _ in calls] == [
        "approval.resume.history",
        "approval.resume.inspect",
        "approval.resume.settle",
    ]
    assert calls[0][1] == {"history": [], "action_results": []}
    assert calls[1][1] == {"handle": "wal_test", "snapshot_id": "snapshot-1"}
    assert calls[2][1] == {
        "handle": "wal_test",
        "snapshot_id": "snapshot-1",
        "claim_token": "claim-1",
        "outcome": "completed",
    }
