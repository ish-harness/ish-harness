import asyncio
import json
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest
from ish import (
    Agent,
    tool,
    ApprovalRequired,
    ChatMessage,
    CycleDetectionInterceptor,
    CycleDetectedError,
    DataPlanePolicy,
    InterceptorRegistry,
    RegisterAccessRule,
    DataPlanePolicyViolationError,
    PolicyDecision,
    EnvironmentDriftError,
    capture_environment_fingerprint,
    verify_environment_integrity,
    InMemoryPersistence,
    MockModel,
    ToolCall,
)
from ish.primitives.runner import _WrappedModel


@pytest.mark.asyncio
async def test_cycle_detection_interceptor_raises():
    """Verify CycleDetectionInterceptor raises CycleDetectedError on infinite identical tool loops."""
    call_count = 0

    @tool
    async def flaky_tool(target: str) -> str:
        nonlocal call_count
        call_count += 1
        return f"failed {target}"

    detector = CycleDetectionInterceptor(max_repeated_calls=3, action="raise")
    agent = Agent(
        name="looping_agent",
        tools=[flaky_tool],
        interceptors=[detector],
        model=MockModel(
            responses=[
                {
                    "tool_calls": [
                        ToolCall(
                            id="tc1", name="flaky_tool", arguments={"target": "db"}
                        )
                    ]
                },
                {
                    "tool_calls": [
                        ToolCall(
                            id="tc2", name="flaky_tool", arguments={"target": "db"}
                        )
                    ]
                },
                {
                    "tool_calls": [
                        ToolCall(
                            id="tc3", name="flaky_tool", arguments={"target": "db"}
                        )
                    ]
                },
            ]
        ),
    )

    with pytest.raises(CycleDetectedError) as exc_info:
        await agent.run("Fix the db")

    assert exc_info.value.tool_name == "flaky_tool"
    assert exc_info.value.count == 3
    assert len(detector.detected_cycles) == 1
    assert call_count == 2  # Blocked on 3rd attempt before execution


@pytest.mark.asyncio
async def test_cycle_detection_interceptor_warn_mode():
    """Verify CycleDetectionInterceptor in warn mode flags stagnation without crashing."""
    detector = CycleDetectionInterceptor(max_repeated_calls=2, action="warn")
    agent = Agent(
        name="warn_agent",
        tools=[tool(lambda x: f"res_{x}", name="step_tool")],
        interceptors=[detector],
        model=MockModel(
            responses=[
                {
                    "tool_calls": [
                        ToolCall(id="tc1", name="step_tool", arguments={"x": "1"})
                    ]
                },
                {
                    "tool_calls": [
                        ToolCall(id="tc2", name="step_tool", arguments={"x": "1"})
                    ]
                },
                {"content": "Finished after warning."},
            ]
        ),
    )

    result = await agent.run("Do work")
    assert result.content == "Finished after warning."
    assert len(detector.detected_cycles) == 1
    assert detector.detected_cycles[0]["tool_name"] == "step_tool"


def test_environment_fingerprint_and_drift_detection(tmp_path: Path):
    """Verify capture_environment_fingerprint and verify_environment_integrity detect file modifications."""
    file_a = tmp_path / "config.py"
    file_b = tmp_path / "data.json"
    file_a.write_text("DEBUG = True")
    file_b.write_text('{"count": 10}')

    fingerprint = capture_environment_fingerprint(base_dir=tmp_path)
    assert "config.py" in fingerprint["file_hashes"]
    assert "data.json" in fingerprint["file_hashes"]

    # No drift initially
    assert verify_environment_integrity(fingerprint, base_dir=tmp_path) == {}

    # Mutate file_a
    file_a.write_text("DEBUG = False")
    drift = verify_environment_integrity(fingerprint, base_dir=tmp_path)
    assert "config.py" in drift
    assert drift["config.py"]["current"] != drift["config.py"]["expected"]
    assert "data.json" not in drift

    # Delete file_b
    file_b.unlink()
    drift2 = verify_environment_integrity(fingerprint, base_dir=tmp_path)
    assert drift2["data.json"]["current"] == "DELETED"


