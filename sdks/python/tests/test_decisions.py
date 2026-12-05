import json

from ish.decisions import DecisionsClient


def test_decisions_client_leaves_provider_and_model_defaults_to_rust(monkeypatch):
    captured = {}

    def invoke(operation, payload):
        captured["operation"] = operation
        captured["payload"] = json.loads(payload)
        return json.dumps({"ok": True, "data": {"choice": "yes"}})

    monkeypatch.setattr("ish.decisions._ish_core.ish_invoke_json_py", invoke)

    result = DecisionsClient().decide("choose", [{"name": "choice", "choices": ["yes"]}])

    assert result == {"choice": "yes"}
    assert captured["operation"] == "model.decide"
    assert "provider" not in captured["payload"]
    assert "model" not in captured["payload"]


def test_decisions_client_forwards_explicit_provider_and_model(monkeypatch):
    captured = {}

    def invoke(operation, payload):
        captured.update(json.loads(payload))
        return json.dumps({"ok": True, "data": {}})

    monkeypatch.setattr("ish.decisions._ish_core.ish_invoke_json_py", invoke)

    DecisionsClient(provider="anthropic", model="custom-model").decide("choose", [])

    assert captured["provider"] == "anthropic"
    assert captured["model"] == "custom-model"
