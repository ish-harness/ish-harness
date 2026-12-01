"""Regression tests for the Python host-object handle boundary."""

import asyncio
import contextvars
import gc
import weakref
from typing import Any

import pytest

from ish import _ish_core
from ish import (
    Agent,
    ApprovalRequired,
    ChatMessage,
    Context,
    DataPlanePolicy,
    DataPlanePolicyViolationError,
    EntityType,
    GuardrailViolationError,
    HostModelProvider,
    HostModelRequest,
    InterceptorRegistry,
    MockModel,
    ModelResponse,
    OpenAICompatibleModel,
    ObjectTable,
    PolicyDecision,
    RegisterAccessRule,
    SecretMasker,
    ToolCall,
    tool,
)
from ish.primitives.permissions import (
    AmbiguityError,
    MissingHandleError,
    SecurityPolicyError,
)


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
    from ish.primitives import permissions

    requests = []

    class CapturingNativeSecretMasker:
        def __init__(self, known_secrets, **kwargs):
            requests.append((known_secrets, kwargs))

    monkeypatch.setattr(
        permissions._ish_core,
        "NativeSecretMasker",
        CapturingNativeSecretMasker,
    )

    SecretMasker(["known-secret-default"])
    SecretMasker(["known-secret-override"], default_ttl_secs=75.0)

    assert requests[0][1] == {"session_id": None, "tenant_id": None}
    assert requests[1][1] == {
        "session_id": None,
        "tenant_id": None,
        "default_ttl_secs": 75.0,
    }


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

    @tool(name="lookup", description="Look up a parity fixture.")
    async def lookup(key: str) -> str:
        return f"value:{key}"

    schema = {
        "type": "object",
        "properties": {"answer": {"type": "string"}},
        "required": ["answer"],
    }
    interceptors = InterceptorRegistry()

    def rewrite_model_messages(context):
        context.input_payload["messages"][-1] = ChatMessage(
            role="user", content="Rewritten by the shared lifecycle hook."
        )

    interceptors.before()(rewrite_model_messages)
    agent = Agent(
        model=HostModelProvider(
            generate,
            options={"temperature": 0.25, "name": "host-fixture"},
        ),
        tools=[lookup],
        interceptors=interceptors,
        structured_output_schema=schema,
    )
    try:
        result = await agent.run("Use lookup and return a JSON answer.")
        assert result.content == '{"answer":"host provider worked"}'
        assert result.tool_calls_count == 1
        assert len(requests) == 2
        assert (
            requests[0].messages[-1].content
            == "Rewritten by the shared lifecycle hook."
        )
        assert any(
            tool_schema.get("function", {}).get("name") == "lookup"
            for tool_schema in requests[0].tools
        )
        assert all(request.output_schema == schema for request in requests)
        assert all(
            request.options == {"temperature": 0.25, "name": "host-fixture"}
            for request in requests
        )
    finally:
        agent.runner.close()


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

    agent = Agent(
        model=HostModelProvider(generate, options={"temperature": 0.2}),
    )
    try:
        events = [event async for event in agent.stream("Stream this response.")]
        assert any(
            event.event_type == "token" and event.data == "host stream response"
            for event in events
        ), events
        assert events[-1].event_type == "done"
        assert requests[0].messages[-1].content == "Stream this response."
        assert requests[0].options == {"temperature": 0.2}
    finally:
        agent.runner.close()


@pytest.mark.asyncio
async def test_host_model_provider_preserves_callback_exception_type():
    async def generate(_request: HostModelRequest) -> ModelResponse:
        raise LookupError("host model fixture failed")

    agent = Agent(model=HostModelProvider(generate))
    try:
        with pytest.raises(LookupError, match="host model fixture failed"):
            await agent.run("This request should fail in the provider.")
    finally:
        agent.runner.close()


def test_data_plane_policy_default_is_rust_owned_and_overridable():
    assert DataPlanePolicy().default_mode is None
    assert (
        DataPlanePolicy()
        .to_native()
        .check_access_with_target("agent", "target", "source")
    )
    assert (
        DataPlanePolicy(default_mode="allow")
        .to_native()
        .check_access_with_target("agent", "target", "source")
    )
    assert (
        not DataPlanePolicy(default_mode="deny")
        .to_native()
        .check_access_with_target("agent", "target", "source")
    )