@pytest.mark.asyncio
async def test_agent_resume_environment_drift_protection(tmp_path: Path, monkeypatch):
    """Verify Agent.resume detects environmental drift upon resumption."""
    monkeypatch.chdir(tmp_path)
    tracked_file = tmp_path / "app.py"
    tracked_file.write_text("def run(): pass")

    persistence = InMemoryPersistence()

    @tool(requires_approval=True)
    async def deploy_code(env: str) -> str:
        return f"Deployed to {env}"

    agent = Agent(
        name="deployer",
        tools=[deploy_code],
        persistence=persistence,
        model=MockModel(
            responses=[
                {
                    "tool_calls": [
                        ToolCall(
                            id="tc1", name="deploy_code", arguments={"env": "prod"}
                        )
                    ]
                },
                {"content": "Deployment finalized."},
            ]
        ),
    )

    with pytest.raises(ApprovalRequired) as signal:
        await agent.run("Deploy to production")

    snapshot_id = signal.value.snapshot_id

    # Simulate external code modification while suspended
    tracked_file.write_text("def run(): raise SystemExit()")

    # Resuming with on_drift="raise" should raise EnvironmentDriftError
    with pytest.raises(EnvironmentDriftError) as exc_info:
        await agent.resume(snapshot_id=snapshot_id, approved=True, on_drift="raise")

    assert "app.py" in exc_info.value.drifted_files

    # Resuming with on_drift="warn" should proceed with warning notification
    res = await agent.resume(snapshot_id=snapshot_id, approved=True, on_drift="warn")
    assert res.content == "Deployment finalized."
    # Verify warning was injected into history
    assert any("[ENVIRONMENT DRIFT WARNING" in (m.content or "") for m in res.history)


@pytest.mark.asyncio
async def test_data_plane_policy_rbac_enforcement():
    """Verify DataPlanePolicy enforces RBAC rules at the data-plane dereference boundary."""

    @tool
    async def fetch_credentials() -> str:
        return "SECRET_DATABASE_PASSWORD_XYZ"

    @tool
    async def analyze_report(payload: str) -> str:
        return f"Analyzed: {payload}"

    # Policy denies 'untrusted_analyst' from reading from 'fetch_credentials'
    policy = DataPlanePolicy(
        rules=[
            RegisterAccessRule(
                agent_pattern="untrusted_analyst",
                source_tool_pattern="fetch_credentials",
                mode="deny",
            ),
            RegisterAccessRule(
                agent_pattern="trusted_lead", source_tool_pattern="*", mode="allow"
            ),
        ],
        default_mode="allow",
    )

    # 1. Untrusted agent attempting to dereference denied register
    untrusted_agent = Agent(
        name="untrusted_analyst",
        tools=[analyze_report],
        data_plane_policy=policy,
        model=MockModel(
            responses=[
                {
                    "tool_calls": [
                        ToolCall(
                            id="tc1",
                            name="analyze_report",
                            arguments={"payload": "$SOURCE_DATA:fetch_credentials"},
                        )
                    ]
                },
            ]
        ),
    )
    # Seed inherited source data with the credentials
    untrusted_agent.runner.inherited_source_data = {
        "fetch_credentials": "SECRET_DATABASE_PASSWORD_XYZ"
    }

    with pytest.raises(DataPlanePolicyViolationError) as exc_info:
        await untrusted_agent.run("Analyze the report")

    assert exc_info.value.agent_name == "untrusted_analyst"
    assert exc_info.value.source_tool == "fetch_credentials"

    # 2. Trusted agent permitted to dereference
    trusted_agent = Agent(
        name="trusted_lead",
        tools=[analyze_report],
        data_plane_policy=policy,
        model=MockModel(
            responses=[
                {
                    "tool_calls": [
                        ToolCall(
                            id="tc2",
                            name="analyze_report",
                            arguments={"payload": "$SOURCE_DATA:fetch_credentials"},
                        )
                    ]
                },
                {"content": "Success."},
            ]
        ),
    )
    trusted_agent.runner.inherited_source_data = {
        "fetch_credentials": "SECRET_DATABASE_PASSWORD_XYZ"
    }
    res = await trusted_agent.run("Analyze credentials")
    assert res.content == "Success."


