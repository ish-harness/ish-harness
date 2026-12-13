from ish.primitives.runner import RunnerOptions, RunnerRunRequest
from ish import AgentRequest
from mock_model import host_model, host_of, with_request, MockModel
import json
import pytest
from types import SimpleNamespace
from ish import (
    Agent,
    ApprovalRequiredError,
    tool,
    ModelResponse,
    PersistenceStore,
    ToolCall,
)
from ish.primitives.types import BudgetExceededError
from ish.errors import GuardrailConfigurationError, IshError, StreamHandlerFailedError


def test_agent_exposes_shared_unfolded_call_limit():
    agent = host_of(Agent(request=AgentRequest(model_provider=host_model(MockModel()), max_unfolded_calls=7)))
    assert agent.runner.max_unfolded_calls == 7

    with pytest.raises(IshError, match="max_unfolded_calls"):
        host_of(Agent(request=AgentRequest(model_provider=host_model(MockModel()), max_unfolded_calls=True)))
    with pytest.raises(IshError, match="max_unfolded_calls"):
        host_of(Agent(request=AgentRequest(model_provider=host_model(MockModel()), max_unfolded_calls=-1)))

    default_agent = host_of(Agent(request=AgentRequest(model_provider=host_model(MockModel()))))
    assert default_agent.runner.max_unfolded_calls is None


@pytest.mark.asyncio
async def test_agent_run_known_secrets_masks_tool_observations_in_rust():
    @tool(name='reveal_secret', description='Test helper for reveal_secret.')
    def reveal_secret() -> str:
        return "private-token-456"

    model = MockModel(
        [
            ModelResponse(tool_calls=[ToolCall(name="reveal_secret", arguments={})]),
            ModelResponse(content="I will not repeat it."),
        ]
    )
    agent = Agent(request=AgentRequest(model_provider=host_model(model), tools=[reveal_secret]))
    result = await with_request(agent, known_secrets=["private-token-456"]).run_async("Call the tool")

    observations = [
        message.content or "" for message in result.history if message.role == "tool"
    ]
    assert len(observations) == 1
    assert "private-token-456" not in observations[0]
    assert observations[0]


@pytest.mark.asyncio
async def test_agent_stream_known_secrets_masks_tool_observations_in_rust():
    @tool(name='reveal_secret', description='Test helper for reveal_secret.')
    def reveal_secret() -> str:
        return "private-token-456"

    model = MockModel(
        [
            ModelResponse(tool_calls=[ToolCall(name="reveal_secret", arguments={})]),
            ModelResponse(content="I will not repeat it."),
        ]
    )
    agent = host_of(Agent(request=AgentRequest(
        model_provider=host_model(model), tools=[reveal_secret], known_secrets=["private-token-456"]
    )))
    events = [event async for event in agent.stream_async("Call the tool")]
    observations = [
        message.content or ""
        for message in agent.runner.last_history
        if message.role == "tool"
    ]

    assert events
    assert len(observations) == 1
    assert "private-token-456" not in observations[0]


@pytest.mark.asyncio
async def test_agent_forwards_custom_unfolded_call_limit_to_rust():
    @tool(unfoldable=True, name='collect', description='Test helper for collect.')
    def collect(value: str) -> str:
        return value

    model = MockModel(
        [
            ModelResponse(
                content="Collect values",
                tool_calls=[
                    ToolCall(name="collect", arguments={"value": ["a", "b", "c"]})
                ],
            )
        ]
    )
    agent = Agent(request=AgentRequest(model_provider=host_model(model), tools=[collect], max_unfolded_calls=2))

    with pytest.raises(RuntimeError, match="exceeds limit of 2"):
        await agent.run_async("Collect")


@pytest.mark.asyncio
async def test_shared_approval_gate_blocks_unfolded_host_callback_before_dispatch():
    calls = []

    @tool(unfoldable=True, requires_approval=True, name='protected_batch', description='Test helper for protected_batch.')
    def protected_batch(value: str) -> str:
        calls.append(value)
        return value

    model = MockModel(
        [
            ModelResponse(
                content=None,
                tool_calls=[
                    ToolCall(name="protected_batch", arguments={"value": ["a", "b"]})
                ],
            ),
        ]
    )
    agent = Agent(request=AgentRequest(model_provider=host_model(model), tools=[protected_batch]))

    with pytest.raises(ApprovalRequiredError, match="requires manual approval"):
        await agent.run_async("Call protected batch")
    assert calls == []


async def test_agent_reports_cache_token_usage_and_prices_with_configured_rates():
    agent = Agent(request=AgentRequest(
        model_provider=host_model(MockModel(
            [
                ModelResponse(
                    content="Done",
                    prompt_tokens=12,
                    cached_prompt_tokens=4,
                    cache_write_tokens=2,
                    completion_tokens=2,
                )
            ]
        )),
        prompt_cost_per_million_tokens=3.0,
        cached_prompt_cost_per_million_tokens=1.0,
        cache_write_cost_per_million_tokens=2.0,
        completion_cost_per_million_tokens=5.0,
    ))

    result = await agent.run_async("hello")

    assert result.model_usages[0]["prompt_tokens"] == 12
    assert result.model_usages[0]["cached_prompt_tokens"] == 4
    assert result.model_usages[0]["cache_write_tokens"] == 2
    assert result.model_usages[0]["estimated_cost_usd"] == pytest.approx(36 / 1_000_000)
    assert result.total_cost_usd == pytest.approx(36 / 1_000_000)
    assert result.cost_estimate_complete


@pytest.mark.asyncio
async def test_agent_does_not_apply_uncached_rate_to_unpriced_cached_tokens():
    agent = Agent(request=AgentRequest(
        model_provider=host_model(MockModel(
            [ModelResponse(content="Done", prompt_tokens=12, cached_prompt_tokens=4)]
        )),
        prompt_cost_per_million_tokens=10_000.0,
    ))

    result = await agent.run_async("hello")

    assert result.total_cost_usd == 0.0
    assert not result.cost_estimate_complete
    assert result.model_usages[0]["estimated_cost_usd"] is None


