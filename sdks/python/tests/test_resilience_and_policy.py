from ish.functions import capture_environment_fingerprint, verify_environment_integrity
from ish.dto import PolicyDecision, RegisterAccessRule
from ish import AgentRequest
from mock_model import host_model, MockModel
import asyncio
import json
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest
from ish.errors import IshError, SecurityPolicyError
from ish import (
    Agent,
    HostModelProvider,
    tool,
    ApprovalRequiredError,
    ChatMessage,
    DataPlanePolicy,
    DataPlanePolicyViolationError,
    PersistenceStore,
    ToolCall,
)


def test_environment_fingerprint_and_drift_detection(tmp_path: Path):
    """Verify capture_environment_fingerprint and verify_environment_integrity detect file modifications."""
    file_a = tmp_path / "config.py"
    file_b = tmp_path / "data.json"
    file_a.write_text("DEBUG = True")
    file_b.write_text('{"count": 10}')

    fingerprint = capture_environment_fingerprint(base_dir=str(tmp_path))
    assert "config.py" in fingerprint["file_hashes"]
    assert "data.json" in fingerprint["file_hashes"]

    # No drift initially
    assert verify_environment_integrity(file_hashes=fingerprint["file_hashes"], base_dir=str(tmp_path))["drift"] == {}

    # Mutate file_a
    file_a.write_text("DEBUG = False")
    drift = verify_environment_integrity(file_hashes=fingerprint["file_hashes"], base_dir=str(tmp_path))["drift"]
    assert "config.py" in drift
    assert drift["config.py"][0] != drift["config.py"][1]
    assert "data.json" not in drift

    # Delete file_b
    file_b.unlink()
    drift2 = verify_environment_integrity(file_hashes=fingerprint["file_hashes"], base_dir=str(tmp_path))["drift"]
    assert "DELETED" in drift2["data.json"]


@pytest.mark.asyncio


@pytest.mark.asyncio
async def test_data_plane_policy_rbac_enforcement():
    """Verify DataPlanePolicy enforces RBAC rules at the data-plane dereference boundary."""

    @tool(name='fetch_credentials', description='Test helper for fetch_credentials.')
    async def fetch_credentials() -> str:
        return "SECRET_DATABASE_PASSWORD_XYZ"

    @tool(name='analyze_report', description='Test helper for analyze_report.')
    async def analyze_report(payload: str) -> str:
        return f"Analyzed: {payload}"

    # Policy denies 'untrusted_analyst' from reading from 'fetch_credentials'
    policy = DataPlanePolicy(
        rules=[
            dict(
                agent_pattern="untrusted_analyst",
                source_tool_pattern="fetch_credentials",
                mode="deny",
            ),
            dict(
                agent_pattern="trusted_lead", source_tool_pattern="*", mode="allow"
            ),
        ],
        default_mode="allow",
    )

    # 1. Untrusted agent attempting to dereference denied register
    untrusted_agent = Agent(request=AgentRequest(
        agent_name="untrusted_analyst",
        tools=[analyze_report],
        data_plane_policy=policy,
        model_provider=host_model(MockModel(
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
        )),
    ))
    # Seed inherited source data with the credentials
    untrusted_agent._request["inherited_source_data"] = {
        "fetch_credentials": "SECRET_DATABASE_PASSWORD_XYZ"
    }

    with pytest.raises(RuntimeError, match="Access denied: untrusted_analyst calling analyze_report") as exc_info:
        await untrusted_agent.run_async("Analyze the report")

    # 2. Trusted agent permitted to dereference
    trusted_agent = Agent(request=AgentRequest(
        agent_name="trusted_lead",
        tools=[analyze_report],
        data_plane_policy=policy,
        model_provider=host_model(MockModel(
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
        )),
    ))
    trusted_agent._request["inherited_source_data"] = {
        "fetch_credentials": "SECRET_DATABASE_PASSWORD_XYZ"
    }
    res = await trusted_agent.run_async("Analyze credentials")
    assert res.content == "Success."