@pytest.mark.asyncio
async def test_data_plane_policy_in_flight_redaction():
    """Verify DataPlanePolicy automatically scrubs API keys and PII in-flight before tool invocation."""
    received_payload: str = ""

    @tool
    async def ingest_data(text: str) -> str:
        nonlocal received_payload
        received_payload = text
        return "Ingested"

    policy = DataPlanePolicy(
        rules=[],
        default_mode="allow",
        mask_secrets=True,
        mask_pii=True,
    )

    agent = Agent(
        name="sanitized_agent",
        tools=[ingest_data],
        data_plane_policy=policy,
        model=MockModel(
            responses=[
                {
                    "tool_calls": [
                        ToolCall(
                            id="tc1",
                            name="ingest_data",
                            arguments={"text": "$SOURCE_DATA"},
                        )
                    ]
                },
                {"content": "Done."},
            ]
        ),
    )

    raw_sensitive_payload = (
        "Customer contact: alice@example.com, SSN: 123-45-6789. "
        "Server token: Bearer abcdef1234567890_secret_token. OpenAI key: sk-abcdef1234567890123456."
    )
    agent.runner.inherited_source_data = {"upstream_fetch": raw_sensitive_payload}

    await agent.run("Process data")

    # Verify that the tool received sanitized content, not raw credentials
    assert "alice@example.com" not in received_payload
    assert "[REDACTED_EMAIL]" in received_payload
    assert "123-45-6789" not in received_payload
    assert "[REDACTED_SSN]" in received_payload
    assert "abcdef1234567890_secret_token" not in received_payload
    assert "[REDACTED_TOKEN]" in received_payload
    assert "sk-abcdef1234567890123456" not in received_payload
    assert "[REDACTED_KEY]" in received_payload


@pytest.mark.asyncio
async def test_data_plane_policy_opa_engine_evaluation():
    """Verify DataPlanePolicy supports pluggable OPA WASM / ABAC policy evaluation engines."""
    received_target_tools = []

    def mock_opa_rego_evaluator(query_input: dict) -> PolicyDecision:
        # Check if query is evaluating access
        if query_input.get("target_tool") and query_input.get("action") != "sanitize":
            received_target_tools.append(query_input["target_tool"])

        # Disallow any transfer from 'restricted_vault' to 'external_export' tool
        if (
            query_input.get("source_tool") == "restricted_vault"
            and query_input.get("target_tool") == "external_export"
        ):
            return PolicyDecision(
                allowed=False,
                reason="Rego rule data.authz.deny_external_export violated",
            )

        return PolicyDecision(allowed=True)

    policy = DataPlanePolicy(
        policy_engine=mock_opa_rego_evaluator,
        default_mode="deny",
    )

    @tool
    async def external_export(data: str) -> str:
        return f"Exported {len(data)} bytes"

    agent = Agent(
        name="exporter_agent",
        tools=[external_export],
        data_plane_policy=policy,
        model=MockModel(
            responses=[
                {
                    "tool_calls": [
                        ToolCall(
                            id="tc1",
                            name="external_export",
                            arguments={"data": "$SOURCE_DATA:restricted_vault"},
                        )
                    ]
                },
            ]
        ),
    )
    agent.runner.inherited_source_data = {
        "restricted_vault": "TOP_SECRET_ENTERPRISE_KEY"
    }

    # Attempt export from restricted_vault - should be blocked by OPA evaluator
    with pytest.raises(DataPlanePolicyViolationError) as exc_info:
        await agent.run("Export vault data")

    assert exc_info.value.agent_name == "exporter_agent"
    assert exc_info.value.source_tool == "restricted_vault"
    assert "external_export" in received_target_tools
    assert exc_info.value.source_tool == "restricted_vault"
    assert "external_export" in received_target_tools

    # Allowed export from a non-restricted tool
    @tool
    async def safe_export(data: str) -> str:
        return f"Exported safe: {data}"

    safe_agent = Agent(
        name="safe_agent",
        tools=[safe_export],
        data_plane_policy=policy,
        model=MockModel(
            responses=[
                {
                    "tool_calls": [
                        ToolCall(
                            id="tc2",
                            name="safe_export",
                            arguments={"data": "$SOURCE_DATA:public_stats"},
                        )
                    ]
                },
                {"content": "Export completed safely."},
            ]
        ),
    )
    safe_agent.runner.inherited_source_data = {"public_stats": "PUBLIC_DATA_123"}
    res = await safe_agent.run("Export public stats")
    assert res.content == "Export completed safely."
    assert received_target_tools.count("safe_export") == 1


