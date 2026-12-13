from ish.primitives.runner import RunnerOptions
from ish.dto import PermissionRule
from ish import AgentRequest
import json
import asyncio

import pytest
from ish.errors import IshError
from ish import IshClient

from ish import _ish_core
from ish.context import BM25Index, ContextStore, Scratchpad, _invoke_core
from ish.events import EventBus
from ish.integrations.sandbox import ProcessSandbox
from ish.primitives.agent import RemoteAgent
from ish.primitives.permissions import PermissionsManager
from mock_model import host_model, host_of


def _capture_native_calls(monkeypatch):
    original = _ish_core.ish_invoke_json_py
    calls = []

    def invoke(operation, payload):
        decoded = json.loads(payload)
        calls.append((operation, decoded))
        return original(operation, payload)

    monkeypatch.setattr(_ish_core, "ish_invoke_json_py", invoke)
    kernel_call = _ish_core._kernel.call

    def call(operation, payload=None):
        calls.append((operation, payload))
        return kernel_call(operation, payload)

    monkeypatch.setattr(_ish_core._kernel, "call", call)
    import ish.facades as facades

    facade_call = facades._call

    def facade_invoke(operation, payload):
        calls.append((operation, facades._given(payload)))
        return facade_call(operation, payload)

    monkeypatch.setattr(facades, "_call", facade_invoke)
    return calls


def test_unset_constructor_defaults_are_left_to_rust(monkeypatch, tmp_path):
    calls = _capture_native_calls(monkeypatch)

    permissions = PermissionsManager()
    context = ContextStore()
    events = EventBus()
    sandbox = ProcessSandbox(root_dir=tmp_path)
    try:
        payloads = {operation: payload for operation, payload in calls}
        assert payloads["permissions.create"] == {}
        assert payloads["context.create"] == {}
        assert payloads["events.create"] == {}
        assert payloads["sandbox.create"] == {"root_dir": str(tmp_path), "process_sandbox": True}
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
        rules=[dict(paths=["src/**"], operations=["read"], mode="deny")],
        default_mode="deny",
    )
    events = EventBus(grammar="mqtt", diagnostic_capacity=2)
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
        assert payloads["sandbox.create"] == {
            "root_dir": str(tmp_path),
            "process_sandbox": True,
            "max_memory_bytes": 0,
            "max_cpu_seconds": 0,
            "default_timeout": 12.5,
        }
        assert (sandbox.max_memory_bytes, sandbox.max_cpu_seconds) == (None, None)
    finally:
        permissions.close()
        _invoke_core("handle.close", {"handle": events._handle})
        del sandbox


def test_scratchpad_and_bm25_defaults_are_left_to_rust(monkeypatch):
    calls = _capture_native_calls(monkeypatch)
    scratchpad = Scratchpad()
    index = BM25Index()
    try:
        index.add_document(text="one two three")
        index.search(query="one")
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
        calls.append((operation, payload))
        return json.dumps({
            "ok": True,
            "data": {"result": {"trace_id": "trace", "content": "done", "history": []}},
        })

    monkeypatch.setattr("ish._kernel.call_json", invoke)
    remote = RemoteAgent("https://example.test///")
    result = remote.run("task")

    assert calls == [(
        "remote_agent.run",
        {"url": "https://example.test///", "prompt": "task"},
    )]
    assert result["content"] == "done"
    assert not hasattr(remote, "name")
    assert not callable(remote)


def test_agent_does_not_prevalidate_or_coerce_forwarded_options():
    from ish import Agent

    agent = host_of(Agent(request=AgentRequest(
        resolve_source_data_in_rust="enabled",
        skip_rust_deref=1,
        initial_source_data={},
        inherited_source_data={},
        sanitize_literal_arguments="yes",
        known_secrets="secret",
    )))
    assert agent.runner.resolve_source_data_in_rust_override == "enabled"
    assert agent.runner.skip_rust_deref_override == 1
    assert agent.runner.sanitize_literal_arguments == "yes"


