"""Regression tests for the Python host-object handle boundary."""
from ish.primitives.runner import RunnerOptions
from ish.dto import PolicyDecision, RegisterAccessRule
from ish import AgentRequest

from mock_model import host_model, host_of, MockModel

import asyncio
import contextvars
from typing import Any

import pytest

from ish import _ish_core
from ish.errors import IshError, ModelFailureError
from ish import (
    ObjectTable,
    Agent,
    ApprovalRequiredError,
    ChatMessage,
    ContextStore,
    DataPlanePolicy,
    DataPlanePolicyViolationError,
    EntityType,
    GuardrailViolationError,
    HostModelProvider,
    HostModelRequest,
    ModelResponse,
    SecretMasker,
    ToolCall,
    tool,
)
from ish.primitives.permissions import (
    AmbiguityError,
    MissingHandleError,
    SecurityPolicyError,
)


def test_runner_rejects_python_owned_object_and_blob_stores():
    with pytest.raises(IshError, match="object_table must be an ObjectTable, not object") as refused:
        host_of(Agent(request=AgentRequest(object_table_handle={})))
    assert refused.value.code == "invalid_argument"
    with pytest.raises(IshError, match="blob_table must be a BlobTable, not object"):
        host_of(Agent(request=AgentRequest(blob_table_handle={})))


def _model_for_arguments(arguments: dict[str, Any]) -> MockModel:
    return MockModel(
        [
            ModelResponse(
                content="Resolve the supplied host reference.",
                tool_calls=[ToolCall(name="consume_ref", arguments=arguments)],
            ),
            ModelResponse(content="Done."),
        ]
    )


def test_secret_masker_default_ttl_is_not_sent_by_python_wrapper(monkeypatch):
    from ish import _kernel

    requests = []
    original = _kernel.call

    def call(operation, payload=None):
        if operation == "security.masker.create":
            requests.append(payload)
        return original(operation, payload)

    monkeypatch.setattr(_kernel, "call", call)
    SecretMasker(known_secrets=["known-secret-default"])
    SecretMasker(known_secrets=["known-secret-override"], default_ttl_secs=75.0)

    assert requests[0] == {"known_secrets": ["known-secret-default"]}
    assert requests[1] == {"known_secrets": ["known-secret-override"], "default_ttl_secs": 75.0}


@pytest.mark.asyncio
async def test_host_model_provider_receives_shared_rust_request():
    requests: list[HostModelRequest] = []

    async def generate(request: HostModelRequest) -> ModelResponse:
        requests.append(request)
        if len(requests) == 1:
            return ModelResponse(
                content=None,
                tool_calls=[
                    ToolCall(
                        id="host-call-1",
                        name="lookup",
                        arguments={"key": "parity"},
                    )
                ],
                prompt_tokens=2,
                completion_tokens=1,
            )
        return ModelResponse(
            content='{"answer":"host provider worked"}',
            prompt_tokens=3,
            completion_tokens=2,
        )

    @tool(name='lookup', description='Look up a parity fixture.')
    async def lookup(key: str) -> str:
        return f"value:{key}"

    schema = {
        "type": "object",
        "properties": {"answer": {"type": "string"}},
        "required": ["answer"],
    }
    agent = Agent(request=AgentRequest(
        model_provider=HostModelProvider(
            generate,
            options={"temperature": 0.25, "name": "host-fixture"},
        ),
        tools=[lookup],
        structured_output_schema=schema,
    ))
    result = await agent.run_async("Use lookup and return a JSON answer.")
    assert result.content == '{"answer":"host provider worked"}'
    assert result.tool_calls_count == 1
    assert len(requests) == 2
    assert requests[0].messages[-1].content == "Use lookup and return a JSON answer."
    assert any(
        tool_schema.get("function", {}).get("name") == "lookup"
        for tool_schema in requests[0].tools
    )
    assert all(request.output_schema == schema for request in requests)
    assert all(
        request.options == {"temperature": 0.25, "name": "host-fixture"}
        for request in requests
    )