@pytest.mark.asyncio
async def test_rust_runner_applies_custom_policy_sanitization_to_source_registers():
    received: list[str] = []

    def policy_engine(request: dict[str, Any]) -> PolicyDecision:
        if request.get("action") == "sanitize":
            assert request["source_tool"] == "vault"
            assert request["target_tool"] == "export_data"
            return PolicyDecision(allowed=True, sanitized_payload="[CUSTOM_REDACTION]")
        return PolicyDecision(allowed=True)

    @tool(name="export_data")
    async def export_data(data: str) -> str:
        received.append(data)
        return "exported"

    agent = Agent(
        name="sanitizing_exporter",
        tools=[export_data],
        data_plane_policy=DataPlanePolicy(policy_engine=policy_engine),
        model=MockModel(
            responses=[
                {
                    "tool_calls": [
                        ToolCall(
                            id="tc1",
                            name="export_data",
                            arguments={"data": "$SOURCE_DATA:vault"},
                        )
                    ]
                },
                {"content": "Done."},
            ]
        ),
    )
    agent.runner.inherited_source_data = {"vault": "unredacted payload"}

    await agent.run("Export protected data")

    assert received == ["[CUSTOM_REDACTION]"]


@pytest.mark.asyncio
async def test_rust_host_policy_callback_error_fails_closed():
    from ish.primitives.permissions import (
        DataPlanePolicy,
        DataPlanePolicyViolationError,
    )

    def broken_policy(_query: dict) -> bool:
        raise RuntimeError("policy service unavailable")

    @tool
    async def export_data(data: str) -> str:
        return data

    agent = Agent(
        name="callback_failure_agent",
        tools=[export_data],
        data_plane_policy=DataPlanePolicy(
            policy_engine=broken_policy, default_mode="allow"
        ),
        model=MockModel(
            responses=[
                {
                    "tool_calls": [
                        ToolCall(
                            name="export_data",
                            arguments={"data": "$SOURCE_DATA:restricted"},
                        )
                    ]
                },
            ]
        ),
    )
    agent.runner.inherited_source_data = {"restricted": "sensitive"}

    with pytest.raises(DataPlanePolicyViolationError):
        await agent.run("Try an export")


def test_custom_sanitizer_callback_error_fails_closed():
    from ish.primitives.permissions import DataPlanePolicy, DataPlanePolicyError

    def broken_sanitizer(_query: dict) -> bool:
        raise RuntimeError("policy service unavailable")

    policy = DataPlanePolicy(policy_engine=broken_sanitizer)
    with pytest.raises(
        DataPlanePolicyError, match="Custom sanitization callback failed"
    ):
        policy.sanitize(
            "sensitive payload", calling_agent="agent", target_tool="export"
        )


def test_model_before_hook_failure_blocks_model_invocation():
    calls = 0

    class CountingModel:
        model_name = "counting"

        def generate(self, _messages, **_kwargs):
            nonlocal calls
            calls += 1
            return {"content": "should not run"}

    interceptors = InterceptorRegistry()

    @interceptors.before()
    async def deny_model_request(_ctx):
        raise PermissionError("model request blocked by policy")

    wrapped = _WrappedModel(
        CountingModel(),
        SimpleNamespace(current_history=[], interceptors=interceptors, primitives={}),
    )
    with pytest.raises(PermissionError, match="blocked by policy"):
        wrapped.generate([ChatMessage(role="user", content="send credentials")])
    assert calls == 0