def test_native_nested_sanitizer_preserves_opaque_paths_and_object_ids():
    opaque_by_path = object()
    opaque_by_id = {"email": "must stay untouched@example.com"}
    policy = DataPlanePolicy(mask_pii=True).to_native()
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

    @tool(name="consume_ref", raw_handles=True)
    async def consume_secret(payload: dict[str, Any]) -> str:
        called.append(payload)
        return "must not run"

    agent = Agent(
        name="typed_forged_secret_agent",
        tools=[consume_secret],
        model=_model_for_arguments(
            {"payload": {"outer": {"items": ["safe", "[SECRET:forged]"]}}}
        ),
        auto_virtualize=False,
    )
    try:
        with pytest.raises(SecurityPolicyError) as error:
            await agent.run("Reject a forged nested secret")
    finally:
        agent.runner.close()

    assert error.value.args[0] == (
        "Forged or unissued secret reference detected in arguments to "
        "'consume_ref' without active session manifest"
    )
    assert error.value.target_tool == "consume_ref"
    assert error.value.argument_path == "payload.outer.items[1]"
    assert error.value.marker == "[SECRET:forged]"
    assert called == []


def test_unmask_applies_pii_sanitization_to_restored_secret():
    masker = SecretMasker()
    token = masker.register("alice@example.com", provenance="private_source")
    policy = DataPlanePolicy(mask_pii=True)

    unmasked = masker.unmask(token, target_tool="consumer", policy=policy)

    assert unmasked == "[REDACTED_EMAIL]"


def test_unmask_runs_custom_sanitizer_when_only_pii_masking_is_enabled():
    sanitize_requests: list[dict[str, Any]] = []

    def policy_engine(request: dict[str, Any]) -> Any:
        if request.get("action") == "sanitize":
            sanitize_requests.append(request)
            return PolicyDecision(
                allowed=True,
                sanitized_payload="[CUSTOM_REDACTION]",
            )
        return True

    masker = SecretMasker()
    token = masker.register("alice@example.com", provenance="private_source")
    policy = DataPlanePolicy(mask_pii=True, policy_engine=policy_engine)

    unmasked = masker.unmask(token, target_tool="consumer", policy=policy)

    assert unmasked == "[CUSTOM_REDACTION]"
    assert len(sanitize_requests) == 1


@pytest.mark.asyncio
async def test_nested_host_references_preserve_exact_object_identity():
    table = ObjectTable()
    first = {"value": 1}
    second = object()
    first_handle = table.store(first)
    second_handle = table.store(second)
    received: list[Any] = []

    @tool(name="consume_ref")
    async def consume_ref(payload: Any) -> str:
        received.extend([payload["items"][0], payload["items"][1]["nested"]])
        return "consumed"

    agent = Agent(
        name="nested_handle_agent",
        tools=[consume_ref],
        model=_model_for_arguments(
            {"payload": {"items": [first_handle, {"nested": second_handle}]}}
        ),
        object_table=table,
    )

    try:
        result = await agent.run("Resolve nested host refs")
    finally:
        agent.runner.close()

    assert result.content == "Done."
    assert received[0] is first
    assert received[1] is second


@pytest.mark.asyncio
async def test_before_hook_observes_normalized_ref_and_typed_arguments():
    table = ObjectTable()
    host_value = object()
    ref = table.store(host_value)
    observed: list[tuple[Any, Any]] = []
    received: list[tuple[int, Any]] = []
    interceptors = InterceptorRegistry()

    @interceptors.before()
    async def inspect_normalized(ctx: Any) -> None:
        if ctx.entity_type == EntityType.TOOL:
            observed.append((ctx.input_payload["payload"], ctx.input_payload["count"]))

    @tool(name="consume_ref")
    async def consume_ref(count: int, payload: Any) -> str:
        received.append((count, payload))
        return "ok"

    agent = Agent(
        name="normalized_invocation_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"count": "7", "payload": ref}),
        object_table=table,
        interceptors=interceptors,
    )

    try:
        result = await agent.run("Normalize host arguments")
    finally:
        agent.runner.close()

    assert result.content == "Done."
    assert observed == [(host_value, 7)]
    assert received == [(7, host_value)]


