"""Exercise public wrappers so the ABI-operation gate sees these operations."""

from ish.functions import build_otlp_span, project_otel_value
import json
import os

import pytest

from ish import ContextStore, DurableMailbox, IshClient, SecretMasker, SecurityClient, SkillCatalog


def test_context_list_sections():
    store = ContextStore()
    store.set("doc", "# Title\n\nbody\n\n## Part\n\ntext\n")
    out = store.list_sections("doc")
    assert "Title" in out and "Part" in out


def test_durable_mailbox_close(tmp_path):
    mailbox = DurableMailbox(str(tmp_path / "mb.db"))
    mailbox.send("t", "hello")
    mailbox.close()
    try:
        mailbox.send("t", "again")
    except Exception:
        pass
    else:
        raise AssertionError("closed mailbox accepted a send")


def test_mcp_protocol_messages():
    client = IshClient()
    note = client.mcp_client_notification(method="notifications/initialized")
    assert note.method == "notifications/initialized"
    routed = client.mcp_client_route_response(response_json=json.dumps({"jsonrpc": "2.0", "id": 1, "result": {"ok": 1}}))
    assert routed.id == 1 and routed.result == {"ok": 1}
    items = client.mcp_client_catalog(result={"tools": [{"name": "t", "inputSchema": {}}]}, kind="tools")
    assert items["items"][0]["name"] == "t"
    err = client.mcp_server_error(id=7, code=-32000, message="boom")
    assert err["error"]["code"] == -32000 and err["id"] == 7


def test_otel_projection_and_span():
    assert project_otel_value(value={"a": "secret"}, mode="full") == {"a": "secret"}
    assert project_otel_value(value="secret", mode="none") != "secret"
    span = build_otlp_span(trace_id="tr_1", span_id="sp_1", entity_type="tool", entity_name="x", attributes={"k": "v"}, now_ns=5)
    assert span["name"] == "tool:x" and span["endTimeUnixNano"] == "5"


def test_masker_unmask_text_and_sanitize():
    masker = SecretMasker(known_secrets=["s3cr3t-value"])
    token = masker.mask(text="s3cr3t-value", provenance="user")
    assert token != "s3cr3t-value"
    assert isinstance(masker.unmask_text(text=f"x {token}"), str)
    assert "a@b.com" not in SecurityClient().sanitize(payload="mail a@b.com")


def test_skill_activation_transition():
    catalog = SkillCatalog()
    out = catalog.activation_transition(["a", "b"], "c", max_active=2)
    assert out["active_skills"][-1] == "c" and out["evicted"] == ["a"]
    out = catalog.activation_transition(["a", "b"], "a", action="deactivate")
    assert out["active_skills"] == ["b"]


def test_context_store_check_storage_path_stays_inside_its_directory(tmp_path):
    with ContextStore(storage_dir=str(tmp_path)) as store:
        path = store.check_storage_path("report.txt")
        assert path.endswith("report.txt") and os.path.dirname(path) == os.path.realpath(str(tmp_path))
        with pytest.raises(Exception):
            store.check_storage_path("../escape.txt")