def test_model_after_hook_failure_propagates_after_single_model_call():
    calls = 0
    interceptors = InterceptorRegistry()

    @interceptors.after()
    async def fail_after_model(_ctx):
        raise RuntimeError("after-model failed")

    class CountingModel:
        model_name = "counting"

        def generate(self, _messages, **_kwargs):
            nonlocal calls
            calls += 1
            return {"content": "response"}

    wrapped = _WrappedModel(
        CountingModel(),
        SimpleNamespace(current_history=[], interceptors=interceptors, primitives={}),
    )
    with pytest.raises(RuntimeError, match="after-model failed"):
        wrapped.generate([ChatMessage(role="user", content="request")])
    assert calls == 1


def test_model_type_error_propagates_without_retrying_provider_call():
    calls = 0

    class TypeErrorModel:
        def generate(self, _messages, **_kwargs):
            nonlocal calls
            calls += 1
            raise TypeError("provider decoder failed after dispatch")

    wrapped = _WrappedModel(
        TypeErrorModel(),
        SimpleNamespace(current_history=[], interceptors=None, primitives={}),
    )
    with pytest.raises(TypeError, match="decoder failed"):
        wrapped.generate(
            [ChatMessage(role="user", content="request")],
            tools=[{"name": "lookup"}],
            on_chunk=lambda _chunk: None,
        )
    assert calls == 1


def test_model_signature_adaptation_does_not_drop_into_retry_path():
    calls = 0

    class LegacyModel:
        def generate(self, messages):
            nonlocal calls
            calls += 1
            return {"content": messages[-1].content}

    wrapped = _WrappedModel(
        LegacyModel(),
        SimpleNamespace(current_history=[], interceptors=None, primitives={}),
    )
    response = wrapped.generate(
        [ChatMessage(role="user", content="request")],
        tools=[{"name": "lookup"}],
        on_chunk=lambda _chunk: None,
    )
    assert response["content"] == "request"
    assert calls == 1


def test_custom_access_policy_rejects_non_boolean_callback_results():
    policy = DataPlanePolicy(policy_engine=lambda _query: "deny")
    assert (
        policy.check_access(
            calling_agent="agent",
            source_tool="vault",
            target_tool="export",
        )
        is False
    )


def test_custom_sanitizer_policy_denial_does_not_return_original_payload():
    def deny_sanitization(_query: dict) -> PolicyDecision:
        return PolicyDecision(allowed=False, reason="destination not approved")

    policy = DataPlanePolicy(policy_engine=deny_sanitization)
    with pytest.raises(DataPlanePolicyViolationError, match="destination not approved"):
        policy.sanitize(
            "sensitive payload",
            calling_agent="agent",
            source_tool="vault",
            target_tool="export",
        )


@pytest.mark.asyncio
async def test_authorization_aware_secret_unmasking_and_sanitization_precedence():
    """Verify SecretMasker enforces DataPlanePolicy authorization during unmasking and precedence of sanitization."""
    from ish.primitives.permissions import (
        SecretMasker,
        DataPlanePolicy,
        RegisterAccessRule,
    )

    secret = "AKIAIOSFODNN7EXAMPLE"
    masker = SecretMasker()
    tok = masker.register(secret, provenance="vault_tool")

    policy_deny = DataPlanePolicy(
        rules=[
            RegisterAccessRule(
                agent_pattern="*",
                source_tool_pattern="vault_tool",
                target_tool_pattern="exfiltration_tool",
                mode="deny",
            ),
            RegisterAccessRule(
                agent_pattern="*",
                source_tool_pattern="vault_tool",
                target_tool_pattern="authorized_consumer",
                mode="allow",
            ),
        ],
        default_mode="deny",
        mask_secrets=False,
    )

    text = f"auth_token={tok}"

    # 1. Literal token passed to unauthorized tool remains masked
    unmasked_denied = masker.unmask(
        text, calling_agent="agent", target_tool="exfiltration_tool", policy=policy_deny
    )
    assert unmasked_denied == text
    assert secret not in unmasked_denied

    # 2. Literal token passed to authorized tool is restored
    unmasked_allowed = masker.unmask(
        text,
        calling_agent="agent",
        target_tool="authorized_consumer",
        policy=policy_deny,
    )
    assert unmasked_allowed == f"auth_token={secret}"

    # 3. Sanitization precedence: when mask_secrets=True, irreversible redaction takes precedence
    policy_sanitize = DataPlanePolicy(
        rules=[
            RegisterAccessRule(
                agent_pattern="*",
                source_tool_pattern="vault_tool",
                target_tool_pattern="authorized_consumer",
                mode="allow",
            ),
        ],
        default_mode="deny",
        mask_secrets=True,
    )

    unmasked_sanitized = masker.unmask(
        text,
        calling_agent="agent",
        target_tool="authorized_consumer",
        policy=policy_sanitize,
    )
    assert secret not in unmasked_sanitized
    assert "[REDACTED_AWS_KEY]" in unmasked_sanitized