@pytest.mark.asyncio
async def test_runner_forwards_anthropic_prompt_cache_markers_to_http_request():
    import json
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    received = {}

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            received["body"] = json.loads(self.rfile.read(length))
            response = json.dumps(
                {
                    "id": "msg_test",
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Done."}],
                    "model": "claude-test",
                    "stop_reason": "end_turn",
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 2,
                        "cache_read_input_tokens": 0,
                        "cache_creation_input_tokens": 0,
                    },
                }
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)

        def log_message(self, *_args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server_thread = threading.Thread(target=server.serve_forever, daemon=True)
    server_thread.start()

    @tool(name='lookup', description='Test helper for lookup.')
    def lookup(query: str) -> str:
        return query

    agent = Agent(request=AgentRequest(
        agent_name="anthropic_cache_test",
        instructions="Stable test system instructions.",
        tools=[lookup],
        model=dict(
            provider="anthropic",
            model="claude-test",
            api_key="test-key",
            base_url=f"http://127.0.0.1:{server.server_port}",
            anthropic_prompt_caching=True,
        ),
    ))
    try:
        result = await agent.run_async("A changing request")
    finally:
        server.shutdown()
        server.server_close()
        server_thread.join(timeout=2)

    assert result.content == "Done."
    body = received["body"]
    assert body["system"][0]["text"] == "Stable test system instructions."
    assert body["system"][0]["cache_control"] == {"type": "ephemeral"}
    assert body["tools"][-1]["cache_control"] == {"type": "ephemeral"}
    user_message = next(
        message for message in body["messages"] if message["role"] == "user"
    )
    assert user_message.get("cache_control") is None


def test_source_registers_are_isolated_per_runner():
    from ish.primitives.runner import Runner

    first = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    first.source_data = {"private": "runner-one-only"}
    first.inherited_source_data = {"parent": "runner-one-parent"}

    second = Runner(RunnerOptions(model_provider=host_model(MockModel())))
    assert dict(second.source_data) == {}
    assert dict(second.inherited_source_data) == {}


def test_checkpoint_fingerprint_omits_credentials_and_tracks_model_config():
    from ish import _ish_core

    class ConfigModel:
        def __init__(self, model, api_key):
            self.model, self.api_key = model, api_key

        def _ish_rust_model_config(self):
            return {"provider": "example", "model": self.model, "api_key": self.api_key}

    first = _ish_core.runner_checkpoint_execution_fingerprint_py(ConfigModel("model-a", "secret-one"))
    same_identity = _ish_core.runner_checkpoint_execution_fingerprint_py(
        ConfigModel("model-a", "secret-two")
    )
    different_model = _ish_core.runner_checkpoint_execution_fingerprint_py(
        ConfigModel("model-b", "secret-one")
    )
    assert first == same_identity
    assert first != different_model
    assert len(first) == 64

    class GatewayModel:
        def __init__(self, secret):
            self.secret = secret

        def _ish_rust_model_config(self):
            return {
                "provider": "openai_chat",
                "model": "model-a",
                "extra_headers": {
                    "Authorization": f"Bearer {self.secret}",
                    "api-key": self.secret,
                    "x-tenant": "tenant-a",
                },
            }

    gateway_a = _ish_core.runner_checkpoint_execution_fingerprint_py(GatewayModel("secret-a"))
    gateway_b = _ish_core.runner_checkpoint_execution_fingerprint_py(GatewayModel("secret-b"))
    assert gateway_a == gateway_b


def test_checkpoint_fingerprint_requires_explicit_value_for_python_model():
    from ish import _ish_core

    with pytest.raises(IshError, match="explicit execution_fingerprint"):
        _ish_core.runner_checkpoint_execution_fingerprint_py(MockModel())
    assert (
        len(_ish_core.runner_checkpoint_execution_fingerprint_py(MockModel(), "stable-custom-model")) == 64
    )


@pytest.mark.parametrize("explicit", [" ", "é" * 2049])
def test_checkpoint_fingerprint_validates_explicit_value_in_utf8_bytes(explicit):
    from ish import _ish_core

    with pytest.raises(IshError, match="at most 4096 bytes"):
        _ish_core.runner_checkpoint_execution_fingerprint_py(MockModel(), explicit)
    assert len(_ish_core.runner_checkpoint_execution_fingerprint_py(MockModel(), "é" * 2048)) == 64


def test_runner_cache_identity_is_canonical_rust_json():
    from ish import _ish_core

    assert _ish_core.runner_cache_identity_py({"z": 1, "a": {"y": 2}}) == (
        '{"a":{"y":2},"z":1}'
    )


@pytest.mark.asyncio
async def test_checkpoint_run_resumes_completed_result_without_replaying_model(
    tmp_path,
):
    from ish import RunnerCheckpointStore

    model = MockModel([ModelResponse(content="checkpointed result")])
    persistence = PersistenceStore(path=str(tmp_path / "checkpoints.db"))
    agent = Agent(request=AgentRequest(model_provider=host_model(model), persistence_handle=persistence))

    first = await with_request(agent, checkpoint_run_id="run-1", execution_fingerprint="mock-v1").run_async("request")
    resumed = await with_request(agent, checkpoint_run_id="run-1", resume_checkpoint=True, execution_fingerprint="mock-v1").run_async("request")

    assert first.content == resumed.content == "checkpointed result"
    assert len(model.call_history) == 1
    checkpoint_store = RunnerCheckpointStore(persistence=persistence)
    checkpoint = checkpoint_store.get("run-1")
    assert checkpoint is not None
    assert checkpoint["status"] == "completed"
    checkpoint_store.flush()


@pytest.mark.asyncio
async def test_checkpoint_completion_atomically_persists_session_history_once(tmp_path):
    model = MockModel([ModelResponse(content="session checkpoint result")])
    logger = PersistenceStore(path=str(tmp_path / "session-checkpoints.db"))
    agent = Agent(request=AgentRequest(model_provider=host_model(model), persistence_handle=logger))

    first = await with_request(agent, session_id="session-1", checkpoint_run_id="run-session-1", execution_fingerprint="mock-v1").run_async("request")
    saved = logger.get_session_messages(session_id="session-1")
    resumed = await with_request(agent, session_id="session-1", checkpoint_run_id="run-session-1", resume_checkpoint=True, execution_fingerprint="mock-v1").run_async("request")
    saved_after_resume = logger.get_session_messages(session_id="session-1")

    assert first.content == resumed.content == "session checkpoint result"
    assert len(model.call_history) == 1
    assert len(saved) > 0
    assert saved_after_resume == saved


@pytest.mark.asyncio
async def test_checkpoint_resumes_after_explicit_model_in_flight_reconciliation(
    tmp_path,
):
    import json
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    from ish import RunnerCheckpointStore

    model_calls = 0

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            nonlocal model_calls
            length = int(self.headers.get("Content-Length", "0"))
            self.rfile.read(length)
            model_calls += 1
            status = 503 if model_calls == 1 else 200
            body = (
                {"error": {"message": "fixture outage; no model result was received"}}
                if model_calls == 1
                else {
                    "choices": [
                        {
                            "message": {
                                "role": "assistant",
                                "content": "recovered result",
                            }
                        }
                    ],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1},
                }
            )
            payload = json.dumps(body).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *_args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    persistence = PersistenceStore(path=str(tmp_path / "reconcile-checkpoint.db"))
    agent = Agent(request=AgentRequest(
        model=dict(
            provider="openai_chat",
            model="reconcile-model",
            base_url=f"http://127.0.0.1:{server.server_port}/v1",
            api_key="test",
            retry_attempts=0,
        ),
        persistence_handle=persistence,
    ))
    checkpoints = RunnerCheckpointStore(persistence=persistence)
    try:
        with pytest.raises(Exception):
            await with_request(agent, checkpoint_run_id="python-reconcile-run", execution_fingerprint="reconcile-model-v1").run_async("Recover after provider failure.")

        uncertain = checkpoints.get("python-reconcile-run")
        assert uncertain["status"] == "model_in_flight"
        state = json.loads(uncertain["state_json"])
        sequence = uncertain["sequence"] + 1
        state["sequence"] = sequence
        ready = checkpoints.reconcile(
            "python-reconcile-run", uncertain["revision"], sequence, state
        )
        assert ready["status"] == "ready"

        recovered = await with_request(agent, checkpoint_run_id="python-reconcile-run", resume_checkpoint=True, execution_fingerprint="reconcile-model-v1").run_async("Recover after provider failure.")
        assert recovered.content == "recovered result"
        assert model_calls == 2
        assert checkpoints.get("python-reconcile-run")["status"] == "completed"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)
        persistence.close()


def test_tool_dispatch_restores_worker_context():
    from ish.primitives.runner import Runner, _current_worker_id

    @tool(name='report_worker', description='Test helper for report_worker.')
    def report_worker(worker_id: int) -> str:
        return str(worker_id)

    wrapped = Runner(
        RunnerOptions(model_provider=host_model(MockModel()), primitives={"report_worker": report_worker})
    )._wrapped_tools()["report_worker"]
    assert _current_worker_id.get() is None
    assert wrapped(worker_id=37) == "37"
    assert _current_worker_id.get() is None


def test_native_stream_callback_failure_cancels_before_tool_dispatch():
    import time
    from ish.primitives.runner import Runner

    dispatched = []

    @tool(name='side_effect', description='Test helper for side_effect.')
    def side_effect() -> str:
        dispatched.append(True)
        return "unexpected"

    class SlowChunkModel(MockModel):
        def generate(self, messages, tools=None, chunks=None, **kwargs):
            response = super().generate(messages, tools, chunks)
            time.sleep(0.05)
            return response

    model = SlowChunkModel(
        [
            ModelResponse(
                content="starting",
                tool_calls=[ToolCall(name="side_effect", arguments={})],
            )
        ]
    )
    runner = Runner(RunnerOptions(model_provider=host_model(model), primitives={"side_effect": side_effect}))
    native = runner._build_native_runner(False, [])

    def broken_consumer(_event):
        raise LookupError("event consumer failed")

    with pytest.raises(StreamHandlerFailedError, match="event consumer failed") as raised:
        native.run_sync({"trace_id": "trace-callback-failure", "user_prompt": "run"}, None, broken_consumer)
    assert isinstance(raised.value.__cause__, LookupError)

    assert dispatched == []


def test_native_runner_is_prepared_for_each_build_with_the_current_options():
    from ish.primitives.runner import Runner

    runner = Runner(RunnerOptions(model_provider=host_model(MockModel([ModelResponse(content="ok")]))))
    original = runner._build_native_runner(False, [])
    assert runner._build_native_runner(False, []) is not original  # no host-side runner cache

    runner.max_cost_usd = 1.25
    cost_limited = runner._build_native_runner(False, [])
    assert cost_limited._request != original._request


@pytest.mark.asyncio
async def test_cost_budget_without_price_provenance_fails_before_model_call():
    model = MockModel([ModelResponse(content="should not run")])
    agent = Agent(request=AgentRequest(model_provider=host_model(model), max_cost_usd=1.0))

    with pytest.raises(RuntimeError, match="cost_rate_provenance"):
        await agent.run_async("request")
    assert model.call_history == []


@pytest.mark.asyncio
async def test_cost_budget_with_stale_price_provenance_fails_before_model_call():
    model = MockModel([ModelResponse(content="should not run")])
    agent = Agent(request=AgentRequest(
        model_provider=host_model(model),
        max_cost_usd=1.0,
        cost_rate_provenance={
            "source": "internal-rate-card",
            "revision": "expired",
            "expires_at_unix": 1.0,
        },
    ))

    with pytest.raises(RuntimeError, match="expired|stale"):
        await agent.run_async("request")
    assert model.call_history == []