def test_runner_omits_unset_source_dereference_overrides(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    try:
        runner._build_native_runner(False, [])
        config = captured["config_json"]
        assert "resolve_source_data_in_rust" not in config
        assert "skip_rust_deref" not in config
    finally:
        runner.close()


def test_runner_forwards_timeout_override_to_rust_without_local_rewriting(monkeypatch):
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    provider = {"provider": "openai_chat", "model": "gpt-4o-mini", "timeout": 120}
    runner = Runner(RunnerOptions(model=provider, timeout=7.5))
    try:
        runner._build_native_runner(False, [], timeout=7.5)
        assert captured["model_timeout_override"] == 7.5
        assert captured["model"]["timeout"] == 120
    finally:
        runner.close()


def test_runner_omits_unfolded_call_default_for_rust(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    try:
        runner._build_native_runner(False, [])
        assert "max_unfolded_calls" not in captured["config_json"]
    finally:
        runner.close()


def test_runner_omits_structured_output_retry_default_for_rust(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    try:
        runner._build_native_runner(False, [])
        assert "structured_output_retries" not in captured["config_json"]

        runner.structured_output_retries = 0
        runner._build_native_runner(False, [], structured_output_retries=0)
        assert captured["config_json"]["structured_output_retries"] == 0
    finally:
        runner.close()


def test_native_runner_is_not_cached_by_the_host():
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    runner = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    try:
        first = runner._build_native_runner(False, [])
        second = runner._build_native_runner(False, [])
        assert first is not second
        assert not hasattr(_ish_core.NativeRunner, "_cache")
    finally:
        runner.close()


def test_runner_leaves_unset_sovereign_mode_to_rust(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    try:
        runner._build_native_runner(False, [])
        assert "sovereign" not in captured["config_json"]

        runner.sovereign = False
        runner._build_native_runner(False, [])
        assert captured["config_json"]["sovereign"] is False
    finally:
        runner.close()


def test_runner_omits_policy_defaults_but_preserves_explicit_values(monkeypatch):
    from mock_model import MockModel
    from ish.primitives.runner import Runner

    captured = {}

    class FakeNativeRunner:
        def __init__(self, **kwargs):
            captured.update(kwargs)

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    defaults = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    try:
        defaults._build_native_runner(False, [])
        config = captured["config_json"]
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
        RunnerOptions(model_provider=host_model(MockModel()), auto_virtualize=False, virtualize_threshold=600, tombstone_observations=False, enable_circuit_breaker=False, on_budget_exceeded="summarize_and_exit", context_compaction=False),
    )
    try:
        overrides._build_native_runner(False, [])
        config = captured["config_json"]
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

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(
        RunnerOptions(model_provider=host_model(MockModel()), sovereign=False, speculative_gate="read_only", sanitize_literal_arguments=False, guardrails={"tool_output": [{"blocked_keywords": ["secret"]}]}, max_depth=3, pass_by_reference=False, agent_name="custom-runner"),
    )
    try:
        runner._build_native_runner(False, [])
        config = captured["config_json"]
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

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(
        RunnerOptions(model_provider=host_model(MockModel()), artifact_barrier=True, expected_artifacts=["result.json"], max_artifact_retries=4),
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

        def close(self):
            pass

    monkeypatch.setattr(_ish_core, "NativeRunner", FakeNativeRunner)
    runner = Runner(RunnerOptions(model_provider=host_model(MockModel()), auto_virtualize=True))
    runner.blob_table = None
    try:
        runner._build_native_runner(False, [])
        config = captured["config_json"]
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
        with pytest.raises(IshError, match="worker_id must be an integer or None"):
            _ish_core.runner_worker_id_py(value)


def test_identity_and_exporter_defaults_come_from_rust():
    from ish import Agent, OTelInterceptor

    agent = host_of(Agent())
    assert (agent.name, agent.max_depth) == ("agent", 3)
    named = host_of(Agent(request=AgentRequest(agent_name="planner", max_depth=5)))
    assert (named.name, named.max_depth) == ("planner", 5)
    exporter = OTelInterceptor(export_to_memory=True)
    assert (exporter.service_name, exporter.trace_export_data) == ("ish-agent", "digest")
    custom = OTelInterceptor(service_name="svc", trace_export_data="FULL", export_to_memory=True)
    assert (custom.service_name, custom.trace_export_data) == ("svc", "full")


async def test_http_server_bind_defaults_come_from_rust():
    from ish.integrations.server import AgentHttpServer, HttpAgentAdapter

    server = AgentHttpServer(IshClient(), HttpAgentAdapter(run=lambda prompt: prompt), {"port": 0})
    assert (server.settings["host"], server.settings["port"]) == ("127.0.0.1", 0)
    started = server.start()
    try:
        assert started["host"] == "127.0.0.1" and started["port"] > 0
    finally:
        await server.stop_async()


def test_permission_rule_objects_are_sent_as_their_fields():
    manager = PermissionsManager(default_mode="deny", rules=[PermissionRule(paths=["/tmp/**"], operations=["read"])])
    assert manager.check(path="/tmp/a", operation="read") is True
    assert manager.check(path="/etc/a", operation="read") is False