@pytest.mark.asyncio
async def test_host_model_provider_streams_response_and_preserves_options():
    requests: list[HostModelRequest] = []

    def generate(request: HostModelRequest) -> ModelResponse:
        requests.append(request)
        return ModelResponse(
            content="host stream response",
            prompt_tokens=1,
            completion_tokens=2,
        )

    agent = Agent(request=AgentRequest(
        model_provider=HostModelProvider(generate, options={"temperature": 0.2}),
    ))
    events = [event async for event in agent.stream_async("Stream this response.")]
    assert any(
        event.event_type == "token" and event.data == "host stream response"
        for event in events
    ), events
    assert events[-1].event_type == "done"
    assert requests[0].messages[-1].content == "Stream this response."
    assert requests[0].options == {"temperature": 0.2}


@pytest.mark.asyncio
async def test_host_model_provider_preserves_callback_exception_type():
    original = LookupError("host model fixture failed")

    async def generate(_request: HostModelRequest) -> ModelResponse:
        raise original

    agent = Agent(request=AgentRequest(model_provider=HostModelProvider(generate)))
    with pytest.raises(ModelFailureError, match="host model fixture failed") as raised:
        await agent.run_async("This request should fail in the provider.")
    assert raised.value.__cause__ is original


def test_data_plane_policy_default_is_rust_owned_and_overridable():
    check = dict(agent_name="agent", source_tool="source", target_tool="target")
    assert DataPlanePolicy().check(**check) is True
    assert DataPlanePolicy(default_mode="allow").check(**check) is True
    assert DataPlanePolicy(default_mode="deny").check(**check) is False


def test_native_nested_sanitizer_preserves_opaque_paths_and_object_ids():
    opaque_by_path = object()
    opaque_by_id = {"email": "must stay untouched@example.com"}
    policy = DataPlanePolicy(mask_pii=True)
    payload = {
        "contact": {"email": "alice@example.com"},
        "host_path": opaque_by_path,
        "host_id": opaque_by_id,
        "items": ["call 212-555-0199"],
    }

    sanitized = _ish_core.sanitize_nested_data_plane_py(
        payload,
        policy,
        {("host_path",)},
        {id(opaque_by_id)},
    )

    assert sanitized["contact"]["email"] == "[REDACTED_EMAIL]"
    assert sanitized["items"] == ["call [REDACTED_PHONE]"]
    assert sanitized["host_path"] is opaque_by_path
    assert sanitized["host_id"] is opaque_by_id
    assert sanitized is not payload
    assert sanitized["contact"] is not payload["contact"]


def test_native_forged_secret_scan_reports_nested_path_and_skips_opaque_values():
    opaque_by_path = {"value": "[SECRET:opaque-path]"}
    opaque_by_id = ["[SECRET:opaque-id]"]
    paths = {("opaque_path",)}
    ids = {id(opaque_by_id)}

    assert (
        _ish_core.find_forged_secret_path_py(
            {"ordinary": ["ok", {"token": "[SECRET:forged]"}]}, set(), set()
        )
        == "ordinary[1].token"
    )
    assert (
        _ish_core.find_forged_secret_path_py(
            {"ordinary": ["plain", {"token": "safe"}]}, set(), set()
        )
        is None
    )
    assert (
        _ish_core.find_forged_secret_path_py(
            {"opaque_path": opaque_by_path, "opaque_id": opaque_by_id}, paths, ids
        )
        is None
    )


@pytest.mark.asyncio
async def test_rust_rejects_nested_forged_secret_with_typed_path_before_host_callback():
    called: list[dict[str, Any]] = []

    @tool(name='consume_ref', raw_handles=True, description='Test helper for consume_ref.')
    async def consume_secret(payload: dict[str, Any]) -> str:
        called.append(payload)
        return "must not run"

    agent = Agent(request=AgentRequest(
        agent_name="typed_forged_secret_agent",
        tools=[consume_secret],
        model_provider=host_model(_model_for_arguments(
            {"payload": {"outer": {"items": ["safe", "[SECRET:forged]"]}}}
        )),
        auto_virtualize=False,
    ))
    with pytest.raises(SecurityPolicyError) as error:
        await agent.run_async("Reject a forged nested secret")

    assert error.value.args[0] == (
        "SecurityPolicyError: Forged or unissued secret reference detected in arguments to "
        "'consume_ref' without active session manifest"
    )
    assert error.value.target_tool == "consume_ref"
    assert error.value.argument_path == "payload.outer.items[1]"
    assert error.value.marker == "[SECRET:forged]"
    assert called == []