@pytest.mark.asyncio
async def test_nested_json_arguments_are_recursively_sanitized():
    received: list[dict[str, Any]] = []

    @tool(name="consume_ref")
    async def consume_ref(payload: dict[str, Any]) -> str:
        received.append(payload)
        return "consumed"

    agent = Agent(
        name="nested_json_sanitization_agent",
        tools=[consume_ref],
        model=_model_for_arguments(
            {
                "payload": {
                    "contact": {"email": "alice@example.com"},
                    "items": ["call 212-555-0199"],
                }
            }
        ),
        data_plane_policy=DataPlanePolicy(mask_pii=True),
    )

    try:
        await agent.run("Sanitize nested JSON")
    finally:
        agent.runner.close()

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

    @tool(name="consume_ref")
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

    agent = Agent(
        name="shared_rust_lifecycle_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": {"email": "original"}}),
        native_lifecycle=native_lifecycle,
    )
    try:
        await agent.run("Run the tool with a lifecycle mutation")
    finally:
        agent.runner.close()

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

    agent = Agent(model=model, native_lifecycle=native_lifecycle)
    try:
        with pytest.raises(RuntimeError, match="before_model observer failed"):
            await agent.run("This request must stop before the model call")
    finally:
        agent.runner.close()

    assert lifecycle_events == ["before_model"]
    assert model.call_history == []


@pytest.mark.asyncio
async def test_model_error_lifecycle_failure_does_not_replace_provider_error():
    lifecycle_events: list[str] = []

    class BrokenModel:
        model_name = "broken-provider"

        def _generate_sync(self, _messages: Any, **_kwargs: Any) -> ModelResponse:
            raise RuntimeError("provider request failed")

        async def generate(self, messages: Any, **kwargs: Any) -> ModelResponse:
            return self._generate_sync(messages, **kwargs)

    def native_lifecycle(request: dict[str, Any]) -> None:
        lifecycle_events.append(request["event"])
        if request["event"] == "model_error":
            raise RuntimeError("model_error observer failed")

    agent = Agent(model=BrokenModel(), native_lifecycle=native_lifecycle)
    try:
        with pytest.raises(RuntimeError, match="provider request failed") as caught:
            await agent.run("Exercise model-error observer handling")
    finally:
        agent.runner.close()

    assert "model_error observer failed" not in str(caught.value)
    assert lifecycle_events == ["before_model", "model_error"]


@pytest.mark.asyncio
async def test_tool_lifecycle_failures_match_dispatch_boundary():
    from ish import ToolCall

    tool_calls: list[str] = []

    @tool(name="effect")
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
        agent = Agent(model=model, tools=[effect], native_lifecycle=native_lifecycle)
        try:
            with pytest.raises(RuntimeError, match=f"{event_to_fail} observer failed"):
                await agent.run("Exercise tool lifecycle failure")
        finally:
            agent.runner.close()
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

    agent = Agent(
        model=OpenAICompatibleModel(
            model="lifecycle-chunk-test",
            base_url=f"http://127.0.0.1:{server.server_port}/v1",
            api_key="test",
            retry_attempts=0,
        ),
        max_turns=1,
        native_lifecycle=lifecycle,
    )
    try:
        events = [event async for event in agent.stream("Stream a response.")]
    finally:
        agent.runner.close()
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)

    assert "model_chunk" in lifecycle_events
    assert any("chunk-survives" in str(event) for event in events)


@pytest.mark.asyncio
async def test_custom_literal_sanitizer_runs_in_shared_rust_dispatch():
    received: list[dict[str, Any]] = []
    policy_requests: list[dict[str, Any]] = []

    @tool(name="consume_ref")
    async def consume_ref(payload: dict[str, Any]) -> str:
        received.append(payload)
        return "consumed"

    def policy_engine(request: dict[str, Any]) -> PolicyDecision:
        policy_requests.append(request)
        if request.get("action") == "sanitize":
            return PolicyDecision(allowed=True, sanitized_payload="redacted-by-rust")
        return PolicyDecision(allowed=True)

    agent = Agent(
        name="shared_literal_sanitizer_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": {"email": "alice@example.com"}}),
        data_plane_policy=DataPlanePolicy(policy_engine=policy_engine),
        sanitize_literal_arguments=True,
    )
    try:
        await agent.run("Sanitize literal JSON input")
    finally:
        agent.runner.close()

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

    @tool(name="consume_ref")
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

    agent = Agent(
        name="async_policy_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": {"email": "alice@example.com"}}),
        data_plane_policy=DataPlanePolicy(policy_engine=policy_engine),
        sanitize_literal_arguments=True,
    )
    try:
        await agent.run("Sanitize literal JSON input")
    finally:
        agent.runner.close()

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

    @tool(name="consume_ref")
    async def consume_ref(payload: str) -> str:
        tool_calls.append(payload)
        return "consumed"

    async def policy_engine(_request: dict[str, Any]) -> PolicyDecision:
        policy_started.set()
        await asyncio.Future()
        return PolicyDecision(allowed=True)

    agent = Agent(
        name="cancel_pending_policy_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": "private literal"}),
        data_plane_policy=DataPlanePolicy(policy_engine=policy_engine),
        sanitize_literal_arguments=True,
    )
    run = asyncio.create_task(agent.run("Cancel while policy evaluation is pending"))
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
        agent.runner.close()