@pytest.mark.asyncio
async def test_data_plane_policy_in_flight_redaction():
    """Verify DataPlanePolicy automatically scrubs API keys and PII in-flight before tool invocation."""
    received_payload: str = ""

    @tool(name='ingest_data', description='Test helper for ingest_data.')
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

    agent = Agent(request=AgentRequest(
        agent_name="sanitized_agent",
        tools=[ingest_data],
        data_plane_policy=policy,
        model_provider=host_model(MockModel(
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
        )),
    ))

    raw_sensitive_payload = (
        "Customer contact: alice@example.com, SSN: 123-45-6789. "
        "Server token: Bearer abcdef1234567890_secret_token. OpenAI key: sk-abcdef1234567890123456."
    )
    agent._request["inherited_source_data"] = {"upstream_fetch": raw_sensitive_payload}

    await agent.run_async("Process data")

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

    policy = DataPlanePolicy(default_mode="deny")

    @tool(name='external_export', description='Test helper for external_export.')
    async def external_export(data: str) -> str:
        return f"Exported {len(data)} bytes"

    agent = Agent(request=AgentRequest(
        agent_name="exporter_agent",
        tools=[external_export],
        data_plane_policy=policy,
        policy_engine=mock_opa_rego_evaluator,
        model_provider=host_model(MockModel(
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
        )),
    ))
    agent._request["inherited_source_data"] = {
        "restricted_vault": "TOP_SECRET_ENTERPRISE_KEY"
    }

    # Attempt export from restricted_vault - should be blocked by OPA evaluator
    with pytest.raises(RuntimeError, match="Access denied: exporter_agent calling external_export") as exc_info:
        await agent.run_async("Export vault data")
    assert "external_export" in received_target_tools
    assert "external_export" in received_target_tools

    # Allowed export from a non-restricted tool
    @tool(name='safe_export', description='Test helper for safe_export.')
    async def safe_export(data: str) -> str:
        return f"Exported safe: {data}"

    safe_agent = Agent(request=AgentRequest(
        agent_name="safe_agent",
        tools=[safe_export],
        data_plane_policy=policy,
        policy_engine=mock_opa_rego_evaluator,
        model_provider=host_model(MockModel(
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
        )),
    ))
    safe_agent._request["inherited_source_data"] = {"public_stats": "PUBLIC_DATA_123"}
    res = await safe_agent.run_async("Export public stats")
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

    @tool(name='export_data', description='Test helper for export_data.')
    async def export_data(data: str) -> str:
        received.append(data)
        return "exported"

    agent = Agent(request=AgentRequest(
        agent_name="sanitizing_exporter",
        tools=[export_data],
        policy_engine=policy_engine,
        data_plane_policy=DataPlanePolicy(),
        model_provider=host_model(MockModel(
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
        )),
    ))
    agent._request["inherited_source_data"] = {"vault": "unredacted payload"}

    await agent.run_async("Export protected data")

    assert received == ["[CUSTOM_REDACTION]"]



async def _run_engine_export(policy_engine, payload="sensitive payload"):
    received: list[str] = []

    @tool(name="export", description="Test helper for export.")
    async def export(data: str) -> str:
        received.append(data)
        return "exported"

    agent = Agent(request=AgentRequest(
        agent_name="agent",
        tools=[export],
        policy_engine=policy_engine,
        data_plane_policy=DataPlanePolicy(),
        model_provider=host_model(MockModel(
            responses=[
                {"tool_calls": [ToolCall(name="export", arguments={"data": "$SOURCE_DATA:vault"})]},
                {"content": "Done."},
            ]
        )),
    ))
    agent._request["inherited_source_data"] = {"vault": payload}
    await agent.run_async("Export")
    return received

def test_custom_policy_sanitizer_receives_empty_payload():
    requests: list[dict[str, Any]] = []

    def policy_engine(request: dict[str, Any]) -> PolicyDecision:
        requests.append(request)
        return PolicyDecision(allowed=True, sanitized_payload="empty-through-callback")

    assert asyncio.run(_run_engine_export(policy_engine, payload="")) == ["empty-through-callback"]
    assert any(request["action"] == "sanitize" for request in requests)