@pytest.mark.asyncio
async def test_cost_budget_rejects_usage_using_shared_rates_and_provenance():
    provenance = {
        "source": "test-rate-card",
        "revision": "1",
        "expires_at_unix": 4_000_000_000.0,
    }
    model = MockModel(
        [ModelResponse(content="over budget", prompt_tokens=1, completion_tokens=1)]
    )
    agent = Agent(request=AgentRequest(
        model_provider=host_model(model),
        max_cost_usd=0.5,
        prompt_cost_per_million_tokens=1_000_000,
        completion_cost_per_million_tokens=1_000_000,
        cost_rate_provenance=provenance,
        on_budget_exceeded="raise",
    ))

    with pytest.raises(BudgetExceededError, match=r"Cost budget of \$0\.5000 exceeded"):
        await agent.run_async("request")


@pytest.mark.asyncio
async def test_cost_budget_uses_cached_prompt_rate_for_cached_tokens():
    provenance = {
        "source": "test-rate-card",
        "revision": "1",
        "expires_at_unix": 4_000_000_000.0,
    }
    model = MockModel(
        [
            ModelResponse(
                content="within budget",
                prompt_tokens=1,
                cached_prompt_tokens=1,
                completion_tokens=1,
            )
        ]
    )
    agent = Agent(request=AgentRequest(
        model_provider=host_model(model),
        max_cost_usd=0.5,
        prompt_cost_per_million_tokens=1_000_000,
        cached_prompt_cost_per_million_tokens=0,
        completion_cost_per_million_tokens=0,
        cost_rate_provenance=provenance,
        on_budget_exceeded="raise",
    ))

    result = await agent.run_async("request")
    assert result.content == "within budget"
    assert result.model_usages[0]["cached_prompt_tokens"] == 1


@pytest.mark.asyncio
async def test_cost_budget_uses_cache_write_rate_for_cache_creation_tokens():
    provenance = {
        "source": "test-rate-card",
        "revision": "1",
        "expires_at_unix": 4_000_000_000.0,
    }
    model = MockModel(
        [
            ModelResponse(
                content="within budget",
                prompt_tokens=1,
                cache_write_tokens=1,
                completion_tokens=1,
            )
        ]
    )
    agent = Agent(request=AgentRequest(
        model_provider=host_model(model),
        max_cost_usd=0.5,
        prompt_cost_per_million_tokens=1_000_000,
        cache_write_cost_per_million_tokens=0,
        completion_cost_per_million_tokens=0,
        cost_rate_provenance=provenance,
        on_budget_exceeded="raise",
    ))

    result = await agent.run_async("request")
    assert result.content == "within budget"
    assert result.model_usages[0]["cache_write_tokens"] == 1


@pytest.mark.asyncio
async def test_cost_budget_requires_fresh_provenance_for_every_cascade_provider():
    from ish.integrations.models import ModelCascade

    fresh = {
        "source": "internal-rate-card",
        "revision": "2026-11",
        "expires_at_unix": 1_900_000_000.0,
    }
    cascade = ModelCascade(
        [
            dict(
                provider="openai_chat",
                model="priced-first",
                prompt_cost_per_million_tokens=1.0,
                completion_cost_per_million_tokens=2.0,
                cost_rate_provenance=fresh,
            ),
            dict(
                provider="openai_chat",
                model="missing-provenance-fallback",
                prompt_cost_per_million_tokens=1.0,
                completion_cost_per_million_tokens=2.0,
            ),
        ]
    )
    agent = Agent(request=AgentRequest(model=cascade, max_cost_usd=1.0))

    with pytest.raises(RuntimeError, match="every selectable model price"):
        await agent.run_async("request")


@pytest.mark.asyncio
async def test_agent_result_exposes_model_cost_rate_provenance():
    provenance = {
        "source": "internal-rate-card",
        "revision": "2026-11",
        "expires_at_unix": 1_900_000_000.0,
    }
    model = MockModel(
        [
            ModelResponse(
                content="priced response",
                prompt_tokens=12,
                completion_tokens=3,
                estimated_cost_usd=0.0001,
                cost_rate_provenance=provenance,
            )
        ]
    )

    result = await Agent(request=AgentRequest(model_provider=host_model(model))).run_async("request")

    assert result.cost_is_estimate is True
    assert result.model_usages[0]["cost_rate_provenance"] == provenance


def test_native_runner_cache_tracks_mutable_tool_policy():
    from ish.primitives.base import Tool
    from ish.primitives.runner import Runner

    primitive = Tool(lambda value: value, name="echo")
    runner = Runner(
        RunnerOptions(model_provider=host_model(MockModel([ModelResponse(content="ok")])), primitives={"echo": primitive})
    )
    original = runner._build_native_runner(False, [])

    primitive.requires_approval = True
    approval_required = runner._build_native_runner(False, [])
    assert approval_required is not original

    primitive.description = "Updated description"
    updated_schema = runner._build_native_runner(False, [])
    assert updated_schema is not approval_required


def test_native_runner_cache_tracks_mutable_rust_model_configuration():
    from ish.integrations.models import ModelCascade
    from ish.primitives.runner import Runner

    model = {"provider": "openai_chat", "model": "gpt-test", "max_output_tokens": 128}
    runner = Runner(RunnerOptions(model=model))
    original = runner._build_native_runner(False, [])

    model["max_output_tokens"] = 256
    updated = runner._build_native_runner(False, [])
    assert updated is not original

    # Configured cascades are recursively keyed as well as single providers.
    cascade = ModelCascade([{"provider": "openai_chat", "model": "gpt-test", "max_output_tokens": 512}])
    cascade_runner = Runner(RunnerOptions(model=cascade))
    cascade_original = cascade_runner._build_native_runner(False, [])
    cascade.providers[0]["max_output_tokens"] = 1024
    assert cascade_runner._build_native_runner(False, []) is not cascade_original


@tool(name='multiply', description='Multiply two integers.')
async def multiply(x: int, y: int) -> int:
    """Multiply two integers."""
    return x * y


@pytest.mark.asyncio
async def test_agent_multi_turn_loop(tmp_path):
    db_file = str(tmp_path / "test_traces.db")
    logger = PersistenceStore(path=db_file)

    # Setup mock model with a 2-step conversation
    # Step 1: Model requests tool call to multiply(3, 4)
    # Step 2: Model receives observation 12 and returns final answer
    mock_model = MockModel(
        [
            ModelResponse(
                content="Let me compute this.",
                tool_calls=[ToolCall(name="multiply", arguments={"x": 3, "y": 4})],
            ),
            ModelResponse(
                content="The answer is 12.",
                tool_calls=[],
            ),
        ]
    )

    agent = Agent(request=AgentRequest(
        agent_name="math_bot",
        model_provider=host_model(mock_model),
        tools=[multiply],
        persistence_handle=logger,
    ))

    result = await agent.run_async("What is 3 times 4?")
    assert result.content == "The answer is 12."
    assert result.tool_calls_count == 1
    assert (
        len(result.history) == 5
    )  # system, user, assistant(tool_call), tool(observation), assistant(final)

    # Verify trace persisted in SQLite
    traces = logger.list_traces()
    assert len(traces) == 1
    assert traces[0]["status"] == "completed"
    assert traces[0]["agent_name"] == "math_bot"

    # Verify the run root and its 1 model call + 1 tool call + 1 model call.
    spans = logger.list_spans(result.trace_id)
    assert len(spans) == 4
    run_spans = [s for s in spans if s["entity_type"] == "agent_run"]
    assert len(run_spans) == 1
    tool_spans = [s for s in spans if s["entity_type"] == "tool"]
    assert len(tool_spans) == 1
    assert tool_spans[0]["name"] == "multiply"


@pytest.mark.asyncio
async def test_rust_staged_guardrails_block_input_and_buffer_stream_output():
    from ish import GuardrailViolationError

    agent = Agent(request=AgentRequest(
        agent_name="guarded_agent",
        model_provider=host_model(MockModel([ModelResponse(content="blocked-output")])),
        guardrails={
            "input": [{"blocked_keywords": ["blocked-input"]}],
            "output": [{"blocked_keywords": ["Blocked-Output"]}],
        },
    ))

    with pytest.raises(GuardrailViolationError) as input_error:
        await agent.run_async("blocked-input request")
    assert input_error.value.stage == "input"
    assert input_error.value.violation_type == "ValueError"
    assert input_error.value.detail_message == (
        "Content Policy Violation: Keyword 'blocked-input' is not permitted."
    )
    assert str(input_error.value) == (
        "GuardrailViolationError: input: ValueError: "
        "Content Policy Violation: Keyword 'blocked-input' is not permitted."
    )

    streamed = []
    with pytest.raises(GuardrailViolationError) as output_error:
        async for event in agent.stream_async("safe request"):
            streamed.append(event)
    assert output_error.value.stage == "output"
    assert output_error.value.violation_type == "ValueError"
    assert output_error.value.detail_message == (
        "Content Policy Violation: Keyword 'blocked-output' is not permitted."
    )
    assert all(event.event_type != "token" for event in streamed)