@pytest.mark.asyncio
async def test_task_cancellation_interrupts_pending_async_host_tool():
    tool_started = asyncio.Event()
    tool_cancelled = asyncio.Event()
    release_tool = asyncio.Event()

    @tool(name="wait_for_cancel")
    async def wait_for_cancel() -> str:
        tool_started.set()
        try:
            await release_tool.wait()
        except asyncio.CancelledError:
            tool_cancelled.set()
            raise

    agent = Agent(
        tools=[wait_for_cancel],
        model=MockModel(
            [ModelResponse(tool_calls=[ToolCall(name="wait_for_cancel", arguments={})])]
        ),
    )
    run = asyncio.create_task(agent.run("Cancel the active tool"))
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
    secret_token = masker.register("vault-secret", provenance="vault")

    @tool(name="consume_ref", secret_inputs=["payload.vault"])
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

    agent = Agent(
        name="shared_literal_sanitizer_agent",
        tools=[consume_ref],
        model=_model_for_arguments(
            {"payload": {"email": "alice@example.com", "vault": secret_token}}
        ),
        data_plane_policy=DataPlanePolicy(policy_engine=policy_engine),
        secret_masker=masker,
        sanitize_literal_arguments=True,
    )
    try:
        await agent.run("Sanitize literal JSON input")
    finally:
        agent.runner.close()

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
async def test_recursive_sanitization_preserves_nested_host_object_identity():
    table = ObjectTable()
    original = {"email": "alice@example.com", "nested": ["secret"]}
    handle = table.store(original)
    received: list[Any] = []

    @tool(name="consume_ref")
    async def consume_ref(payload: Any) -> str:
        received.append(payload["records"][0])
        return "consumed"

    agent = Agent(
        name="opaque_ref_sanitization_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": {"records": [handle]}}),
        object_table=table,
        data_plane_policy=DataPlanePolicy(mask_pii=True),
        secret_masker=SecretMasker(),
    )

    try:
        await agent.run("Preserve opaque host object")
    finally:
        agent.runner.close()

    assert received[0] is original
    assert original["email"] == "alice@example.com"


@pytest.mark.asyncio
async def test_policy_denial_happens_before_host_object_lookup():
    class CountingObjectTable(ObjectTable):
        def __init__(self):
            super().__init__()
            self.get_calls = 0

        def get(self, ref: str, default: Any = None) -> Any:
            self.get_calls += 1
            return super().get(ref, default)

    table = CountingObjectTable()
    handle = table.store({"secret": True})

    @tool(name="consume_ref")
    async def consume_ref(payload: Any) -> str:
        return "must not run"

    policy = DataPlanePolicy(
        rules=[
            RegisterAccessRule(
                agent_pattern="*",
                source_tool_pattern="$REF:*",
                target_tool_pattern="consume_ref",
                mode="deny",
            )
        ],
        default_mode="allow",
    )
    agent = Agent(
        name="policy_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": handle}),
        object_table=table,
        data_plane_policy=policy,
    )

    try:
        with pytest.raises(DataPlanePolicyViolationError) as error:
            await agent.run("Attempt denied host ref")
    finally:
        agent.runner.close()

    assert str(error.value) == (
        f"Access denied: policy_agent calling consume_ref cannot access handle '{handle}'"
    )
    assert error.value.agent_name == "policy_agent"
    assert error.value.source_tool == handle
    assert table.get_calls == 0


