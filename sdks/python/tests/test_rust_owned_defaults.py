import json
import asyncio

import pytest

from ish import _ish_core
from ish.context import BM25Index, Context, SharedScratchpad, _invoke_core
from ish.events import EventBus
from ish.integrations.sandbox import ProcessSandbox
from ish.primitives.agent import RemoteAgent
from ish.primitives.permissions import PermissionRule, PermissionsManager


def _capture_native_calls(monkeypatch):
    original = _ish_core.ish_invoke_json_py
    calls = []

    def invoke(operation, payload):
        decoded = json.loads(payload)
        calls.append((operation, decoded))
        return original(operation, payload)

    monkeypatch.setattr(_ish_core, "ish_invoke_json_py", invoke)
    return calls


def test_unset_constructor_defaults_are_left_to_rust(monkeypatch, tmp_path):
    calls = _capture_native_calls(monkeypatch)

    permissions = PermissionsManager()
    context = Context()
    events = EventBus()
    sandbox = ProcessSandbox(root_dir=tmp_path)
    try:
        payloads = {operation: payload for operation, payload in calls}
        assert payloads["permissions.create"] == {}
        assert payloads["context.create"] == {}
        assert payloads["events.create"] == {}
        assert payloads["sandbox.process.options"] == {}
        assert permissions.default_mode is None
        assert sandbox.default_timeout == 30.0
        assert sandbox.max_memory_bytes == 512 * 1024 * 1024
        assert sandbox.max_cpu_seconds == 15
    finally:
        permissions.close()
        _invoke_core("handle.close", {"handle": context._handle})
        _invoke_core("handle.close", {"handle": events._handle})
        del sandbox


def test_explicit_constructor_options_are_still_sent(monkeypatch, tmp_path):
    calls = _capture_native_calls(monkeypatch)

    permissions = PermissionsManager(
        rules=[PermissionRule(paths=["src/**"], operations=["read"], mode="deny")],
        default_mode="deny",
    )
    events = EventBus(topic_grammar="mqtt", diagnostic_capacity=2)
    sandbox = ProcessSandbox(
        root_dir=tmp_path,
        max_memory_bytes=0,
        max_cpu_seconds=0,
        default_timeout=12.5,
    )
    try:
        payloads = {operation: payload for operation, payload in calls}
        assert payloads["permissions.create"] == {
            "rules": [{
                "paths": ["src/**"],
                "operations": ["read"],
                "mode": "deny",
            }],
            "default_mode": "deny",
        }
        assert payloads["events.create"] == {
            "grammar": "mqtt",
            "diagnostic_capacity": 2,
        }
        assert payloads["sandbox.process.options"] == {
            "max_memory_bytes": 0,
            "max_cpu_seconds": 0,
            "default_timeout": 12.5,
        }
    finally:
        permissions.close()
        _invoke_core("handle.close", {"handle": events._handle})
        del sandbox


def test_scratchpad_and_bm25_defaults_are_left_to_rust(monkeypatch):
    calls = _capture_native_calls(monkeypatch)
    scratchpad = SharedScratchpad()
    index = BM25Index()
    try:
        index.add_document("one two three")
        index.search("one")
        payloads = [(operation, payload) for operation, payload in calls]
        assert ("scratchpad.create", {}) in payloads
        assert ("bm25.create", {}) in payloads
        assert all(
            "top_k" not in payload
            for operation, payload in payloads
            if operation == "bm25.search"
        )
        assert scratchpad.node_id == "default"
    finally:
        scratchpad.close()
        index.close()


def test_remote_agent_forwards_url_and_omits_rust_defaults(monkeypatch):
    calls = []

    def invoke(operation, payload):
        calls.append((operation, json.loads(payload)))
        return json.dumps({
            "ok": True,
            "data": {"result": {"trace_id": "trace", "content": "done", "history": []}},
        })

    monkeypatch.setattr(_ish_core, "ish_invoke_json_py", invoke)
    remote = RemoteAgent("https://example.test///")
    result = asyncio.run(remote.run("task"))

    assert calls == [(
        "remote_agent.run",
        {"url": "https://example.test///", "prompt": "task"},
    )]
    assert result.content == "done"
    assert not hasattr(remote, "name")
    assert not callable(remote)