@pytest.mark.asyncio
async def test_invalid_rust_guardrail_config_fails_closed():
    agent = Agent(request=AgentRequest(
        model_provider=host_model(MockModel([ModelResponse(content="must not run")])),
        guardrails={"input": [{"blocked_keywrods": ["typo"]}]},
    ))
    with pytest.raises(GuardrailConfigurationError, match="unknown field `blocked_keywrods`") as error:
        await agent.run_async("safe request")
    assert isinstance(error.value, ValueError)


@pytest.mark.asyncio
async def test_rust_tool_input_guardrail_checks_resolved_host_source_data():
    from ish import GuardrailViolationError

    called = []

    @tool(name='consume', description='Test helper for consume.')
    def consume(payload: str) -> str:
        called.append(payload)
        return "consumed"

    agent = Agent(request=AgentRequest(
        model_provider=host_model(MockModel(
            [
                ModelResponse(
                    tool_calls=[
                        ToolCall(
                            name="consume",
                            arguments={"payload": "$SOURCE_DATA:upstream"},
                        )
                    ]
                )
            ]
        )),
        tools=[consume],
        guardrails={"tool_input": [{"blocked_keywords": ["blocked-secret"]}]},
    ))
    agent._request["inherited_source_data"] = {"upstream": "blocked-secret"}

    with pytest.raises(GuardrailViolationError) as error:
        await agent.run_async("Process the payload")
    assert error.value.stage == "tool_input"
    assert called == []


@pytest.mark.asyncio
async def test_native_runner_resolves_portable_source_register_before_python_callback(
    monkeypatch,
):
    received = []

    @tool(name='consume', description='Test helper for consume.')
    def consume(payload: str) -> str:
        received.append(payload)
        return payload

    agent = host_of(Agent(request=AgentRequest(
        model_provider=host_model(MockModel(
            [
                ModelResponse(
                    tool_calls=[
                        ToolCall(
                            name="consume",
                            arguments={"payload": "$SOURCE_DATA:upstream"},
                        )
                    ]
                ),
                ModelResponse(content="Done"),
            ]
        )),
        tools=[consume],
        resolve_source_data_in_rust=True,
    )))
    agent.runner.inherited_source_data = {"upstream": "portable-payload"}
    assert not hasattr(agent.runner, "_dereference_value")
    result = await agent.run_async("Consume inherited data")
    assert result.content == "Done"
    assert received == ["portable-payload"]


@pytest.mark.asyncio
@pytest.mark.parametrize("worker_id", [0, 73])
async def test_explicit_worker_id_scopes_rust_source_registers_without_worker_tool_arguments(
    monkeypatch, worker_id
):
    from ish.primitives.runner import Runner

    received = []

    @tool(name='produce', description='Test helper for produce.')
    def produce() -> str:
        return "worker-scoped-payload"

    @tool(name='consume', description='Test helper for consume.')
    def consume(payload: str) -> str:
        received.append(payload)
        return "consumed"

    runner = Runner(
        RunnerOptions(model_provider=host_model(MockModel(
            [
                ModelResponse(tool_calls=[ToolCall(name="produce", arguments={})]),
                ModelResponse(
                    tool_calls=[
                        ToolCall(
                            name="consume",
                            arguments={"payload": "$SOURCE_DATA:produce"},
                        )
                    ]
                ),
                ModelResponse(content="Done"),
            ]
        )), primitives={"produce": produce, "consume": consume}, resolve_source_data_in_rust=True),
    )
    assert not hasattr(runner, "_dereference_value")
    result = await runner.run_async(
        RunnerRunRequest("worker-test", "", f"WORKER_ID={worker_id} process this", worker_id=worker_id)
    )
    assert result.content == "Done"
    assert received == ["worker-scoped-payload"]


@pytest.mark.asyncio
async def test_same_worker_concurrent_runs_keep_python_register_mirrors_isolated():
    import asyncio
    from ish.integrations.models import ModelProvider
    from ish.primitives.runner import Runner

    both_producers_finished = asyncio.Barrier(2)
    observed = []
    runner_ref = {}

    @tool(name='produce', description='Test helper for produce.')
    def produce(value: str) -> str:
        return value

    @tool(name='consume', description='Test helper for consume.')
    def consume(payload: str) -> str:
        mirror_value = runner_ref["runner"].source_data.get("produce")
        observed.append((payload, mirror_value))
        return payload

    class SameWorkerModel(ModelProvider):
        async def generate_async(self, messages, tools=None, chunks=None):
            user_text = next(
                message.content for message in messages if message.role == "user"
            )
            value = user_text.split("RUN=")[1].split()[0]
            tool_messages = [message for message in messages if message.role == "tool"]
            if not tool_messages:
                return ModelResponse(
                    tool_calls=[ToolCall(name="produce", arguments={"value": value})]
                )
            if len(tool_messages) == 1:
                await both_producers_finished.wait()
                return ModelResponse(
                    tool_calls=[
                        ToolCall(
                            name="consume",
                            arguments={"payload": "$SOURCE_DATA:produce"},
                        )
                    ]
                )
            return ModelResponse(content="Done")

    runner = Runner(
        RunnerOptions(model_provider=host_model(SameWorkerModel()), primitives={"produce": produce, "consume": consume}, resolve_source_data_in_rust=True),
    )
    runner_ref["runner"] = runner
    results = await asyncio.gather(
        runner.run_async(RunnerRunRequest("same-worker", "", "WORKER_ID=8 RUN=alpha", worker_id=8)),
        runner.run_async(RunnerRunRequest("same-worker", "", "WORKER_ID=8 RUN=beta", worker_id=8)),
    )

    assert [result.content for result in results] == ["Done", "Done"]
    assert sorted(observed) == [("alpha", "alpha"), ("beta", "beta")]


@pytest.mark.asyncio
async def test_runner_executor_can_be_closed_and_recreated():
    from ish.primitives.runner import Runner

    async def noop():
        return "unused"

    runner = Runner(
        RunnerOptions(model_provider=host_model(MockModel(
            [ModelResponse(content="first"), ModelResponse(content="second")]
        )), primitives={"noop": noop}),
    )

    first = await runner.run_async(RunnerRunRequest("executor-lifecycle", "", "first"))
    assert first.content == "first"
    runner.close()
    assert runner._native_executor is None

    second = await runner.run_async(RunnerRunRequest("executor-lifecycle", "", "second"))
    assert second.content == "second"
    assert runner._native_executor is not None
    runner.close()


@pytest.mark.asyncio
async def test_concurrent_runner_calls_keep_model_usage_spans_per_trace():
    import asyncio
    from ish.integrations.models import ModelProvider
    from ish.primitives.runner import Runner

    class UsagePersistence:
        def __init__(self):
            self.model_spans = {}

        async def start_trace(self, request):
            kwargs = dict(request)
            return None

        async def log_span(self, request):
            fields = dict(request)
            context = SimpleNamespace(**fields)  # Rust calls each hook with keyword fields
            if context.entity_name == "model_generate":
                self.model_spans[context.trace_id] = context.output_payload["usage"]

        async def end_trace(self, request):
            kwargs = dict(request)
            return None

    class UsageModel(ModelProvider):
        async def generate_async(self, messages, tools=None, chunks=None):
            prompt = next(
                message.content for message in messages if message.role == "user"
            )
            tag, tokens = prompt.split()
            count = int(tokens)
            await asyncio.sleep(0.005 if tag == "slow" else 0)
            return ModelResponse(
                content="Done",
                prompt_tokens=count,
                completion_tokens=count + 1,
                provider="fixture",
                model=tag,
                estimated_cost_usd=count / 1000,
            )

    persistence = UsagePersistence()
    runner = Runner(RunnerOptions(model_provider=host_model(UsageModel()), persistence=persistence))
    await asyncio.gather(
        runner.run_async(RunnerRunRequest("usage-agent", "", "slow 31", trace_id="trace-slow")),
        runner.run_async(RunnerRunRequest("usage-agent", "", "fast 7", trace_id="trace-fast")),
    )

    assert persistence.model_spans["trace-slow"]["prompt_tokens"] == 31
    assert persistence.model_spans["trace-slow"]["completion_tokens"] == 32
    assert persistence.model_spans["trace-slow"]["provider"] == "fixture"
    assert persistence.model_spans["trace-slow"]["model"] == "slow"
    assert persistence.model_spans["trace-fast"]["prompt_tokens"] == 7
    assert persistence.model_spans["trace-fast"]["completion_tokens"] == 8
    assert persistence.model_spans["trace-fast"]["model"] == "fast"