@pytest.mark.asyncio
async def test_tool_input_guardrail_checks_resolved_host_ref_without_mutating_it():
    table = ObjectTable()
    original = {"nested": ["blocked-host-value"]}
    handle = table.store(original)
    called: list[Any] = []

    @tool(name="consume_ref")
    async def consume_ref(payload: Any) -> str:
        called.append(payload)
        return "must not run"

    agent = Agent(
        name="host_ref_guardrail_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": {"host": handle}}),
        object_table=table,
        guardrails={"tool_input": [{"blocked_keywords": ["blocked-host-value"]}]},
    )

    try:
        with pytest.raises(GuardrailViolationError) as error:
            await agent.run("Inspect the host value")
    finally:
        agent.runner.close()

    assert error.value.stage == "tool_input"
    assert called == []
    assert table.get(handle) is original
    assert original == {"nested": ["blocked-host-value"]}


@pytest.mark.asyncio
async def test_core_tool_input_guardrail_blocks_before_python_hooks():
    interceptors = InterceptorRegistry()
    hook_calls: list[Any] = []
    tool_calls: list[Any] = []

    @interceptors.before()
    def before_tool(context: Any) -> None:
        if context.entity_type == EntityType.TOOL:
            hook_calls.append(context.input_payload)

    @tool(name="consume_ref")
    async def consume_ref(payload: Any) -> str:
        tool_calls.append(payload)
        return "must not run"

    agent = Agent(
        name="core_guardrail_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": "blocked-model-input"}),
        interceptors=interceptors,
        guardrails={"tool_input": [{"blocked_keywords": ["blocked-model-input"]}]},
    )

    try:
        with pytest.raises(GuardrailViolationError) as error:
            await agent.run("Do not dispatch blocked arguments")
    finally:
        agent.runner.close()

    assert error.value.stage == "tool_input"
    assert hook_calls == []
    assert tool_calls == []


@pytest.mark.asyncio
async def test_tool_input_guardrail_rechecks_values_restored_from_secret_tokens():
    masker = SecretMasker()
    token = masker.register("blocked-restored-value", provenance="vault")
    called: list[Any] = []

    @tool(name="consume_ref", secret_inputs=["payload"])
    async def consume_ref(payload: Any) -> str:
        called.append(payload)
        return "must not run"

    agent = Agent(
        name="restored_secret_guardrail_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": token}),
        secret_masker=masker,
        guardrails={"tool_input": [{"blocked_keywords": ["blocked-restored-value"]}]},
    )

    try:
        with pytest.raises(GuardrailViolationError) as error:
            await agent.run("Do not pass a restored blocked secret")
    finally:
        agent.runner.close()

    assert error.value.stage == "tool_input"
    assert called == []


@pytest.mark.asyncio
async def test_tool_input_guardrail_rechecks_payload_changed_by_before_hook():
    interceptors = InterceptorRegistry()
    called: list[Any] = []

    @interceptors.before()
    def inject_blocked_value(context: Any) -> None:
        context.input_payload["payload"] = "blocked-by-hook"

    @tool(name="consume_ref")
    async def consume_ref(payload: Any) -> str:
        called.append(payload)
        return "must not run"

    agent = Agent(
        name="hook_guardrail_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": "initially-safe"}),
        interceptors=interceptors,
        guardrails={"tool_input": [{"blocked_keywords": ["blocked-by-hook"]}]},
    )

    try:
        with pytest.raises(GuardrailViolationError) as error:
            await agent.run("Do not execute changed tool input")
    finally:
        agent.runner.close()

    assert error.value.stage == "tool_input"
    assert called == []