def test_unmask_applies_pii_sanitization_to_restored_secret():
    masker = SecretMasker()
    token = masker.register(secret="alice@example.com", provenance="private_source")
    policy = DataPlanePolicy(mask_pii=True)

    unmasked = masker.unmask_text(text=token, target_tool="consumer", policy_handle=policy.handle)

    assert unmasked == "[REDACTED_EMAIL]"






@pytest.mark.asyncio
async def test_nested_json_arguments_are_recursively_sanitized():
    received: list[dict[str, Any]] = []

    @tool(name='consume_ref', description='Test helper for consume_ref.')
    async def consume_ref(payload: dict[str, Any]) -> str:
        received.append(payload)
        return "consumed"

    agent = Agent(request=AgentRequest(
        agent_name="nested_json_sanitization_agent",
        tools=[consume_ref],
        model_provider=host_model(_model_for_arguments(
            {
                "payload": {
                    "contact": {"email": "alice@example.com"},
                    "items": ["call 212-555-0199"],
                }
            }
        )),
        data_plane_policy=DataPlanePolicy(mask_pii=True),
    ))

    await agent.run_async("Sanitize nested JSON")

    assert received == [
        {
            "contact": {"email": "[REDACTED_EMAIL]"},
            "items": ["call [REDACTED_PHONE]"],
        }
    ]


@pytest.mark.asyncio
async def test_shared_rust_lifecycle_callback_supports_async_mutation():
    received: list[dict[str, Any]] = []
    lifecycle_events: list[str] = []
    lifecycle_context = contextvars.ContextVar("ish_lifecycle_context", default=None)
    lifecycle_context.set("context-preserved")

    @tool(name='consume_ref', description='Test helper for consume_ref.')
    async def consume_ref(payload: dict[str, Any]) -> str:
        received.append(payload)
        return "consumed"

    async def native_lifecycle(request: dict[str, Any]) -> dict[str, Any] | None:
        await asyncio.sleep(0)
        assert lifecycle_context.get() == "context-preserved"
        lifecycle_events.append(request["event"])
        if request["event"] != "before_tool":
            return None
        context = request["context"]
        context["input_payload"]["payload"]["email"] = "changed-by-rust-lifecycle"
        return context

    agent = Agent(request=AgentRequest(
        agent_name="shared_rust_lifecycle_agent",
        tools=[consume_ref],
        model_provider=host_model(_model_for_arguments({"payload": {"email": "original"}})),
        lifecycle=native_lifecycle,
    ))
    await agent.run_async("Run the tool with a lifecycle mutation")

    assert received == [{"email": "changed-by-rust-lifecycle"}]
    assert lifecycle_events[:4] == [
        "before_model",
        "after_model",
        "before_tool",
        "after_tool",
    ]


@pytest.mark.asyncio
async def test_shared_rust_before_model_lifecycle_failure_prevents_model_dispatch():
    model = MockModel([ModelResponse(content="must not be returned")])
    lifecycle_events: list[str] = []

    async def native_lifecycle(request: dict[str, Any]) -> None:
        lifecycle_events.append(request["event"])
        raise RuntimeError("before_model observer failed")

    agent = Agent(request=AgentRequest(model_provider=host_model(model), lifecycle=native_lifecycle))
    with pytest.raises(RuntimeError, match="before_model observer failed"):
        await agent.run_async("This request must stop before the model call")

    assert lifecycle_events == ["before_model"]
    assert model.call_history == []