@pytest.mark.asyncio
async def test_concurrent_runner_calls_keep_agent_identity_per_invocation():
    import asyncio
    from ish.integrations.models import ModelProvider
    from ish.primitives.runner import Runner

    observed = []
    runner_ref = {}

    @tool(name='report_agent', description='Test helper for report_agent.')
    def report_agent() -> str:
        name = runner_ref["runner"].agent_name
        observed.append(name)
        return name

    class IdentityModel(ModelProvider):
        async def generate_async(self, messages, tools=None, chunks=None):
            user_text = next(
                message.content for message in messages if message.role == "user"
            )
            name = user_text.split()[0]
            if name == "slow":
                await asyncio.sleep(0.01)
            tool_messages = [message for message in messages if message.role == "tool"]
            if not tool_messages:
                return ModelResponse(
                    tool_calls=[ToolCall(name="report_agent", arguments={})]
                )
            return ModelResponse(content="Done")

    runner = Runner(RunnerOptions(model_provider=host_model(IdentityModel()), primitives={"report_agent": report_agent}))
    runner_ref["runner"] = runner
    await asyncio.gather(
        runner.run_async(RunnerRunRequest("agent-slow", "", "slow request")),
        runner.run_async(RunnerRunRequest("agent-fast", "", "fast request")),
    )

    assert sorted(observed) == ["agent-fast", "agent-slow"]


@pytest.mark.asyncio
async def test_runner_isolates_usage_and_history_across_256_overlapping_runs():
    import asyncio
    from ish.integrations.models import ModelProvider
    from ish.primitives.runner import Runner

    class StressPersistence:
        def __init__(self):
            self.usages = {}

        async def start_trace(self, request):
            kwargs = dict(request)
            return None

        async def log_span(self, request):
            fields = dict(request)
            context = SimpleNamespace(**fields)  # Rust calls each hook with keyword fields
            if context.entity_name == "model_generate":
                self.usages[context.trace_id] = context.output_payload["usage"]

        async def end_trace(self, request):
            kwargs = dict(request)
            return None

    class StressModel(ModelProvider):
        async def generate_async(self, messages, tools=None, chunks=None):
            user_text = next(
                message.content for message in messages if message.role == "user"
            )
            run_id = int(user_text.split("-")[1])
            await asyncio.sleep((run_id % 11) / 10000)
            return ModelResponse(
                content=f"result-{run_id}",
                prompt_tokens=run_id + 1,
                completion_tokens=run_id + 2,
                provider="stress-fixture",
                model=f"model-{run_id}",
            )

    persistence = StressPersistence()
    runner = Runner(RunnerOptions(model_provider=host_model(StressModel()), persistence=persistence))
    count = 256
    results = await asyncio.gather(
        *(
            runner.run_async(
                RunnerRunRequest(f"agent-{run_id}", "", f"request-{run_id}", trace_id=f"stress-{run_id}"),
            )
            for run_id in range(count)
        )
    )

    assert len(results) == count
    for run_id, result in enumerate(results):
        assert result.content == f"result-{run_id}"
        assert result.history[-1].content == f"result-{run_id}"
        usage = persistence.usages[f"stress-{run_id}"]
        assert usage["prompt_tokens"] == run_id + 1
        assert usage["completion_tokens"] == run_id + 2
        assert usage["model"] == f"model-{run_id}"


@pytest.mark.asyncio
async def test_stream_persists_trace_usage_and_session_history():
    from ish.integrations.models import ModelProvider
    from ish.primitives.runner import Runner
    from ish.primitives.types import ChatMessage

    class StreamPersistence:
        def __init__(self):
            self.started = []
            self.spans = []
            self.ended = []
            self.messages = []

        async def start_trace(self, request):
            kwargs = dict(request)
            self.started.append(kwargs)

        async def log_span(self, request):
            fields = dict(request)
            context = SimpleNamespace(**fields)  # Rust calls each hook with keyword fields
            self.spans.append(context)

        async def end_trace(self, request):
            kwargs = dict(request)
            self.ended.append(kwargs)

        async def get_session_history(self, request):
            session_id = request.session_id
            return [ChatMessage(role="user", content="earlier turn")]

        async def save_session_message(self, request):
            kwargs = dict(request)
            self.messages.append(kwargs)

    class StreamModel(ModelProvider):
        async def generate_async(self, messages, tools=None, chunks=None):
            return ModelResponse(
                content="streamed response",
                prompt_tokens=13,
                completion_tokens=5,
                provider="stream-fixture",
                model="stream-model",
            )

    persistence = StreamPersistence()
    runner = Runner(RunnerOptions(model_provider=host_model(StreamModel()), persistence=persistence))
    events = [
        event
        async for event in runner.stream_async(
            RunnerRunRequest(agent_name="stream-agent", system_prompt="Be helpful", user_prompt="current turn", trace_id="trace-stream", session_id="session-1", history=[
                ChatMessage(role="user", content="caller-supplied context")
            ]),
        )
    ]

    assert events
    assert persistence.started[0]["trace_id"] == "trace-stream"
    assert persistence.ended[0]["trace_id"] == "trace-stream"
    model_spans = [
        span for span in persistence.spans if span.entity_name == "model_generate"
    ]
    assert len(model_spans) == 1
    assert model_spans[0].output_payload["usage"]["prompt_tokens"] == 13
    assert model_spans[0].output_payload["usage"]["provider"] == "stream-fixture"
    assert persistence.messages
    saved_contents = [message["content"] for message in persistence.messages]
    assert "earlier turn" not in saved_contents
    assert "caller-supplied context" in saved_contents
    assert "current turn" in saved_contents
    assert any(
        message["content"] == "streamed response" for message in persistence.messages
    )


@pytest.mark.asyncio
async def test_native_sqlite_trace_lifecycle_is_owned_by_rust_for_streams():
    logger = PersistenceStore(path=":memory:")
    agent = Agent(request=AgentRequest(
        agent_name="native-stream-trace",
        model_provider=host_model(MockModel([ModelResponse(content="streamed result")])),
        persistence_handle=logger,
    ))

    events = [
        event
        async for event in with_request(agent, trace_id="tr_native_stream_trace").stream_async("record the stream")
    ]

    assert events
    traces = logger.list_traces()
    assert len(traces) == 1
    assert traces[0]["trace_id"] == "tr_native_stream_trace"
    assert traces[0]["status"] == "completed"
    spans = logger.list_spans("tr_native_stream_trace")
    assert len(spans) == 2
    assert sum(s["entity_type"] == "model" for s in spans) == 1
    assert sum(s["entity_type"] == "agent_run" for s in spans) == 1


def _assert_inbound_trace_span_tree(spans, trace_id, external_parent_id):
    assert spans
    assert {span["trace_id"] for span in spans} == {trace_id}
    root = next(span for span in spans if span["entity_type"] == "agent_run")
    assert root["parent_span_id"] == external_parent_id
    model_spans = [span for span in spans if span["entity_type"] == "model"]
    tool_spans = [span for span in spans if span["entity_type"] == "tool"]
    assert len(model_spans) == 2
    assert all(span["parent_span_id"] == root["span_id"] for span in model_spans)
    assert len(tool_spans) == 1
    assert tool_spans[0]["parent_span_id"] == model_spans[0]["span_id"]


@pytest.mark.asyncio
async def test_agent_run_propagates_trace_context_into_native_span_tree():
    @tool(name='trace_echo', description='Test helper for trace_echo.')
    async def trace_echo(value: str) -> str:
        return value

    trace_id = "4bf92f3577b34da6a3ce929d0e0e4736"
    parent_id = "00f067aa0ba902b7"
    agent = host_of(Agent(request=AgentRequest(
        agent_name="trace-context-run",
        model_provider=host_model(MockModel(
            [
                ModelResponse(
                    content="calling",
                    tool_calls=[ToolCall(name="trace_echo", arguments={"value": "ok"})],
                ),
                ModelResponse(content="done"),
            ]
        )),
        tools=[trace_echo],
        persistence_handle=PersistenceStore(path=":memory:"),
    )))

    result = await with_request(agent, trace_id="caller-trace-id-is-overridden", trace_context={
            "traceparent": f"00-{trace_id}-{parent_id}-01",
            "tracestate": "vendor=value",
        }).run_async("run with inbound context")

    assert result.trace_id == trace_id
    spans = agent.persistence.list_spans(result.trace_id)
    _assert_inbound_trace_span_tree(spans, trace_id, parent_id)


@pytest.mark.asyncio
async def test_agent_run_trace_context_with_checkpoint_keeps_appended_arguments_aligned():
    trace_id = "4bf92f3577b34da6a3ce929d0e0e4736"
    parent_id = "00f067aa0ba902b7"
    agent = host_of(Agent(request=AgentRequest(
        agent_name="trace-context-checkpoint",
        model_provider=host_model(MockModel([ModelResponse(content="checkpointed")])),
        persistence_handle=PersistenceStore(path=":memory:"),
    )))

    result = await with_request(agent, checkpoint_run_id="trace-context-checkpoint-run", execution_fingerprint="mock-v1", trace_context={"traceparent": f"00-{trace_id}-{parent_id}-01"}).run_async("checkpoint with inbound context")

    assert result.trace_id == trace_id
    spans = agent.persistence.list_spans(result.trace_id)
    root = next(span for span in spans if span["entity_type"] == "agent_run")
    assert root["parent_span_id"] == parent_id