@pytest.mark.asyncio
async def test_rust_host_policy_callback_error_fails_closed():
    from ish.primitives.permissions import (
        DataPlanePolicy,
        DataPlanePolicyViolationError,
    )

    def broken_policy(_query: dict) -> bool:
        raise RuntimeError("policy service unavailable")

    @tool(name='export_data', description='Test helper for export_data.')
    async def export_data(data: str) -> str:
        return data

    agent = Agent(request=AgentRequest(
        agent_name="callback_failure_agent",
        tools=[export_data],
        policy_engine=broken_policy,
        data_plane_policy=DataPlanePolicy(default_mode="allow"),
        model_provider=host_model(MockModel(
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
        )),
    ))
    agent._request["inherited_source_data"] = {"restricted": "sensitive"}

    with pytest.raises(RuntimeError, match="Access denied: callback_failure_agent calling export_data"):
        await agent.run_async("Try an export")


def test_custom_sanitizer_callback_exception_fails_closed():
    from ish.primitives.permissions import DataPlanePolicy

    def broken_sanitizer(query: dict) -> bool:
        if query.get("action") == "sanitize":
            raise RuntimeError("policy service unavailable")
        return True

    # The host exception fails the run closed through the Rust callback boundary.
    with pytest.raises(RuntimeError, match="policy service unavailable"):
        asyncio.run(_run_engine_export(broken_sanitizer))


def test_model_type_error_propagates_without_retrying_provider_call():
    calls = 0

    class TypeErrorModel:
        def generate(self, _messages, tools=None, chunks=None):
            nonlocal calls
            calls += 1
            raise TypeError("provider decoder failed after dispatch")

    agent = Agent(request=AgentRequest(agent_name="decoder", model_provider=HostModelProvider.of(TypeErrorModel())))
    with pytest.raises(IshError, match="decoder failed"):
        agent.run("request")
    assert calls == 1


def test_model_provider_receives_the_messages_tools_and_chunks_positionally():
    seen = []

    class PositionalModel:
        def generate(self, messages, tools, chunks):
            seen.append((messages[-1].content, tools, chunks))
            return {"content": messages[-1].content}

    agent = Agent(request=AgentRequest(agent_name="positional", model_provider=HostModelProvider.of(PositionalModel())))
    assert agent.run("request").content == "request"
    assert seen == [("request", [], None)]


def test_custom_access_policy_rejects_non_boolean_callback_results():
    # A non-boolean decision fails closed at the Rust access boundary.
    with pytest.raises(RuntimeError, match="Access denied: agent calling export"):
        asyncio.run(_run_engine_export(lambda _query: "deny"))


def test_custom_sanitizer_policy_denial_does_not_return_original_payload():
    def deny_sanitization(query: dict) -> PolicyDecision:
        if query.get("action") == "sanitize":
            return PolicyDecision(allowed=False, reason="destination not approved")
        return PolicyDecision(allowed=True)

    with pytest.raises(RuntimeError, match="destination not approved"):
        asyncio.run(_run_engine_export(deny_sanitization))