def test_agent_does_not_prevalidate_or_coerce_forwarded_options():
    from ish import Agent

    agent = Agent(
        resolve_source_data_in_rust="enabled",
        skip_rust_deref=1,
        initial_source_data={},
        inherited_source_data={},
        sanitize_literal_arguments="yes",
        known_secrets="secret",
    )
    assert agent.runner.resolve_source_data_in_rust_override == "enabled"
    assert agent.runner.skip_rust_deref_override == 1
    assert agent.runner.known_secrets == "secret"
    assert agent.runner.sanitize_literal_arguments == "yes"


def test_runner_omits_unset_source_dereference_overrides(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        @classmethod
        def _cached(cls, **kwargs):
            captured.update(kwargs)
            return cls()

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(model=MockModel())
    try:
        runner._build_native_runner(False, [])
        config = json.loads(captured["config_json"])
        assert "resolve_source_data_in_rust" not in config
        assert "skip_rust_deref" not in config
    finally:
        runner.close()


def test_runner_forwards_timeout_override_to_rust_without_local_rewriting(monkeypatch):
    from ish.integrations.models import OpenAICompatibleModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        @classmethod
        def _cached(cls, **kwargs):
            captured.update(kwargs)
            return cls()

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    provider = OpenAICompatibleModel(model="gpt-4o-mini", timeout=120)
    runner = Runner(model=provider, timeout=7.5)
    try:
        runner._build_native_runner(False, [], timeout=7.5)
        assert captured["model_timeout_override"] == 7.5
        assert captured["model"]._ish_rust_model_config()["timeout"] == 120
    finally:
        runner.close()


def test_runner_omits_unfolded_call_default_for_rust(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        @classmethod
        def _cached(cls, **kwargs):
            captured.update(kwargs)
            return cls()

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(model=MockModel())
    try:
        runner._build_native_runner(False, [])
        assert "max_unfolded_calls" not in json.loads(captured["config_json"])
    finally:
        runner.close()


def test_runner_omits_structured_output_retry_default_for_rust(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        @classmethod
        def _cached(cls, **kwargs):
            captured.update(kwargs)
            return cls()

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(model=MockModel())
    try:
        runner._build_native_runner(False, [])
        assert "structured_output_retries" not in json.loads(captured["config_json"])

        runner.structured_output_retries = 0
        runner._build_native_runner(False, [], structured_output_retries=0)
        assert json.loads(captured["config_json"])["structured_output_retries"] == 0
    finally:
        runner.close()


def test_native_runner_reuse_is_owned_by_the_rust_binding():
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    runner = Runner(model=MockModel())
    try:
        first = runner._build_native_runner(False, [])
        second = runner._build_native_runner(False, [])
        assert first is second
        assert not hasattr(runner, "_native_cache")
        assert not hasattr(runner, "_native_cache_refs")
    finally:
        runner.close()


def test_runner_leaves_unset_sovereign_mode_to_rust(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        @classmethod
        def _cached(cls, **kwargs):
            captured.update(kwargs)
            return cls()

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(model=MockModel())
    try:
        runner._build_native_runner(False, [])
        assert "sovereign" not in json.loads(captured["config_json"])

        runner.sovereign = False
        runner._build_native_runner(False, [])
        assert json.loads(captured["config_json"])["sovereign"] is False
    finally:
        runner.close()


def test_runner_omits_policy_defaults_but_preserves_explicit_values(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        @classmethod
        def _cached(cls, **kwargs):
            captured.update(kwargs)
            return cls()

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    defaults = Runner(model=MockModel())
    try:
        defaults._build_native_runner(False, [])
        config = json.loads(captured["config_json"])
        for key in (
            "auto_virtualize",
            "virtualize_threshold",
            "tombstone_observations",
            "enable_circuit_breaker",
            "on_budget_exceeded",
            "context_compaction",
            "sovereign",
            "speculative_gate",
            "sanitize_literal_arguments",
            "guardrails",
            "max_depth",
            "pass_by_reference",
            "agent_name",
        ):
            assert key not in config
        assert "artifact_barrier" not in captured
        assert "expected_artifacts" not in captured
        assert "max_artifact_retries" not in captured
    finally:
        defaults.close()

    overrides = Runner(
        model=MockModel(),
        auto_virtualize=False,
        virtualize_threshold=600,
        tombstone_observations=False,
        enable_circuit_breaker=False,
        on_budget_exceeded="summarize_and_exit",
        context_compaction=False,
    )
    try:
        overrides._build_native_runner(False, [])
        config = json.loads(captured["config_json"])
        assert config["auto_virtualize"] is False
        assert config["virtualize_threshold"] == 600
        assert config["tombstone_observations"] is False
        assert config["enable_circuit_breaker"] is False
        assert config["on_budget_exceeded"] == "summarize_and_exit"
        assert config["context_compaction"] is False
    finally:
        overrides.close()


def test_runner_preserves_explicit_policy_options(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        @classmethod
        def _cached(cls, **kwargs):
            captured.update(kwargs)
            return cls()

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(
        model=MockModel(),
        sovereign=False,
        speculative_gate="read_only",
        sanitize_literal_arguments=False,
        guardrails={"tool_output": [{"blocked_keywords": ["secret"]}]},
        max_depth=3,
        pass_by_reference=False,
        agent_name="custom-runner",
    )
    try:
        runner._build_native_runner(False, [])
        config = json.loads(captured["config_json"])
        assert config["sovereign"] is False
        assert config["speculative_gate"] == "read_only"
        assert config["sanitize_literal_arguments"] is False
        assert config["guardrails"]["tool_output"][0]["blocked_keywords"] == [
            "secret"
        ]
        assert config["max_depth"] == 3
        assert config["pass_by_reference"] is False
        assert config["agent_name"] == "custom-runner"
    finally:
        runner.close()


def test_runner_preserves_explicit_artifact_options(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        @classmethod
        def _cached(cls, **kwargs):
            captured.update(kwargs)
            return cls()

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(
        model=MockModel(),
        artifact_barrier=True,
        expected_artifacts=["result.json"],
        max_artifact_retries=4,
    )
    try:
        runner._build_native_runner(True, ["result.json"])
        assert captured["artifact_barrier"] is True
        assert captured["expected_artifacts"] == ["result.json"]
        assert captured["max_artifact_retries"] == 4
    finally:
        runner.close()


def test_runner_does_not_gate_auto_virtualization_on_python_blob_table(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        @classmethod
        def _cached(cls, **kwargs):
            captured.update(kwargs)
            return cls()

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(model=MockModel(), auto_virtualize=True)
    runner.blob_table = None
    try:
        runner._build_native_runner(False, [])
        config = json.loads(captured["config_json"])
        assert config["auto_virtualize"] is True
    finally:
        runner.close()


def test_cycle_detector_defaults_are_left_to_rust(monkeypatch):
    calls = _capture_native_calls(monkeypatch)
    handle = _invoke_core("cycle_detector.create", {})["handle"]
    assert calls == [("cycle_detector.create", {})]
    _invoke_core("handle.close", {"handle": handle})


def test_runner_worker_id_normalization_is_rust_owned():
    assert _ish_core.runner_worker_id_py(None) is None
    assert _ish_core.runner_worker_id_py(0) == 0
    assert _ish_core.runner_worker_id_py(-2) == -2
    for value in (True, 1.5, "2", 2**80):
        with pytest.raises(ValueError, match="worker_id must be an integer or None"):
            _ish_core.runner_worker_id_py(value)