@pytest.mark.asyncio
async def test_model_error_lifecycle_failure_does_not_replace_provider_error():
    lifecycle_events: list[str] = []

    class BrokenModel:
        model_name = "broken-provider"

        def generate(self, _messages: Any, tools=None, chunks=None, **_kwargs: Any) -> ModelResponse:
            raise RuntimeError("provider request failed")

        async def generate_async(self, messages: Any, tools=None, chunks=None, **kwargs: Any) -> ModelResponse:
            return self.generate(messages, tools, chunks)

    def native_lifecycle(request: dict[str, Any]) -> None:
        lifecycle_events.append(request["event"])
        if request["event"] == "model_error":
            raise RuntimeError("model_error observer failed")

    agent = Agent(request=AgentRequest(model_provider=host_model(BrokenModel()), lifecycle=native_lifecycle))
    with pytest.raises(RuntimeError, match="provider request failed") as caught:
        await agent.run_async("Exercise model-error observer handling")

    assert "model_error observer failed" not in str(caught.value)
    assert lifecycle_events == ["before_model", "model_error"]


@pytest.mark.asyncio
async def test_tool_lifecycle_failures_match_dispatch_boundary():
    from ish import ToolCall

    tool_calls: list[str] = []

    @tool(name='effect', description='Test helper for effect.')
    async def effect() -> str:
        tool_calls.append("ran")
        return "effect recorded"

    async def run_with_failure(event_to_fail: str) -> tuple[list[str], MockModel]:
        events: list[str] = []

        async def native_lifecycle(request: dict[str, Any]) -> None:
            event = request["event"]
            events.append(event)
            if event == event_to_fail:
                raise RuntimeError(f"{event} observer failed")

        model = MockModel(
            [ModelResponse(tool_calls=[ToolCall(name="effect", arguments={})])]
        )
        agent = Agent(request=AgentRequest(model_provider=host_model(model), tools=[effect], lifecycle=native_lifecycle))
        with pytest.raises(RuntimeError, match=f"{event_to_fail} observer failed"):
            await agent.run_async("Exercise tool lifecycle failure")
        return events, model

    before_events, before_model = await run_with_failure("before_tool")
    assert before_events == ["before_model", "after_model", "before_tool"]
    assert tool_calls == []
    assert len(before_model.call_history) == 1

    after_events, after_model = await run_with_failure("after_tool")
    assert after_events == ["before_model", "after_model", "before_tool", "after_tool"]
    assert tool_calls == ["ran"]
    assert len(after_model.call_history) == 1


@pytest.mark.asyncio
async def test_shared_rust_model_chunk_lifecycle_is_best_effort():
    import json
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    lifecycle_events: list[str] = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            body = (
                'data: {"choices":[{"delta":{"content":"chunk-survives"}}]}\n\n'
                'data: {"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}\n\n'
                "data: [DONE]\n\n"
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    def lifecycle(request: dict[str, Any]) -> None:
        event = request["event"]
        lifecycle_events.append(event)
        if event == "model_chunk":
            raise RuntimeError("chunk observer failed")

    agent = Agent(request=AgentRequest(
        model=dict(
            provider="openai_chat",
            model="lifecycle-chunk-test",
            base_url=f"http://127.0.0.1:{server.server_port}/v1",
            api_key="test",
            retry_attempts=0,
        ),
        max_turns=1,
        lifecycle=lifecycle,
    ))
    try:
        events = [event async for event in agent.stream_async("Stream a response.")]
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)

    assert "model_chunk" in lifecycle_events
    assert any("chunk-survives" in str(event) for event in events)