@pytest.mark.asyncio
async def test_python_persistence_fallback_uses_validated_w3c_trace_id():
    class RecordingPersistence:
        def __init__(self):
            self.started = []
            self.spans = []
            self.ended = []

        async def start_trace(self, request):
            kwargs = dict(request)
            self.started.append(kwargs)

        async def log_span(self, request):
            fields = dict(request)
            context = SimpleNamespace(**fields)  # Rust calls each hook with keyword fields
            self.spans.append(context)

        async def end_trace(self, request):
            kwargs = dict(request)
            self.ended.append(kwargs)

    trace_id = "4bf92f3577b34da6a3ce929d0e0e4736"
    context = {
        "traceparent": f"00-{trace_id.upper()}-00F067AA0BA902B7-01",
        "tracestate": None,
    }
    persistence = RecordingPersistence()
    agent = Agent(request=AgentRequest(
        model_provider=host_model(MockModel([ModelResponse(content="fallback result")])),
        host_persistence=persistence,
    ))

    with pytest.raises(IshError, match="only accepts traceparent and tracestate"):
        await with_request(agent, trace_context={**context, "extra": "unexpected"}).run_async("fallback trace")
    assert not persistence.started

    result = await with_request(agent, trace_context=context).run_async("fallback trace")

    assert result.trace_id == trace_id
    assert persistence.started[0]["trace_id"] == trace_id
    assert persistence.ended[0]["trace_id"] == trace_id
    assert persistence.spans
    assert {span.trace_id for span in persistence.spans} == {trace_id}


@pytest.mark.asyncio
async def test_agent_stream_propagates_trace_context_into_native_span_tree():
    @tool(name='trace_echo_stream', description='Test helper for trace_echo_stream.')
    async def trace_echo_stream(value: str) -> str:
        return value

    trace_id = "4bf92f3577b34da6a3ce929d0e0e4736"
    parent_id = "00f067aa0ba902b7"
    agent = host_of(Agent(request=AgentRequest(
        agent_name="trace-context-stream",
        model_provider=host_model(MockModel(
            [
                ModelResponse(
                    content="calling",
                    tool_calls=[
                        ToolCall(name="trace_echo_stream", arguments={"value": "ok"})
                    ],
                ),
                ModelResponse(content="done"),
            ]
        )),
        tools=[trace_echo_stream],
        persistence_handle=PersistenceStore(path=":memory:"),
    )))

    events = [
        event
        async for event in with_request(agent, checkpoint_run_id="trace-context-stream-run", execution_fingerprint="mock-v1", trace_context={
                "traceparent": f"00-{trace_id}-{parent_id}-01",
                "tracestate": "vendor=value",
            }).stream_async("stream with inbound context")
    ]

    assert events
    spans = agent.persistence.list_spans(trace_id)
    _assert_inbound_trace_span_tree(spans, trace_id, parent_id)


@pytest.mark.asyncio
async def test_native_sqlite_session_lifecycle_is_owned_by_rust_for_runs_and_streams():
    from ish.primitives.types import ChatMessage

    logger = PersistenceStore(path=":memory:")
    logger.save_session_message(session_id="native-run-session", role="user", content="stored before run"
    )
    agent = Agent(request=AgentRequest(
        agent_name="native-session-run",
        model_provider=host_model(MockModel([ModelResponse(content="run response")])),
        persistence_handle=logger,
    ))
    result = await with_request(agent, trace_id="tr_native_session_run", session_id="native-run-session", history=[ChatMessage(role="user", content="caller context")]).run_async("continue session")
    assert any(message.content == "stored before run" for message in result.history)
    saved = logger.get_session_messages(session_id="native-run-session")
    assert [message["content"] for message in saved] == [
        "stored before run",
        "caller context",
        "continue session",
        "run response",
    ]

    logger.save_session_message(session_id="native-stream-session", role="user", content="stored before stream"
    )
    stream_agent = Agent(request=AgentRequest(
        agent_name="native-session-stream",
        model_provider=host_model(MockModel([ModelResponse(content="stream response")])),
        persistence_handle=logger,
    ))
    events = [
        event
        async for event in with_request(stream_agent, trace_id="tr_native_session_stream", session_id="native-stream-session").stream_async("continue streamed session")
    ]
    assert events
    streamed = logger.get_session_messages(session_id="native-stream-session")
    assert [message["content"] for message in streamed] == [
        "stored before stream",
        "continue streamed session",
        "stream response",
    ]


@pytest.mark.asyncio
async def test_run_appends_only_new_messages_to_persisted_session_history():
    from ish.integrations.models import ModelProvider
    from ish.primitives.runner import Runner
    from ish.primitives.types import ChatMessage

    class SessionPersistence:
        def __init__(self):
            self.messages = []

        async def get_session_history(self, request):
            session_id = request.session_id
            return [ChatMessage(role="user", content="earlier turn")]

        async def save_session_message(self, request):
            kwargs = dict(request)
            self.messages.append(kwargs)

    class SessionModel(ModelProvider):
        async def generate_async(self, messages, tools=None, chunks=None):
            return ModelResponse(content="new response")

    persistence = SessionPersistence()
    runner = Runner(RunnerOptions(model_provider=host_model(SessionModel()), persistence=persistence))
    result = await runner.run_async(
        RunnerRunRequest(agent_name="session-agent", system_prompt="Be helpful", user_prompt="current turn", session_id="session-run", history=[ChatMessage(role="user", content="caller-supplied context")]),
    )

    assert result.content == "new response"
    saved_contents = [message["content"] for message in persistence.messages]
    assert "earlier turn" not in saved_contents
    assert "caller-supplied context" in saved_contents
    assert "current turn" in saved_contents
    assert "new response" in saved_contents


@pytest.mark.asyncio
async def test_compacted_session_persists_current_turn_and_tool_result():
    from ish import ToolCall, tool
    from ish.integrations.models import ModelProvider
    from ish.primitives.runner import Runner
    from ish.primitives.types import ChatMessage

    class SessionPersistence:
        def __init__(self):
            self.messages = []
            self.spans = []

        async def get_session_history(self, request):
            session_id = request.session_id
            history = []
            for index in range(10):
                history.extend(
                    [
                        ChatMessage(role="user", content=f"prior user {index}"),
                        ChatMessage(role="assistant", content=f"prior answer {index}"),
                    ]
                )
            return history

        async def save_session_message(self, request):
            kwargs = dict(request)
            self.messages.append(kwargs)

        async def log_span(self, request):
            fields = dict(request)
            context = SimpleNamespace(**fields)  # Rust calls each hook with keyword fields
            self.spans.append(context)

    class ToolModel(ModelProvider):
        async def generate_async(self, messages, tools=None, chunks=None):
            if any(message.role == "tool" for message in messages):
                return ModelResponse(content="finished after tool")
            return ModelResponse(
                tool_calls=[ToolCall(name="echo_value", arguments={"value": "hello"})]
            )

    @tool(name='echo_value', description='Test helper for echo_value.')
    def echo_value(value: str) -> str:
        return f"echoed {value}"

    persistence = SessionPersistence()
    runner = Runner(
        RunnerOptions(model_provider=host_model(ToolModel()), primitives={"echo_value": echo_value}, persistence=persistence, context_compaction=True, compaction_turn_threshold=4),
    )
    await runner.run_async(
        RunnerRunRequest(agent_name="compact-session-agent", system_prompt="Be helpful", user_prompt="current compacted turn", session_id="session-compacted"),
    )

    saved_contents = [message["content"] for message in persistence.messages]
    assert not any(
        content and content.startswith("prior ") for content in saved_contents
    )
    assert "current compacted turn" in saved_contents
    assert "echoed hello" in saved_contents
    assert "finished after tool" in saved_contents
    assert any(
        message["role"] == "assistant" and message["content"] == "finished after tool"
        for message in persistence.messages
    )
    span_types = [span.entity_name for span in persistence.spans]
    assert span_types.count("model_generate") == 2
    assert "echo_value" in span_types