@pytest.mark.asyncio
async def test_tool_output_guardrail_prevents_publishing_after_hook_transform():
    from ish import Context

    context = Context()
    interceptors = InterceptorRegistry()
    published: list[tuple[str, str]] = []

    @interceptors.after()
    async def rewrite_tool_output(ctx: Any) -> None:
        if ctx.entity_type.value == "tool":
            ctx.output_payload = "blocked-after-hook"

    @tool(name="safe_tool")
    async def safe_tool() -> str:
        return "safe-before-hook"

    agent = Agent(
        name="post_transform_output_guardrail_agent",
        tools=[safe_tool],
        model=MockModel(
            [
                ModelResponse(
                    content="Calling safe tool",
                    tool_calls=[ToolCall(name="safe_tool", arguments={})],
                ),
            ]
        ),
        interceptors=interceptors,
        context=context,
        guardrails={"tool_output": [{"blocked_keywords": ["blocked-after-hook"]}]},
    )
    original_publish = agent.runner.on_source_data
    agent.runner.on_source_data = lambda name, value: (
        published.append((name, value)),
        original_publish and original_publish(name, value),
    )

    try:
        with pytest.raises(GuardrailViolationError) as error:
            await agent.run("Run the safe tool")
    finally:
        agent.runner.close()

    assert error.value.stage == "tool_output"
    assert published == []
    assert "safe_tool" not in agent.runner.source_data
    assert not context.has("safe_tool")


@pytest.mark.asyncio
async def test_tool_output_hook_keeps_source_value_separate_from_observation():
    from ish import Context

    context = Context()
    interceptors = InterceptorRegistry()

    @interceptors.after()
    async def rewrite_tool_output(ctx: Any) -> None:
        if ctx.entity_type.value == "tool":
            ctx.output_payload = "transformed-safe-output"

    @tool(name="safe_tool")
    async def safe_tool() -> str:
        return "safe-before-hook"

    agent = Agent(
        name="post_transform_source_value_agent",
        tools=[safe_tool],
        model=MockModel(
            [
                ModelResponse(
                    content="Calling safe tool",
                    tool_calls=[ToolCall(name="safe_tool", arguments={})],
                ),
                ModelResponse(content="done"),
            ]
        ),
        interceptors=interceptors,
        context=context,
    )

    try:
        result = await agent.run("Run the safe tool")
    finally:
        agent.runner.close()

    tool_result = next(message for message in result.history if message.role == "tool")
    assert tool_result.content == "transformed-safe-output"
    assert context.get("safe_tool") == "safe-before-hook"


def test_wrapped_tool_parallel_safe_requires_hooks_and_publisher_to_be_absent():
    from ish.primitives.runner import Runner, _WrappedTool

    def callback() -> str:
        return "value"

    callback.read_only = True
    runner = Runner(model=MockModel(), on_source_data=None)
    safe = _WrappedTool("safe", "", callback, runner, False, read_only=True)
    unsafe_callback = _WrappedTool(
        "unsafe", "", callback, runner, False, read_only=False
    )

    hooks = InterceptorRegistry()
    hooks.after()(lambda _context: None)
    runner_with_hooks = Runner(
        model=MockModel(), interceptors=hooks, on_source_data=None
    )
    hooked = _WrappedTool(
        "hooked", "", callback, runner_with_hooks, False, read_only=True
    )

    runner_with_publisher = Runner(
        model=MockModel(), on_source_data=lambda _name, _value: None
    )
    published = _WrappedTool(
        "published", "", callback, runner_with_publisher, False, read_only=True
    )

    try:
        assert safe.parallel_safe is True
        assert unsafe_callback.parallel_safe is False
        assert hooked.parallel_safe is False
        assert published.parallel_safe is False
    finally:
        runner.close()
        runner_with_hooks.close()
        runner_with_publisher.close()


def test_agent_only_publishes_source_data_when_context_exists():
    from ish.primitives.runner import _WrappedTool

    def lookup() -> str:
        return "value"

    lookup_tool = tool(lookup, name="lookup", read_only=True)
    isolated = Agent(model=MockModel([]), tools=[lookup_tool])
    assert isolated.runner.on_source_data is None
    isolated_wrapped = isolated.runner._wrapped_tools()["lookup"]
    assert isinstance(isolated_wrapped, _WrappedTool)
    assert isolated_wrapped.parallel_safe is True

    context = Context()
    contextual = Agent(model=MockModel([]), tools=[lookup_tool], context=context)
    assert callable(contextual.runner.on_source_data)
    contextual.runner.on_source_data("lookup", "value")
    assert context.get("lookup") == "value"
    contextual_wrapped = contextual.runner._wrapped_tools()["lookup"]
    assert contextual_wrapped.parallel_safe is False

    late_context = Context()
    late_attached = Agent(model=MockModel([]), tools=[lookup_tool])
    assert late_attached.runner.on_source_data is None
    late_attached.attach_context(late_context)
    assert callable(late_attached.runner.on_source_data)
    late_attached.runner.on_source_data("lookup", "late value")
    assert late_context.get("lookup") == "late value"
    assert late_attached.runner._wrapped_tools()["lookup"].parallel_safe is False