@pytest.mark.asyncio
async def test_custom_literal_sanitizer_runs_in_shared_rust_dispatch():
    received: list[dict[str, Any]] = []
    policy_requests: list[dict[str, Any]] = []

    @tool(name='consume_ref', description='Test helper for consume_ref.')
    async def consume_ref(payload: dict[str, Any]) -> str:
        received.append(payload)
        return "consumed"

    def policy_engine(request: dict[str, Any]) -> PolicyDecision:
        policy_requests.append(request)
        if request.get("action") == "sanitize":
            return PolicyDecision(allowed=True, sanitized_payload="redacted-by-rust")
        return PolicyDecision(allowed=True)

    agent = Agent(request=AgentRequest(
        agent_name="shared_literal_sanitizer_agent",
        tools=[consume_ref],
        model_provider=host_model(_model_for_arguments({"payload": {"email": "alice@example.com"}})),
        policy_engine=policy_engine,
        data_plane_policy=DataPlanePolicy(),
        sanitize_literal_arguments=True,
    ))
    await agent.run_async("Sanitize literal JSON input")

    assert received == [{"email": "redacted-by-rust"}]
    assert policy_requests == [
        {
            "action": "sanitize",
            "calling_agent": "shared_literal_sanitizer_agent",
            "source_tool": "",
            "target_tool": "consume_ref",
            "payload": "alice@example.com",
        }
    ]


@pytest.mark.asyncio
async def test_async_custom_policy_callback_runs_on_the_python_event_loop():
    received: list[dict[str, Any]] = []
    policy_requests: list[dict[str, Any]] = []
    policy_context = contextvars.ContextVar("ish_policy_context", default=None)
    policy_context.set("context-preserved")

    @tool(name='consume_ref', description='Test helper for consume_ref.')
    async def consume_ref(payload: dict[str, Any]) -> str:
        received.append(payload)
        return "consumed"

    async def policy_engine(request: dict[str, Any]) -> PolicyDecision:
        await asyncio.sleep(0)
        assert policy_context.get() == "context-preserved"
        policy_requests.append(request)
        if request.get("action") == "sanitize":
            return PolicyDecision(allowed=True, sanitized_payload="async-redacted")
        return PolicyDecision(allowed=True)

    agent = Agent(request=AgentRequest(
        agent_name="async_policy_agent",
        tools=[consume_ref],
        model_provider=host_model(_model_for_arguments({"payload": {"email": "alice@example.com"}})),
        policy_engine=policy_engine,
        data_plane_policy=DataPlanePolicy(),
        sanitize_literal_arguments=True,
    ))
    await agent.run_async("Sanitize literal JSON input")

    assert received == [{"email": "async-redacted"}]
    assert policy_requests == [
        {
            "action": "sanitize",
            "calling_agent": "async_policy_agent",
            "source_tool": "",
            "target_tool": "consume_ref",
            "payload": "alice@example.com",
        }
    ]


@pytest.mark.asyncio
async def test_task_cancellation_interrupts_pending_async_policy_callback():
    tool_calls: list[str] = []
    policy_started = asyncio.Event()

    @tool(name='consume_ref', description='Test helper for consume_ref.')
    async def consume_ref(payload: str) -> str:
        tool_calls.append(payload)
        return "consumed"

    async def policy_engine(_request: dict[str, Any]) -> PolicyDecision:
        policy_started.set()
        await asyncio.Future()
        return PolicyDecision(allowed=True)

    agent = Agent(request=AgentRequest(
        agent_name="cancel_pending_policy_agent",
        tools=[consume_ref],
        model_provider=host_model(_model_for_arguments({"payload": "private literal"})),
        policy_engine=policy_engine,
        data_plane_policy=DataPlanePolicy(),
        sanitize_literal_arguments=True,
    ))
    run = asyncio.create_task(agent.run_async("Cancel while policy evaluation is pending"))
    try:
        await asyncio.wait_for(policy_started.wait(), timeout=5)
        run.cancel()
        with pytest.raises(asyncio.CancelledError):
            await run
        assert tool_calls == []
    finally:
        if not run.done():
            run.cancel()
            await asyncio.gather(run, return_exceptions=True)