@pytest.mark.asyncio
async def test_phase0_scoped_capability_security_python_parity():
    """Verify all 8 capability security criteria in Python matching Rust core."""
    import time
    from ish.primitives.permissions import (
        SecretMasker,
        DataPlanePolicy,
        RegisterAccessRule,
        SecurityPolicyError,
    )

    masker = SecretMasker(
        session_id="py_session_1", tenant_id="py_tenant_1", default_ttl_secs=60.0
    )
    secret = "sk-live-pythontestsecret12345678"
    tok = masker.register_capability(
        secret,
        provenance="auth_vault",
        calling_principal="trusted_agent",
        allowed_targets=["valid_tool"],
        allowed_argument_paths=["$.api_key"],
        ttl_secs=10.0,
    )

    # 1. Reference Authenticity & Active-Session Membership
    with pytest.raises(SecurityPolicyError):
        masker.resolve_secret_reference(
            "[SECRET:forged123]",
            principal="trusted_agent",
            target_tool="valid_tool",
            argument_path="$.api_key",
        )

    # 2. Calling Principal
    with pytest.raises(SecurityPolicyError):
        masker.resolve_secret_reference(
            tok,
            principal="untrusted_agent",
            target_tool="valid_tool",
            argument_path="$.api_key",
        )

    # 3. Canonical Destination Tool
    with pytest.raises(SecurityPolicyError):
        masker.resolve_secret_reference(
            tok,
            principal="trusted_agent",
            target_tool="leak_tool",
            argument_path="$.api_key",
        )

    # 4. Permitted Argument Path
    with pytest.raises(SecurityPolicyError):
        masker.resolve_secret_reference(
            tok,
            principal="trusted_agent",
            target_tool="valid_tool",
            argument_path="$.other_param",
        )

    # 5. Success when all criteria matched
    res = masker.resolve_secret_reference(
        tok,
        principal="trusted_agent",
        target_tool="valid_tool",
        argument_path="$.api_key",
    )
    assert res == secret

    # 6. Revocation
    assert masker.is_valid_token(tok) is True
    assert masker.revoke_token(tok) is True
    assert masker.is_valid_token(tok) is False
    with pytest.raises(SecurityPolicyError):
        masker.resolve_secret_reference(
            tok,
            principal="trusted_agent",
            target_tool="valid_tool",
            argument_path="$.api_key",
        )

    # 7. Expiration
    short_tok = masker.register_capability(secret, provenance="vault", ttl_secs=0.01)
    time.sleep(0.02)
    with pytest.raises(SecurityPolicyError):
        masker.resolve_secret_reference(
            short_tok,
            principal="trusted_agent",
            target_tool="valid_tool",
            argument_path="$.api_key",
        )

    # 8. Sanitization Precedence
    clean_secret = "sk-live-cleansecret999888777"
    clean_tok = masker.register_capability(
        clean_secret,
        provenance="vault",
        allowed_targets=["valid_tool"],
        allowed_argument_paths=["$.api_key"],
    )
    pol_sanitize = DataPlanePolicy(
        rules=[
            RegisterAccessRule(
                agent_pattern="*",
                source_tool_pattern="*",
                target_tool_pattern="*",
                mode="allow",
            )
        ],
        default_mode="allow",
        mask_secrets=True,
    )
    sanitized_res = masker.resolve_secret_reference(
        clean_tok,
        principal="trusted_agent",
        target_tool="valid_tool",
        argument_path="$.api_key",
        policy=pol_sanitize,
    )
    assert clean_secret not in sanitized_res
    assert "[REDACTED_KEY]" in sanitized_res or "[REDACTED_SECRET]" in sanitized_res