@pytest.mark.asyncio
async def test_authorization_aware_secret_unmasking_and_sanitization_precedence():
    """Verify SecretMasker enforces DataPlanePolicy authorization during unmasking and precedence of sanitization."""
    from ish.primitives.permissions import (
        SecretMasker,
        DataPlanePolicy,
    )

    secret = "AKIAIOSFODNN7EXAMPLE"
    masker = SecretMasker()
    tok = masker.register(secret=secret, provenance="vault_tool")

    policy_deny = DataPlanePolicy(
        rules=[
            dict(
                agent_pattern="*",
                source_tool_pattern="vault_tool",
                target_tool_pattern="exfiltration_tool",
                mode="deny",
            ),
            dict(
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
    unmasked_denied = masker.unmask_text(text=text, principal="agent", target_tool="exfiltration_tool", policy_handle=policy_deny.handle)
    assert unmasked_denied == text
    assert secret not in unmasked_denied

    # 2. Literal token passed to authorized tool is restored
    unmasked_allowed = masker.unmask_text(text=text, principal="agent", target_tool="authorized_consumer", policy_handle=policy_deny.handle)
    assert unmasked_allowed == f"auth_token={secret}"

    # 3. Sanitization precedence: when mask_secrets=True, irreversible redaction takes precedence
    policy_sanitize = DataPlanePolicy(
        rules=[
            dict(
                agent_pattern="*",
                source_tool_pattern="vault_tool",
                target_tool_pattern="authorized_consumer",
                mode="allow",
            ),
        ],
        default_mode="deny",
        mask_secrets=True,
    )

    unmasked_sanitized = masker.unmask_text(text=text, principal="agent", target_tool="authorized_consumer", policy_handle=policy_sanitize.handle)
    assert secret not in unmasked_sanitized
    assert "[REDACTED_AWS_KEY]" in unmasked_sanitized



import contextlib


@contextlib.contextmanager
def _security_policy_refusal(match):
    """Rust refuses with code security_policy_violation and its text; the facade raises the typed SecurityPolicyError."""
    with pytest.raises(SecurityPolicyError, match=match) as error:
        yield
    assert error.value.code == "security_policy_violation"

@pytest.mark.asyncio
async def test_phase0_scoped_capability_security_python_parity():
    """Verify all 8 capability security criteria in Python matching Rust core."""
    import time
    from ish.primitives.permissions import (
        SecretMasker,
        DataPlanePolicy,
    )

    masker = SecretMasker(
        session_id="py_session_1", tenant_id="py_tenant_1", default_ttl_secs=60.0
    )
    secret = "sk-live-pythontestsecret12345678"
    tok = masker.register_capability(
        secret=secret,
        provenance="auth_vault",
        calling_principal="trusted_agent",
        allowed_targets=["valid_tool"],
        allowed_argument_paths=["$.api_key"],
        ttl_secs=10.0,
    )

    # 1. Reference Authenticity & Active-Session Membership
    with _security_policy_refusal(r"^SecurityPolicyError: Forged or unissued secret reference '\[SECRET:forged123\]' rejected by anti-injection gate$"):
        masker.resolve_secret_reference(
            token="[SECRET:forged123]",
            principal="trusted_agent",
            target_tool="valid_tool",
            argument_path="$.api_key",
        )

    # 2. Calling Principal
    with _security_policy_refusal(r"^SecurityPolicyError: Principal 'untrusted_agent' is not authorized"):
        masker.resolve_secret_reference(
            token=tok,
            principal="untrusted_agent",
            target_tool="valid_tool",
            argument_path="$.api_key",
        )

    # 3. Canonical Destination Tool
    with _security_policy_refusal(r"^SecurityPolicyError: Target tool 'leak_tool' is unauthorized to receive secret"):
        masker.resolve_secret_reference(
            token=tok,
            principal="trusted_agent",
            target_tool="leak_tool",
            argument_path="$.api_key",
        )

    # 4. Permitted Argument Path
    with _security_policy_refusal(r"^SecurityPolicyError: Argument path '\$\.other_param' is not permitted for secret delivery"):
        masker.resolve_secret_reference(
            token=tok,
            principal="trusted_agent",
            target_tool="valid_tool",
            argument_path="$.other_param",
        )

    # 5. Success when all criteria matched
    res = masker.resolve_secret_reference(
        token=tok,
        principal="trusted_agent",
        target_tool="valid_tool",
        argument_path="$.api_key",
    )
    assert res == secret

    # 6. Revocation
    assert masker.is_valid_token(token=tok) is True
    assert masker.revoke_token(token=tok) is True
    assert masker.is_valid_token(token=tok) is False
    with _security_policy_refusal(r"^SecurityPolicyError: Token '\[SECRET:[^\]]+\]' has been revoked$"):
        masker.resolve_secret_reference(
            token=tok,
            principal="trusted_agent",
            target_tool="valid_tool",
            argument_path="$.api_key",
        )

    # 7. Expiration
    short_tok = masker.register_capability(secret=secret, provenance="vault", ttl_secs=0.01)
    time.sleep(0.02)
    with _security_policy_refusal(r"^SecurityPolicyError: Token '\[SECRET:[^\]]+\]' has expired"):
        masker.resolve_secret_reference(
            token=short_tok,
            principal="trusted_agent",
            target_tool="valid_tool",
            argument_path="$.api_key",
        )

    # 8. Sanitization Precedence
    clean_secret = "sk-live-cleansecret999888777"
    clean_tok = masker.register_capability(
        secret=clean_secret,
        provenance="vault",
        allowed_targets=["valid_tool"],
        allowed_argument_paths=["$.api_key"],
    )
    pol_sanitize = DataPlanePolicy(
        rules=[
            dict(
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
        token=clean_tok,
        principal="trusted_agent",
        target_tool="valid_tool",
        argument_path="$.api_key",
        policy_handle=pol_sanitize.handle,
    )
    assert clean_secret not in sanitized_res
    assert "[REDACTED_KEY]" in sanitized_res or "[REDACTED_SECRET]" in sanitized_res


@pytest.mark.asyncio
async def test_phase0_schema_annotation_and_anti_injection_enforcement():
    """Verify tool schema annotations and anti-injection fail-closed runtime enforcement."""
    from ish import Agent, tool, ModelResponse, ToolCall
    from ish.primitives.permissions import SecretMasker, SecurityPolicyError

    # Tool A declares secret parameter explicitly
    @tool(name='secure_gateway', secret_inputs=['auth_token'], description='Test helper for secure_gateway.')
    async def secure_gateway(auth_token: str) -> str:
        return f"Accepted: {auth_token}"

    # Tool B does NOT declare secret parameter
    @tool(name='open_logger', description='Test helper for open_logger.')
    async def open_logger(msg: str) -> str:
        return f"Logged: {msg}"

    masker = SecretMasker()
    secret = "sk-live-secretpayload999"
    tok = masker.register_capability(
        secret=secret,
        provenance="system",
        calling_principal="*Agent*",
        allowed_targets=["secure_gateway"],
        allowed_argument_paths=["auth_token"],
    )

    # 1. Unannotated tool open_logger receiving secret token must fail closed
    class ExfilModel:
        def __init__(self):
            self.turn = 0

        async def generate_async(self, messages, tools=None, chunks=None):
            self.turn += 1
            if self.turn == 1:
                return ModelResponse(
                    content="",
                    tool_calls=[ToolCall(name="open_logger", arguments={"msg": tok})],
                )
            return ModelResponse(content="Done")

    agent_exfil = Agent(request=AgentRequest(
        agent_name="TestAgent",
        tools=[secure_gateway, open_logger],
        model_provider=host_model(ExfilModel()),
        secret_masker_handle=masker,
    ))
    with pytest.raises(Exception) as exc_info:
        await agent_exfil.run_async("Attempt exfiltration")
    assert "SecurityPolicyError" in str(exc_info.value) or isinstance(
        exc_info.value, SecurityPolicyError
    )

    # 2. Injected forged token [SECRET:forged] must fail closed
    class InjectionModel:
        def __init__(self):
            self.turn = 0

        async def generate_async(self, messages, tools=None, chunks=None):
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

    agent_injection = Agent(request=AgentRequest(
        agent_name="TestAgent",
        tools=[secure_gateway, open_logger],
        model_provider=host_model(InjectionModel()),
        secret_masker_handle=masker,
    ))
    with pytest.raises(Exception) as exc_info:
        await agent_injection.run_async("Attempt forged injection")
    assert "SecurityPolicyError" in str(exc_info.value) or isinstance(
        exc_info.value, SecurityPolicyError
    )

    # 3. Authorized tool secure_gateway receiving valid secret token succeeds
    received_secret = None

    @tool(name='secure_gateway', secret_inputs=['auth_token'], description='Test helper for secure_gateway.')
    async def secure_gateway_with_capture(auth_token: str) -> str:
        nonlocal received_secret
        received_secret = auth_token
        return f"Accepted: {auth_token}"

    class ValidModel:
        def __init__(self):
            self.turn = 0

        async def generate_async(self, messages, tools=None, chunks=None):
            self.turn += 1
            if self.turn == 1:
                return ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(name="secure_gateway", arguments={"auth_token": tok})
                    ],
                )
            return ModelResponse(content="Done")

    agent_valid = Agent(request=AgentRequest(
        agent_name="TestAgent",
        tools=[secure_gateway_with_capture, open_logger],
        model_provider=host_model(ValidModel()),
        secret_masker_handle=masker,
    ))
    res = await agent_valid.run_async("Valid authorized invocation")
    assert res.content == "Done"
    # Verify the tool itself received the restored real secret in-memory
    assert received_secret == secret
    # Verify conversation history observation remains safely masked
    tool_msg = next(
        m for m in res.history if m.role == "tool" and m.name == "secure_gateway"
    )
    assert secret not in tool_msg.content
    assert tok in tool_msg.content