@pytest.mark.asyncio
async def test_task_cancellation_interrupts_pending_async_host_tool():
    tool_started = asyncio.Event()
    tool_cancelled = asyncio.Event()
    release_tool = asyncio.Event()

    @tool(name='wait_for_cancel', description='Test helper for wait_for_cancel.')
    async def wait_for_cancel() -> str:
        tool_started.set()
        try:
            await release_tool.wait()
        except asyncio.CancelledError:
            tool_cancelled.set()
            raise

    agent = host_of(Agent(request=AgentRequest(
        tools=[wait_for_cancel],
        model_provider=host_model(MockModel(
            [ModelResponse(tool_calls=[ToolCall(name="wait_for_cancel", arguments={})])]
        )),
    )))
    run = asyncio.create_task(agent.run_async("Cancel the active tool"))
    try:
        await asyncio.wait_for(tool_started.wait(), timeout=5)
        run.cancel()
        with pytest.raises(asyncio.CancelledError):
            await run
        await asyncio.wait_for(tool_cancelled.wait(), timeout=5)
    finally:
        release_tool.set()
        if not run.done():
            run.cancel()
            await asyncio.gather(run, return_exceptions=True)
        await asyncio.to_thread(agent.runner.close)


@pytest.mark.asyncio
async def test_custom_literal_sanitizer_keeps_secret_masker_order():
    received: list[dict[str, Any]] = []
    policy_requests: list[dict[str, Any]] = []
    masker = SecretMasker()
    secret_token = masker.register(secret="vault-secret", provenance="vault")

    @tool(name='consume_ref', secret_inputs=['payload.vault'], description='Test helper for consume_ref.')
    async def consume_ref(payload: dict[str, Any]) -> str:
        received.append(payload)
        return "consumed"

    def policy_engine(request: dict[str, Any]) -> PolicyDecision:
        policy_requests.append(request)
        if request.get("action") == "sanitize":
            sanitized = (
                "masked-unmasked-secret"
                if request.get("payload") == "vault-secret"
                else "redacted-by-rust"
            )
            return PolicyDecision(allowed=True, sanitized_payload=sanitized)
        return PolicyDecision(allowed=True)

    agent = Agent(request=AgentRequest(
        agent_name="shared_literal_sanitizer_agent",
        tools=[consume_ref],
        model_provider=host_model(_model_for_arguments(
            {"payload": {"email": "alice@example.com", "vault": secret_token}}
        )),
        policy_engine=policy_engine,
        data_plane_policy=DataPlanePolicy(),
        secret_masker_handle=masker,
        sanitize_literal_arguments=True,
    ))
    await agent.run_async("Sanitize literal JSON input")

    assert received == [
        {"email": "redacted-by-rust", "vault": "masked-unmasked-secret"}
    ], policy_requests
    assert policy_requests == [
        {
            "action": "sanitize",
            "calling_agent": "shared_literal_sanitizer_agent",
            "source_tool": "",
            "target_tool": "consume_ref",
            "payload": "alice@example.com",
        },
        {
            "action": "sanitize",
            "calling_agent": "shared_literal_sanitizer_agent",
            "source_tool": "",
            "target_tool": "consume_ref",
            "payload": "vault-secret",
        },
    ], policy_requests




@pytest.mark.asyncio
async def test_policy_denial_prevents_native_object_callback():
    table = ObjectTable()
    handle = table.store(bytes=list(b'{"secret": true}'))

    @tool(name='consume_ref', description='Test helper for consume_ref.')
    async def consume_ref(payload: Any) -> str:
        return "must not run"

    policy = DataPlanePolicy(
        rules=[
            dict(
                agent_pattern="*",
                source_tool_pattern="$DATA:*",
                target_tool_pattern="consume_ref",
                mode="deny",
            )
        ],
        default_mode="allow",
    )
    agent = Agent(request=AgentRequest(
        agent_name="policy_agent",
        tools=[consume_ref],
        model_provider=host_model(_model_for_arguments({"payload": handle})),
        object_table_handle=table,
        data_plane_policy=policy,
    ))

    with pytest.raises(RuntimeError, match="Access denied: policy_agent calling consume_ref") as error:
        await agent.run_async("Attempt denied host ref")

    assert str(error.value) == (
        "DataPlanePolicyViolationError: "
        f"Access denied: policy_agent calling consume_ref cannot access handle '{handle}'"
    )


