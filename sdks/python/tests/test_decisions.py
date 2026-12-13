import json

from ish.decisions import DecisionsClient, DecisionsClientDefaults


def test_decisions_client_leaves_provider_and_model_defaults_to_rust(monkeypatch):
    captured = {}

    def invoke(operation, payload):
        captured["operation"] = operation
        captured["payload"] = payload
        return json.dumps({"ok": True, "data": {"choice": "yes"}})

    monkeypatch.setattr("ish._kernel.call_json", invoke)

    result = DecisionsClient().decide("choose", [{"name": "choice", "choices": ["yes"]}])

    assert result == {"choice": "yes"}
    assert captured["operation"] == "model.decide"
    assert "provider" not in captured["payload"]
    assert "model" not in captured["payload"]


def test_decisions_client_forwards_explicit_provider_and_model(monkeypatch):
    captured = {}

    def invoke(operation, payload):
        captured.update(payload)
        return json.dumps({"ok": True, "data": {}})

    monkeypatch.setattr("ish._kernel.call_json", invoke)

    DecisionsClient(defaults=DecisionsClientDefaults(provider="anthropic", model="custom-model")).decide("choose", [])

    assert captured["provider"] == "anthropic"
    assert captured["model"] == "custom-model"