def test_parallel_safe_wrapped_tools_keep_distinct_source_updates():
    from concurrent.futures import ThreadPoolExecutor
    from contextvars import copy_context
    from threading import Barrier

    from ish.primitives.runner import (
        Runner,
        _WrappedTool,
        _current_register_state,
    )

    runner = Runner(model=MockModel(), on_source_data=None)
    rendezvous = Barrier(2)

    def make_tool(name: str) -> _WrappedTool:
        def callback() -> str:
            rendezvous.wait(timeout=2)
            return name

        callback.read_only = True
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
async def test_approved_resume_applies_rust_guardrail_before_host_callback(tmp_path):
    from ish import SQLiteLogger, _ish_core

    table = ObjectTable()
    original = {"nested": ["blocked-approved-value"]}
    handle = table.store(original)
    called: list[Any] = []
    before_hook_calls: list[str] = []
    interceptors = InterceptorRegistry()

    @interceptors.before()
    async def observe_before(ctx: Any) -> None:
        if ctx.entity_type == EntityType.TOOL:
            before_hook_calls.append(ctx.entity_name)

    @tool(name="consume_ref", requires_approval=True)
    async def consume_ref(payload: Any) -> str:
        called.append(payload)
        return "must not run"

    logger = SQLiteLogger(db_path=str(tmp_path / "approved-host-guardrail.db"))

    class DirectResumePersistence:
        """Expose snapshot APIs while taking the direct dispatcher resume path."""

        def __getattr__(self, name: str) -> Any:
            if name in {
                "execute_transactional_side_effect_sync",
                "execute_transactional_side_effect",
            }:
                raise AttributeError(name)
            return getattr(logger, name)

    agent = Agent(
        name="approved_host_guardrail_agent",
        tools=[consume_ref],
        model=MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(
                            name="consume_ref",
                            arguments={"payload": {"host": handle}},
                            id="call-approval-host-ref",
                        )
                    ],
                ),
                ModelResponse(content="Done."),
            ]
        ),
        object_table=table,
        persistence=DirectResumePersistence(),
        interceptors=interceptors,
    )

    try:
        with pytest.raises(ApprovalRequired) as approval:
            await agent.run("Pause before consuming the host value")

        assert approval.value.reason == "Action 'consume_ref' requires manual approval"
        assert approval.value.snapshot_id.startswith("snap_")
        assert approval.value.action.name == "consume_ref"
        assert approval.value.action.arguments == {"payload": {"host": handle}}
        assert approval.value.action.id == "call-approval-host-ref"
        assert called == []
        assert before_hook_calls == []

        # Simulate a policy tightened between pause and approval resume. This
        # direct dispatcher path must use the same Rust-backed checker.
        agent.runner._tool_input_guardrails.append(
            _ish_core.NativeGuardrailChecker([], ["blocked-approved-value"])
        )
        with pytest.raises(GuardrailViolationError) as error:
            await agent.resume(approval.value.snapshot_id, approved=True)
    finally:
        agent.runner.close()

    assert error.value.stage == "tool_input"
    assert called == []
    assert table.get(handle) is original
    assert original == {"nested": ["blocked-approved-value"]}


@pytest.mark.asyncio
async def test_deleted_host_reference_fails_closed():
    table = ObjectTable()
    handle = table.store({"payload": "gone"})
    assert table.delete(handle)

    @tool(name="consume_ref")
    async def consume_ref(payload: Any) -> str:
        return "must not run"

    agent = Agent(
        name="missing_handle_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": handle}),
        object_table=table,
    )
    try:
        with pytest.raises(MissingHandleError):
            await agent.run("Use expired host ref")
    finally:
        agent.runner.close()