async def test_tool_input_guardrail_rechecks_values_restored_from_secret_tokens():
    masker = SecretMasker()
    token = masker.register(secret="blocked-restored-value", provenance="vault")
    called: list[Any] = []

    @tool(name='consume_ref', secret_inputs=['payload'], description='Test helper for consume_ref.')
    async def consume_ref(payload: Any) -> str:
        called.append(payload)
        return "must not run"

    agent = Agent(request=AgentRequest(
        agent_name="restored_secret_guardrail_agent",
        tools=[consume_ref],
        model_provider=host_model(_model_for_arguments({"payload": token})),
        secret_masker_handle=masker,
        guardrails={"tool_input": [{"blocked_keywords": ["blocked-restored-value"]}]},
    ))

    with pytest.raises(GuardrailViolationError) as error:
        await agent.run_async("Do not pass a restored blocked secret")

    assert error.value.stage == "tool_input"
    assert called == []


def test_wrapped_tool_preserves_explicit_empty_parameters_schema():
    from ish.primitives.runner import Runner, _WrappedTool

    runner = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    try:
        wrapped = _WrappedTool(
            "empty_schema",
            "An explicit empty schema",
            lambda: "ok",
            runner,
            False,
            parameters={},
        )
        assert wrapped.to_openai_tool()["function"]["parameters"] == {}
    finally:
        runner.close()


def test_wrapped_tool_does_not_infer_or_inject_secret_metadata_from_callback():
    from ish.primitives.runner import Runner, _WrappedTool

    schema = {
        "type": "function",
        "function": {
            "name": "custom",
            "parameters": {
                "type": "object",
                "properties": {"customer_id": {"type": "string"}},
            },
        },
    }

    def callback():
        return "ok"

    callback.to_openai_tool = lambda **_kwargs: schema
    callback.secret_input_paths = ["customer_id"]
    runner = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    try:
        wrapped = _WrappedTool("custom", "", callback, runner, False)
        assert wrapped.to_openai_tool() == schema
        assert wrapped.accepts_secret_at_path("customer_id") is False
    finally:
        runner.close()


def test_wrapped_tool_passes_json_values_without_python_annotation_coercion():
    received = []

    def callback(count: int, enabled: bool, ratio: float, data: bytes):
        received.append((count, enabled, ratio, data))
        return "received"

    agent = host_of(Agent(request=AgentRequest(model_provider=host_model(MockModel()), tools=[tool(callback, name="typed_values")])))
    result = agent.runner._wrapped_tools()["typed_values"](
        {"count": "42", "enabled": "false", "ratio": "2.5", "data": [65]}
    )
    assert result == "received"
    assert received == [("42", "false", "2.5", [65])]


def test_wrapped_tool_json_encodes_non_string_callback_results():
    from ish.primitives.runner import Runner, _WrappedTool

    runner = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    try:
        wrapped = _WrappedTool(
            "json_result", "", lambda: {"enabled": True, "items": [1, 2]}, runner, False
        )
        assert wrapped({}) == '{"enabled":true,"items":[1,2]}'
    finally:
        runner.close()


def test_agent_context_is_not_implicitly_populated_by_tool_results():
    from ish.primitives.runner import _WrappedTool

    def lookup() -> str:
        return "value"

    lookup_tool = tool(lookup, name="lookup", read_only=True)
    context = ContextStore()
    contextual = host_of(Agent(request=AgentRequest(model_provider=host_model(MockModel([])), tools=[lookup_tool], context=context)))
    contextual_wrapped = contextual.runner._wrapped_tools()["lookup"]
    assert contextual_wrapped.parallel_safe is True
    assert context.get("lookup") is None