@pytest.mark.asyncio
async def test_structured_output_repair_stays_in_rust_run_and_persistence():
    from ish.integrations.models import ModelProvider
    from ish.primitives.runner import Runner

    schema = {
        "type": "object",
        "properties": {"name": {"type": "string"}},
        "required": ["name"],
    }

    class Persistence:
        def __init__(self):
            self.spans = []
            self.messages = []
            self.ended = []

        async def start_trace(self, request):
            kwargs = dict(request)
            return None

        async def log_span(self, request):
            fields = dict(request)
            context = SimpleNamespace(**fields)  # Rust calls each hook with keyword fields
            self.spans.append(context)

        async def end_trace(self, request):
            kwargs = dict(request)
            self.ended.append(kwargs)

        async def save_session_message(self, request):
            kwargs = dict(request)
            self.messages.append(kwargs)

    class RepairModel(ModelProvider):
        def __init__(self):
            self.calls = []

        async def generate_async(self, messages, tools=None, chunks=None):
            self.calls.append(list(messages))
            if len(self.calls) == 1:
                return ModelResponse(
                    content='{"name": 7}', prompt_tokens=3, completion_tokens=2
                )
            return ModelResponse(
                content='{"name": "ISH"}', prompt_tokens=7, completion_tokens=3
            )

    persistence, model = Persistence(), RepairModel()
    runner = Runner(RunnerOptions(model_provider=host_model(model), persistence=persistence))
    result = await runner.run_async(
        RunnerRunRequest(agent_name="typed-agent", system_prompt="Return typed data", user_prompt="Give me a name", trace_id="typed-repair-trace", session_id="typed-repair-session", structured_output_schema=schema),
    )

    assert result.content == '{"name": "ISH"}'
    assert result.verification["structured_output_configured"] is True
    assert result.verification["structured_output_validated"] is True
    assert result.verification["status"] == "passed"
    assert result.total_tokens == 15
    assert len(model.calls) == 2
    assert any(
        message.role == "user"
        and message.content
        and "Validation errors" in message.content
        for message in model.calls[1]
    )
    model_spans = [
        span for span in persistence.spans if span.entity_name == "model_generate"
    ]
    assert len(model_spans) == 2
    assert [span.output_payload["usage"]["prompt_tokens"] for span in model_spans] == [
        3,
        7,
    ]
    saved_contents = [message["content"] for message in persistence.messages]
    assert '{"name": 7}' in saved_contents
    assert '{"name": "ISH"}' in saved_contents
    assert any(content and "Validation errors" in content for content in saved_contents)
    assert persistence.ended[0]["trace_id"] == "typed-repair-trace"


@pytest.mark.asyncio
async def test_structured_output_repair_exhaustion_is_an_error():
    from ish.integrations.models import ModelProvider
    from ish.primitives.runner import Runner

    schema = {
        "type": "object",
        "properties": {"name": {"type": "string"}},
        "required": ["name"],
    }

    class InvalidModel(ModelProvider):
        def __init__(self):
            self.calls = 0

        async def generate_async(self, messages, tools=None, chunks=None):
            self.calls += 1
            content = '{"name": 7}' if self.calls == 1 else "not JSON"
            return ModelResponse(content=content)

    model = InvalidModel()
    runner = Runner(RunnerOptions(model_provider=host_model(model)))
    with pytest.raises(RuntimeError, match="StructuredOutputValidationError"):
        await runner.run_async(
            RunnerRunRequest(agent_name="typed-agent", system_prompt="Return typed data", user_prompt="Give me a name", structured_output_schema=schema),
        )
    assert model.calls == 2


@pytest.mark.asyncio
async def test_concurrent_streams_keep_session_and_usage_state_isolated():
    import asyncio
    from ish.integrations.models import ModelProvider
    from ish.primitives.runner import Runner
    from ish.primitives.types import ChatMessage

    class StreamPersistence:
        def __init__(self):
            self.usages = {}
            self.sessions = {}

        async def start_trace(self, request):
            kwargs = dict(request)
            return None

        async def log_span(self, request):
            fields = dict(request)
            context = SimpleNamespace(**fields)  # Rust calls each hook with keyword fields
            if context.entity_name == "model_generate":
                self.usages[context.trace_id] = context.output_payload["usage"]

        async def end_trace(self, request):
            kwargs = dict(request)
            return None

        async def get_session_history(self, request):
            session_id = request.session_id
            await asyncio.sleep((int(session_id.split("-")[1]) % 5) / 10000)
            return [ChatMessage(role="user", content=f"prior-{session_id}")]

        async def save_session_message(self, request):
            kwargs = dict(request)
            self.sessions.setdefault(kwargs["session_id"], []).append(kwargs)

    class StreamModel(ModelProvider):
        async def generate_async(self, messages, tools=None, chunks=None):
            user = next(
                message.content
                for message in reversed(messages)
                if message.role == "user"
            )
            run_id = int(user.split("-")[-1])
            await asyncio.sleep((run_id % 7) / 10000)
            return ModelResponse(
                content=f"reply-{run_id}",
                prompt_tokens=run_id + 1,
                completion_tokens=run_id + 2,
                provider="stream-fixture",
                model=f"model-{run_id}",
            )

    persistence = StreamPersistence()
    runner = Runner(RunnerOptions(model_provider=host_model(StreamModel()), persistence=persistence))

    async def consume(run_id):
        async for _ in runner.stream_async(
            RunnerRunRequest(agent_name=f"agent-{run_id}", system_prompt="Be helpful", user_prompt=f"request-{run_id}", trace_id=f"stream-{run_id}", session_id=f"session-{run_id}"),
        ):
            pass

    await asyncio.gather(*(consume(run_id) for run_id in range(32)))

    for run_id in range(32):
        usage = persistence.usages[f"stream-{run_id}"]
        assert usage["prompt_tokens"] == run_id + 1
        assert usage["completion_tokens"] == run_id + 2
        assert usage["model"] == f"model-{run_id}"
        saved = persistence.sessions[f"session-{run_id}"]
        assert not any(item["content"] == f"prior-session-{run_id}" for item in saved)
        assert any(item["content"] == f"request-{run_id}" for item in saved)
        assert any(item["content"] == f"reply-{run_id}" for item in saved)


@pytest.mark.asyncio
async def test_closing_stream_cancels_before_model_tool_dispatch():
    import asyncio
    import threading
    from ish.integrations.models import ModelProvider
    from ish.primitives.runner import Runner

    model_started = threading.Event()
    model_finished = threading.Event()
    tool_calls = []

    class CancellationPersistence:
        def __init__(self):
            self.ended = []
            self.finished = asyncio.Event()

        async def start_trace(self, request):
            kwargs = dict(request)
            return None

        async def end_trace(self, request):
            kwargs = dict(request)
            self.ended.append(kwargs)
            self.finished.set()

    @tool(name='side_effect', description='Test helper for side_effect.')
    def side_effect() -> str:
        tool_calls.append("called")
        return "should not run after stream close"

    class SlowStreamingModel(ModelProvider):
        async def generate_async(self, messages, tools=None, chunks=None):
            model_started.set()
            if chunks:
                chunks.send("started")
            await asyncio.sleep(0.15)
            model_finished.set()
            return ModelResponse(
                content="late response",
                tool_calls=[ToolCall(name="side_effect", arguments={})],
            )

    persistence = CancellationPersistence()
    agent = Agent(request=AgentRequest(
        agent_name="cancel-agent",
        instructions="",
        model_provider=host_model(SlowStreamingModel()),
        tools=[side_effect],
        host_persistence=persistence,
    ))
    stream = agent.stream_async("cancel this stream")
    first_event = await asyncio.wait_for(anext(stream), timeout=2)
    assert first_event.event_type == "token"
    assert await asyncio.to_thread(model_started.wait, 2)

    await asyncio.wait_for(stream.close(), timeout=2)
    # Rust abandons the pending host model call when the run is cancelled: no tool runs after it.
    assert tool_calls == []
    await asyncio.wait_for(persistence.finished.wait(), 2)
    assert len(persistence.ended) == 1
    assert persistence.ended[0]["error"].startswith("StreamCancelled:")


@pytest.mark.asyncio
async def test_parent_task_cancellation_closes_agent_stream_and_marks_trace():
    import asyncio
    import threading
    from ish.integrations.models import ModelProvider

    model_started = threading.Event()
    model_finished = threading.Event()
    tool_calls = []

    class CancellationPersistence:
        def __init__(self):
            self.ended = []
            self.finished = asyncio.Event()

        async def start_trace(self, request):
            kwargs = dict(request)
            return None

        async def end_trace(self, request):
            kwargs = dict(request)
            self.ended.append(kwargs)
            self.finished.set()

    @tool(name='side_effect', description='Test helper for side_effect.')
    def side_effect() -> str:
        tool_calls.append("called")
        return "should not run after parent cancellation"

    class SlowStreamingModel(ModelProvider):
        async def generate_async(self, messages, tools=None, chunks=None):
            model_started.set()
            if chunks:
                chunks.send("started")
            await asyncio.sleep(0.15)
            model_finished.set()
            return ModelResponse(
                content="late response",
                tool_calls=[ToolCall(name="side_effect", arguments={})],
            )

    persistence = CancellationPersistence()
    agent = Agent(request=AgentRequest(
        agent_name="parent-cancel-agent",
        model_provider=host_model(SlowStreamingModel()),
        tools=[side_effect],
        host_persistence=persistence,
    ))

    async def consume():
        async for _event in agent.stream_async("cancel through parent task"):
            await asyncio.sleep(10)

    task = asyncio.create_task(consume())
    assert await asyncio.to_thread(model_started.wait, 2)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task

    # Rust abandons the pending host model call when the run is cancelled: no tool runs after it.
    assert tool_calls == []
    await asyncio.wait_for(persistence.finished.wait(), 2)
    assert len(persistence.ended) == 1
    assert persistence.ended[0]["error"].startswith("StreamCancelled:")