@pytest.mark.asyncio
async def test_rust_staged_before_hook_preserves_nested_host_object_identity():
    table = ObjectTable()
    original = {"records": [{"id": 7}], "metadata": {"source": "memory"}}
    handle = table.store(original)
    hook_seen: list[Any] = []
    callback_seen: list[Any] = []
    interceptors = InterceptorRegistry()

    @interceptors.before()
    async def inspect_tool_arguments(ctx: Any) -> None:
        if ctx.entity_type == EntityType.TOOL:
            nested = ctx.input_payload["payload"]["nested"]
            hook_seen.append(nested)
            nested["metadata"]["hook"] = "ran"

    @tool(name="consume_ref")
    async def consume_ref(payload: dict[str, Any]) -> str:
        callback_seen.append(payload["nested"])
        return "consumed"

    agent = Agent(
        name="staged_identity_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": {"nested": handle}}),
        object_table=table,
        interceptors=interceptors,
    )
    try:
        result = await agent.run("Run before hook with nested host identity")
    finally:
        agent.runner.close()

    assert result.content == "Done."
    assert hook_seen == [original]
    assert callback_seen == [original]
    assert hook_seen[0] is original
    assert callback_seen[0] is original
    assert original["metadata"]["hook"] == "ran"


@pytest.mark.asyncio
async def test_staged_prepare_error_preserves_missing_host_reference_exception():
    hook_calls: list[str] = []
    interceptors = InterceptorRegistry()

    @interceptors.before()
    async def count_before(ctx: Any) -> None:
        if ctx.entity_type == EntityType.TOOL:
            hook_calls.append(ctx.entity_name)

    @tool(name="consume_ref")
    async def consume_ref(payload: Any) -> str:
        return "must not run"

    agent = Agent(
        name="staged_missing_ref_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": {"nested": "$REF:missing"}}),
        object_table=ObjectTable(),
        interceptors=interceptors,
    )
    try:
        with pytest.raises(MissingHandleError) as error:
            await agent.run("Reject the expired host reference")
    finally:
        agent.runner.close()

    assert error.value.handle == "$REF:missing"
    assert hook_calls == []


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

    @tool(name="consume_ref", raw_handles=True)
    async def consume_ref(payload: dict[str, Any]) -> str:
        called.append(payload)
        return "must not run"

    agent = Agent(
        name="source_resolution_error_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": reference}),
        auto_virtualize=False,
        resolve_source_data_in_rust=True,
    )
    values = {"alpha": "a", "zeta": "z"}
    if register == "local":
        agent.runner.source_data = values
    else:
        agent.runner.inherited_source_data = values

    try:
        with pytest.raises(error_type) as error:
            await agent.run("Resolve source register")
    finally:
        agent.runner.close()

    assert error.value.args[0] == message
    assert error.value.handle == reference
    assert called == []


@pytest.mark.asyncio
async def test_object_table_pins_object_until_callback_receives_it():
    class Payload:
        __slots__ = ("value", "__weakref__")

        def __init__(self, value: str):
            self.value = value

    table = ObjectTable()
    original = Payload("kept alive")
    original_ref = weakref.ref(original)
    handle = table.store(original)
    del original
    gc.collect()
    assert original_ref() is not None

    received_ref: list[weakref.ReferenceType[Payload]] = []

    @tool(name="consume_ref")
    async def consume_ref(payload: Any) -> str:
        received_ref.append(weakref.ref(payload))
        assert payload is original_ref()
        return payload.value

    agent = Agent(
        name="pinned_handle_agent",
        tools=[consume_ref],
        model=_model_for_arguments({"payload": handle}),
        object_table=table,
    )
    try:
        result = await agent.run("Use retained host ref")
    finally:
        agent.runner.close()

    tool_result = next(message for message in result.history if message.role == "tool")
    assert tool_result.content == "kept alive"
    assert received_ref[0]() is original_ref()


@pytest.mark.asyncio
async def test_native_runner_evaluates_dynamic_approval_policy_once():
    policy_checks: list[str] = []
    callback_calls: list[str] = []

    def approval_policy(tool_name: str) -> bool:
        policy_checks.append(tool_name)
        return False

    @tool(name="approval_probe")
    async def approval_probe(value: str) -> str:
        callback_calls.append(value)
        return value

    agent = Agent(
        name="approval_probe_agent",
        tools=[approval_probe],
        model=MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(name="approval_probe", arguments={"value": "ok"})
                    ],
                ),
                ModelResponse(content="done"),
            ]
        ),
        require_approval=approval_policy,
    )
    try:
        await agent.run("Run the harmless approval probe")
    finally:
        agent.runner.close()

    assert policy_checks == ["approval_probe"]
    assert callback_calls == ["ok"]