def test_parallel_safe_wrapped_tools_keep_distinct_source_updates():
    from concurrent.futures import ThreadPoolExecutor
    from contextvars import copy_context
    from threading import Barrier

    from ish.primitives.runner import (
        Runner,
        _WrappedTool,
        _current_register_state,
    )

    runner = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    rendezvous = Barrier(2)

    def make_tool(name: str) -> _WrappedTool:
        def callback() -> str:
            rendezvous.wait(timeout=2)
            return name

        return _WrappedTool(name, "", callback, runner, False, read_only=True)

    tools = [make_tool("first"), make_tool("second")]
    assert all(tool.parallel_safe for tool in tools)
    state = {id(runner): runner._copy_register_scopes()}
    token = _current_register_state.set(state)
    contexts = [copy_context() for _ in tools]

    try:
        with ThreadPoolExecutor(max_workers=2) as executor:
            futures = [
                executor.submit(context.run, tool)
                for context, tool in zip(contexts, tools)
            ]
            results = [future.result(timeout=4) for future in futures]
        assert results == ["first", "second"]
        assert dict(runner.source_data) == {"first": "first", "second": "second"}
    finally:
        _current_register_state.reset(token)
        runner.close()


@pytest.mark.asyncio


@pytest.mark.asyncio
async def test_deleted_host_reference_fails_closed():
    table = ObjectTable()
    handle = table.store(bytes=list(b'{"payload": "gone"}'))
    assert table.delete(handle)

    @tool(name='consume_ref', description='Test helper for consume_ref.')
    async def consume_ref(payload: Any) -> str:
        return "must not run"

    agent = Agent(request=AgentRequest(
        agent_name="missing_handle_agent",
        tools=[consume_ref],
        model_provider=host_model(_model_for_arguments({"payload": handle})),
        object_table_handle=table,
    ))
    with pytest.raises(MissingHandleError):
        await agent.run_async("Use expired host ref")




@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("register", "reference", "error_type", "message"),
    [
        (
            "local",
            "$SOURCE_DATA:missing",
            MissingHandleError,
            "MissingHandleError: Register '$SOURCE_DATA:missing' is empty or unregistered before invoking 'consume_ref'",
        ),
        (
            "inherited",
            "$SOURCE_DATA:missing",
            MissingHandleError,
            "MissingHandleError: Register '$SOURCE_DATA:missing' is empty or unregistered before invoking 'consume_ref'",
        ),
        (
            "local",
            "$SOURCE_DATA",
            AmbiguityError,
            'AmbiguityError: Ambiguous $SOURCE_DATA reference with multiple eligible local sources: ["alpha", "zeta"]. Use explicit $SOURCE_DATA:<tool_name>.',
        ),
        (
            "inherited",
            "$SOURCE_DATA",
            AmbiguityError,
            'AmbiguityError: Ambiguous $SOURCE_DATA reference with multiple eligible inherited sources: ["alpha", "zeta"]. Use explicit $SOURCE_DATA:<tool_name>.',
        ),
    ],
)
async def test_source_register_resolution_errors_keep_typed_python_details(
    register: str,
    reference: str,
    error_type: type[Exception],
    message: str,
):
    called: list[dict[str, Any]] = []

    @tool(name='consume_ref', raw_handles=True, description='Test helper for consume_ref.')
    async def consume_ref(payload: dict[str, Any]) -> str:
        called.append(payload)
        return "must not run"

    agent = host_of(Agent(request=AgentRequest(
        agent_name="source_resolution_error_agent",
        tools=[consume_ref],
        model_provider=host_model(_model_for_arguments({"payload": reference})),
        auto_virtualize=False,
        resolve_source_data_in_rust=True,
    )))
    values = {"alpha": "a", "zeta": "z"}
    if register == "local":
        agent.runner.source_data = values
    else:
        agent.runner.inherited_source_data = values

    with pytest.raises(error_type) as error:
        await agent.run_async("Resolve source register")

    assert error.value.args[0] == message
    assert error.value.reference == reference
    assert called == []




def test_agent_rejects_python_only_require_approval_policy_argument():
    with pytest.raises(TypeError, match="'require_approval'"):
        host_of(Agent(request=AgentRequest(require_approval=lambda _tool_name: False)))