@pytest.mark.asyncio
async def test_deterministic_tool_sorting_and_prefix_invariance():
    """Verify tool schemas are deterministically sorted by name to guarantee KV cache prefix invariance."""

    @tool(name='zebra_tool', description='Test helper for zebra_tool.')
    async def zebra_tool() -> str:
        return "zebra"

    @tool(name='alpha_tool', description='Test helper for alpha_tool.')
    async def alpha_tool() -> str:
        return "alpha"

    @tool(name='beta_tool', description='Test helper for beta_tool.')
    async def beta_tool() -> str:
        return "beta"

    agent = host_of(Agent(request=AgentRequest(
        agent_name="sort_tester",
        model_provider=host_model(MockModel([ModelResponse(content="done")])),
        tools=[zebra_tool, alpha_tool, beta_tool],
    )))

    schemas = agent.runner._get_active_tool_schemas()
    names = [s["function"]["name"] for s in schemas]
    assert names == ["alpha_tool", "beta_tool", "zebra_tool"]


@pytest.mark.asyncio
async def test_phase4_schema_validated_tool_normalization():
    import json

    executed_items = []

    @tool(unfoldable=True, name='fetch_price', description='Test helper for fetch_price.')
    def fetch_price(ticker: str) -> str:
        executed_items.append(ticker)
        return f"{ticker}: $100.00"

    mock = MockModel(
        [
            ModelResponse(
                content="Fetching prices",
                tool_calls=[
                    ToolCall(
                        name="fetch_price",
                        arguments={"ticker": ["AAPL", "GOOGL", "MSFT"]},
                    )
                ],
            ),
            ModelResponse(content="Done", tool_calls=[]),
        ]
    )

    agent = Agent(request=AgentRequest(agent_name="stock_bot", model_provider=host_model(mock), tools=[fetch_price]))
    res = await agent.run_async("Get prices")
    assert executed_items == ["AAPL", "GOOGL", "MSFT"]
    assert res.content == "Done"

    # Verify tool response in history is composite structured JSON
    tool_obs = [m for m in res.history if m.role == "tool"][0]
    comp = json.loads(tool_obs.content)
    assert comp["unfolded"] is True
    assert comp["total_calls"] == 3
    assert comp["successful_calls"] == 3
    assert comp["results"][0]["child_call_id"].endswith("_0")
    assert comp["results"][1]["child_call_id"].endswith("_1")
    assert comp["results"][2]["child_call_id"].endswith("_2")


@pytest.mark.asyncio
async def test_python_tool_exception_in_a_fanout_child_is_recoverable():
    @tool(unfoldable=True, name='process', description='Test helper for process.')
    def process(value: str) -> str:
        if value == "bad":
            raise ValueError("cannot process bad value")
        return f"processed {value}"

    model = MockModel([
        ModelResponse(
            content="Processing values",
            tool_calls=[ToolCall(name="process", arguments={"value": ["bad", "good"]})],
        ),
        ModelResponse(content="Recovered", tool_calls=[]),
    ])
    result = await Agent(request=AgentRequest(agent_name="recoverable_fanout", model_provider=host_model(model), tools=[process])).run_async(
        "Process both values"
    )
    composite = json.loads(next(message.content for message in result.history if message.role == "tool"))
    assert composite["successful_calls"] == 1
    assert composite["failed_calls"] == 1
    assert composite["results"][0]["status"] == "error"
    assert "cannot process bad value" in composite["results"][0]["error"]
    assert composite["results"][1]["status"] == "success"
    assert result.content == "Recovered"


@pytest.mark.asyncio
async def test_phase4_empty_array_and_fan_out_boundaries():
    @tool(unfoldable=True, name='batch_worker', description='Test helper for batch_worker.')
    def batch_worker(data: str) -> str:
        return f"Processed {data}"

    # 1. Empty array rejection
    mock_empty = MockModel(
        [
            ModelResponse(
                content="Calling empty",
                tool_calls=[ToolCall(name="batch_worker", arguments={"data": []})],
            ),
        ]
    )
    agent_empty = Agent(request=AgentRequest(agent_name="empty_bot", model_provider=host_model(mock_empty), tools=[batch_worker]))
    with pytest.raises(RuntimeError) as empty_error:
        await agent_empty.run_async("Run empty")
    assert empty_error.value.args[0] == (
        "SchemaValidationError: Cannot unfold empty array argument for parameter "
        "'data' in tool 'batch_worker'"
    )

    # 2. Fan-out limit exceeded rejection
    mock_overflow = MockModel(
        [
            ModelResponse(
                content="Calling overflow",
                tool_calls=[
                    ToolCall(
                        name="batch_worker",
                        arguments={"data": [f"item_{i}" for i in range(35)]},
                    )
                ],
            ),
        ]
    )
    agent_overflow = Agent(request=AgentRequest(
        agent_name="overflow_bot", model_provider=host_model(mock_overflow), tools=[batch_worker]
    ))
    with pytest.raises(RuntimeError) as fan_out_error:
        await agent_overflow.run_async("Run overflow")
    assert fan_out_error.value.args[0] == (
        "FanOutLimitExceededError: Unfolded calls count (35) exceeds limit of 32"
    )


@pytest.mark.asyncio
async def test_phase4_multiple_unfold_arrays_require_explicit_strategy():
    @tool(unfoldable=True, name='pair_worker', description='Test helper for pair_worker.')
    def pair_worker(left: str, right: str) -> str:
        return f"{left}:{right}"

    model = MockModel(
        [
            ModelResponse(
                content="Calling pair worker",
                tool_calls=[
                    ToolCall(
                        name="pair_worker",
                        arguments={"left": ["a"], "right": ["b"]},
                    )
                ],
            ),
        ]
    )
    agent = Agent(request=AgentRequest(agent_name="invalid_unfold_strategy_bot", model_provider=host_model(model), tools=[pair_worker]))
    with pytest.raises(RuntimeError) as error:
        await agent.run_async("Run pair worker")
    assert error.value.args[0] == (
        "SchemaValidationError: Multiple array arguments detected for tool "
        "'pair_worker' without explicit combination strategy ('zip' or 'cartesian_product')"
    )


@pytest.mark.asyncio
async def test_stream_sends_the_same_agent_run_request_as_run():
    """stream() and stream_sse() take run()'s options and Rust applies them (3.20, 2.21): timeout, approved_actions and
    delegation are validated by Rust before the model is called, and each event is Rust's (no SDK default)."""
    model = MockModel([ModelResponse(content="streamed")])
    agent = host_of(Agent(request=AgentRequest(model_provider=host_model(model))))
    with pytest.raises(IshError, match="timeout must be a positive finite number"):
        [event async for event in with_request(agent, timeout=0).stream_async("hi")]
    with pytest.raises(IshError, match="approved_actions entries require a string name and object arguments"):
        [event async for event in with_request(agent, approved_actions=[{"name": "x", "arguments": []}]).stream_async("hi")]
    with pytest.raises(IshError, match="worker_id must be an integer"):
        [frame async for frame in with_request(agent, worker_id=1.5).stream_sse_async("hi")]
    assert model.call_history == []
    events = [event async for event in with_request(agent, timeout=5).stream_async("hi")]
    assert events[-1].event_type == "done" and events[-1].data["content"] == "streamed"
    assert agent.runner.last_history[-1].content == "streamed"


@pytest.mark.asyncio
async def test_runner_options_lifecycle_hook_is_called_by_every_run():
    from ish.primitives.runner import Runner

    events = []
    runner = Runner(RunnerOptions(model_provider=host_model(MockModel([ModelResponse(content="done")])),
                                  lifecycle=lambda event: events.append(event["event"])))
    result = await runner.run_async(RunnerRunRequest("lifecycle-runner", "", "go"))
    assert result.content == "done"
    assert events, "the runner's lifecycle hook was not called"
    runner.close()


def test_with_delegation_returns_a_scope_that_restores_the_previous_delegation():
    from ish import DelegationScope, delegation_from_context, with_delegation

    assert delegation_from_context() is None
    outer = with_delegation({"agent": "parent", "depth": 0})
    assert isinstance(outer, DelegationScope)
    with with_delegation({"agent": "child", "depth": 1}) as inner:
        assert isinstance(inner, DelegationScope)
        assert delegation_from_context() == {"agent": "child", "depth": 1}
    assert delegation_from_context() == {"agent": "parent", "depth": 0}
    outer.close()
    outer.close()  # later calls do nothing
    assert delegation_from_context() is None


def test_agent_request_constructor_takes_the_fields_and_the_host_options():
    hook = lambda event: None  # noqa: E731
    request = AgentRequest({"agent_name": "base", "max_turns": 2}, user_prompt="go", lifecycle=hook, policy_engine=hook,
                           extra={"custom": 1})
    assert request.agent_name == "base" and request.max_turns == 2 and request.user_prompt == "go"
    assert request.lifecycle is hook and request.policy_engine is hook and request.extra == {"custom": 1}
    assert "context" not in request  # an unset option is omitted (Rust owns the default)