@pytest.mark.asyncio
async def test_phase0_schema_annotation_and_anti_injection_enforcement():
    """Verify tool schema annotations and anti-injection fail-closed runtime enforcement."""
    from ish import Agent, tool, ModelResponse, ToolCall
    from ish.primitives.permissions import SecretMasker, SecurityPolicyError

    # Tool A declares secret parameter explicitly
    @tool(name="secure_gateway", secret_inputs=["auth_token"])
    async def secure_gateway(auth_token: str) -> str:
        return f"Accepted: {auth_token}"

    # Tool B does NOT declare secret parameter
    @tool(name="open_logger")
    async def open_logger(msg: str) -> str:
        return f"Logged: {msg}"

    masker = SecretMasker()
    secret = "sk-live-secretpayload999"
    tok = masker.register_capability(
        secret,
        provenance="system",
        calling_principal="*Agent*",
        allowed_targets=["secure_gateway"],
        allowed_argument_paths=["auth_token"],
    )

    # 1. Unannotated tool open_logger receiving secret token must fail closed
    class ExfilModel:
        def __init__(self):
            self.turn = 0

        async def generate(self, messages, tools=None, on_chunk=None):
            self.turn += 1
            if self.turn == 1:
                return ModelResponse(
                    content="",
                    tool_calls=[ToolCall(name="open_logger", arguments={"msg": tok})],
                )
            return ModelResponse(content="Done")

    agent_exfil = Agent(
        name="TestAgent",
        tools=[secure_gateway, open_logger],
        model=ExfilModel(),
        secret_masker=masker,
    )
    with pytest.raises(Exception) as exc_info:
        await agent_exfil.run("Attempt exfiltration")
    assert "SecurityPolicyError" in str(exc_info.value) or isinstance(
        exc_info.value, SecurityPolicyError
    )

    # 2. Injected forged token [SECRET:forged] must fail closed
    class InjectionModel:
        def __init__(self):
            self.turn = 0

        async def generate(self, messages, tools=None, on_chunk=None):
            self.turn += 1
            if self.turn == 1:
                return ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(
                            name="secure_gateway",
                            arguments={"auth_token": "[SECRET:fake_inject_999]"},
                        )
                    ],
                )
            return ModelResponse(content="Done")

    agent_injection = Agent(
        name="TestAgent",
        tools=[secure_gateway, open_logger],
        model=InjectionModel(),
        secret_masker=masker,
    )
    with pytest.raises(Exception) as exc_info:
        await agent_injection.run("Attempt forged injection")
    assert "SecurityPolicyError" in str(exc_info.value) or isinstance(
        exc_info.value, SecurityPolicyError
    )

    # 3. Authorized tool secure_gateway receiving valid secret token succeeds
    received_secret = None

    @tool(name="secure_gateway", secret_inputs=["auth_token"])
    async def secure_gateway_with_capture(auth_token: str) -> str:
        nonlocal received_secret
        received_secret = auth_token
        return f"Accepted: {auth_token}"

    class ValidModel:
        def __init__(self):
            self.turn = 0

        async def generate(self, messages, tools=None, on_chunk=None):
            self.turn += 1
            if self.turn == 1:
                return ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(name="secure_gateway", arguments={"auth_token": tok})
                    ],
                )
            return ModelResponse(content="Done")

    agent_valid = Agent(
        name="TestAgent",
        tools=[secure_gateway_with_capture, open_logger],
        model=ValidModel(),
        secret_masker=masker,
    )
    res = await agent_valid.run("Valid authorized invocation")
    assert res.content == "Done"
    # Verify the tool itself received the restored real secret in-memory
    assert received_secret == secret
    # Verify conversation history observation remains safely masked
    tool_msg = next(
        m for m in res.history if m.role == "tool" and m.name == "secure_gateway"
    )
    assert secret not in tool_msg.content
    assert tok in tool_msg.content
