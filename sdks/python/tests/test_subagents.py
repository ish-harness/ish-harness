import json
import pytest
from ish import (
    Agent,
    Context,
    SubagentDefinition,
    tool,
    MockModel,
    ModelResponse,
    SQLiteLogger,
    ToolCall,
)
from ish.primitives.types import (
    CircularDelegationError,
    RecursionDepthExceededError,
    current_agent_chain,
    current_agent_depth,
)


@pytest.mark.parametrize(
    "kwargs, message",
    [
        ({"name": "reviewer", "max_turns": 0}, "max_turns must be a positive integer"),
        ({"name": "reviewer", "max_turns": True}, "max_turns must be a positive integer"),
        ({"name": "reviewer", "max_depth": -1}, "max_depth must be a non-negative integer"),
        ({"name": "reviewer", "max_depth": False}, "max_depth must be a non-negative integer"),
        ({"name": "   "}, "non-empty name"),
        ({"name": "reviewer", "return_direct": "yes"}, "return_direct must be a boolean"),
    ],
)
def test_portable_subagent_definition_validation_is_owned_by_rust(kwargs, message):
    definition = SubagentDefinition(**kwargs)
    # Constructing the Python DTO only stores the descriptor. Rust validates
    # it when the runner builds the portable dispatcher for an actual run.
    agent = Agent(
        name="invalid-subagent-parent",
        model=MockModel([]),
        subagents=[definition],
    )
    with pytest.raises((RuntimeError, ValueError), match=message):
        import asyncio

        asyncio.run(agent.run("trigger dispatcher validation"))


def test_portable_subagent_definition_preserves_invalid_return_direct_value():
    definition = SubagentDefinition(name="reviewer", return_direct="yes")
    assert definition.to_dict()["return_direct"] == "yes"


def test_portable_subagent_definition_serializes_child_model_configuration():
    definition = SubagentDefinition(
        name="reviewer", model={"provider": "anthropic", "model": "claude-sonnet"}
    )
    assert definition.to_dict()["model"] == {
        "provider": "anthropic",
        "model": "claude-sonnet",
    }
    assert "return_direct" not in definition.to_dict()


def test_portable_subagent_definition_allows_rust_model_string_form():
    definition = SubagentDefinition(name="reviewer", model="gpt-4o-mini")
    assert definition.to_dict()["model"] == "gpt-4o-mini"


@pytest.mark.asyncio
async def test_portable_subagent_definition_runs_through_shared_rust_dispatch():
    model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "reviewer",
                            "prompt": "Review invoice",
                        },
                    )
                ],
            ),
            ModelResponse(content="Child reviewed invoice.", tool_calls=[]),
            ModelResponse(content="Parent received the review.", tool_calls=[]),
        ]
    )
    agent = Agent(
        name="portable-parent",
        model=model,
        subagents=[
            SubagentDefinition(
                name="reviewer",
                description="Review invoices",
                instructions="Check totals.",
                tools=[],
            )
        ],
    )
    assert "task" not in agent.primitives
    result = await agent.run("Review the invoice")
    assert result.content == "Parent received the review."


@pytest.mark.asyncio
async def test_python_agent_child_return_direct_compatibility_is_preserved():
    child_model = MockModel([ModelResponse(content="Child answer.", tool_calls=[])])
    child = Agent(name="legacy_child", model=child_model, return_direct=True)
    parent_model = MockModel(
        [
            ModelResponse(
                content=None,
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "legacy_child",
                            "prompt": "Answer directly",
                        },
                    )
                ],
            )
        ]
    )
    parent = Agent(name="legacy_parent", model=parent_model, subagents=[child])

    result = await parent.run("Delegate and return the child answer.")

    assert result.content == "Child answer."
    assert len(parent_model.call_history) == 1
    assert len(child_model.call_history) == 1


@tool
async def multiply(a: int, b: int) -> int:
    """Multiply numbers."""
    return a * b


@pytest.mark.asyncio
async def test_subagent_delegation(tmp_path):
    db_file = str(tmp_path / "subagent_traces.db")
    logger = SQLiteLogger(db_path=db_file)

    # Subagent model setup: performs calculation
    subagent_model = MockModel(
        [
            ModelResponse(
                content="Calculating 6 * 7",
                tool_calls=[ToolCall(name="multiply", arguments={"a": 6, "b": 7})],
            ),
            ModelResponse(content="42", tool_calls=[]),
        ]
    )

    sub_bot = Agent(
        name="math_specialist",
        model=subagent_model,
        tools=[multiply],
        persistence=logger,
    )

    # Parent agent model setup: calls the math_specialist subagent
    parent_model = MockModel(
        [
            ModelResponse(
                content="Delegating to math specialist.",
                tool_calls=[
                    ToolCall(
                        name="math_specialist", arguments={"task": "What is 6 * 7?"}
                    )
                ],
            ),
            ModelResponse(content="The specialist calculated 42.", tool_calls=[]),
        ]
    )

    parent_bot = Agent(
        name="lead_coordinator",
        model=parent_model,
        subagents=[sub_bot],
        persistence=logger,
    )

    result = await parent_bot.run("Compute 6 times 7 using specialist.")
    assert "42" in result.content

    # Inspect traces
    traces = await logger.list_traces()
    # There should be 2 traces: parent run and subagent run
    assert len(traces) == 2
    agent_names = {t["agent_name"] for t in traces}
    assert "lead_coordinator" in agent_names
    assert "math_specialist" in agent_names


@pytest.mark.asyncio
async def test_subagent_task_schema_and_prompt_assembly():
    sub_model = MockModel(
        [
            ModelResponse(content="Analyzed successfully.", tool_calls=[]),
        ]
    )
    sub_agent = Agent(
        name="data_analyzer",
        instructions="Analyze data and return summary.",
        model=sub_model,
    )

    lead_agent = Agent(
        name="lead_analyst",
        instructions="Coordinate analysis pipeline.",
        model=MockModel([]),
        subagents=[sub_agent],
    )

    # 1. Task tool exists with rich description listing subagents
    assert "task" in lead_agent.primitives
    task_prim = lead_agent.primitives["task"]
    schema = task_prim.to_openai_tool()
    assert "data_analyzer" in schema["function"]["description"]
    assert "subagent_name" in schema["function"]["parameters"]["properties"]
    assert "context" in schema["function"]["parameters"]["properties"]
    assert "extra" not in schema["function"]["parameters"]["properties"]
    assert schema["function"]["parameters"]["required"] == ["subagent_name", "prompt"]
    assert task_prim.parameters_schema["additionalProperties"] is False

    # 2. System prompt assembly includes subagent directory
    instructions = lead_agent._assemble_instructions()
    assert "### Available Subagents" in instructions
    assert "data_analyzer" in instructions

    # 3. Execution works via standard schema
    res = await task_prim(
        subagent_name="data_analyzer", prompt="Summarize", context="raw content 123"
    )
    assert "Analyzed successfully" in res

    # 4. Execution works via alternate schema keys (subagent_type, description)
    sub_model.queue_response(
        ModelResponse(content="Alternate key success.", tool_calls=[])
    )
    res2 = await task_prim(subagent_type="data_analyzer", description="Check numbers")
    assert "Alternate key success" in res2


@pytest.mark.asyncio
async def test_guaranteed_source_data_delivery_without_dumping():
    raw_doc = "[00:01] SPEAKER_A: Exact verbatim record line 1.\n[00:02] SPEAKER_B: Exact verbatim record line 2."

    @tool
    async def fetch_records() -> str:
        """Fetch raw source records."""
        return raw_doc

    sub_a_model = MockModel(
        [
            ModelResponse(content="SUBAGENT_A_SECRET_OUTPUT", tool_calls=[]),
        ]
    )
    sub_a = Agent(name="specialist_a", instructions="Specialist A", model=sub_a_model)

    sub_b_model = MockModel(
        [
            ModelResponse(content="SUBAGENT_B_DONE", tool_calls=[]),
        ]
    )
    sub_b = Agent(name="specialist_b", instructions="Specialist B", model=sub_b_model)

    # Parent calls fetch_records first, then specialist_a, then specialist_b (omitting raw_doc in prompt!)
    parent_model = MockModel(
        [
            ModelResponse(
                content="Fetching records first.",
                tool_calls=[ToolCall(name="fetch_records", arguments={})],
            ),
            ModelResponse(
                content="Delegating to specialist A.",
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "specialist_a",
                            "prompt": "Analyze part A",
                        },
                    )
                ],
            ),
            ModelResponse(
                content="Delegating to specialist B with only a short instruction.",
                tool_calls=[
                    ToolCall(
                        name="specialist_b", arguments={"task": "Evaluate compliance"}
                    )
                ],
            ),
            ModelResponse(content="All done.", tool_calls=[]),
        ]
    )

    ctx = Context()
    parent = Agent(
        name="orchestrator",
        instructions="PARENT_SECRET_SYSTEM_PROMPT",
        model=parent_model,
        tools=[fetch_records],
        subagents=[sub_a, sub_b],
        context=ctx,
    )

    await parent.run("USER_SECRET_CONVERSATION_PROMPT")

    # Verify Context automatically captured source tool output
    assert parent.context is ctx
    assert parent.context.get("fetch_records") == raw_doc

    # Verify both sub_a (via task) and sub_b (via direct Subagent call) received the exact verbatim raw_doc
    sub_a_user_msg = sub_a.last_history[-2].content
    sub_b_user_msg = sub_b.last_history[-2].content
    assert raw_doc in sub_a_user_msg
    assert raw_doc in sub_b_user_msg

    # Verify NO dumping of parent chat history, parent system prompt, or sibling subagent outputs
    assert "USER_SECRET_CONVERSATION_PROMPT" not in sub_b_user_msg
    assert "PARENT_SECRET_SYSTEM_PROMPT" not in sub_b_user_msg
    assert "SUBAGENT_A_SECRET_OUTPUT" not in sub_b_user_msg


@pytest.mark.asyncio
async def test_subagent_source_data_reference_expansion():
    """Verifies that subagents can pass '$SOURCE_DATA' to tools without re-serializing large source payloads."""
    raw_doc = "FULL_VERBATIM_SOURCE_DOCUMENT_CONTENT_LINE_1\nFULL_VERBATIM_SOURCE_DOCUMENT_CONTENT_LINE_2"
    received_inputs: list[str] = []

    @tool
    async def load_document() -> str:
        """Load source document."""
        return raw_doc

    @tool
    async def parse_entities(text: str) -> str:
        """Parse entities from text."""
        received_inputs.append(text)
        return "entities_ok"

    sub_model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(name="parse_entities", arguments={"text": "$SOURCE_DATA"})
                ],
            ),
            ModelResponse(content="Parsed successfully.", tool_calls=[]),
        ]
    )
    sub = Agent(
        name="parser_sub",
        instructions="Parse entities.",
        model=sub_model,
        tools=[parse_entities],
    )

    parent_model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(name="load_document", arguments={}),
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "parser_sub",
                            "prompt": "Extract entities",
                        },
                    ),
                ],
            ),
            ModelResponse(content="Done.", tool_calls=[]),
        ]
    )
    parent = Agent(
        name="main_orchestrator",
        instructions="Orchestrate.",
        model=parent_model,
        tools=[load_document],
        subagents=[sub],
    )

    res = await parent.run("Run extraction")
    assert res.content == "Done."
    assert received_inputs == [raw_doc]


@pytest.mark.asyncio
async def test_data_handle_resolves_across_parent_subagent_boundary():
    """A child runner must resolve large payload handles stored by its parent."""
    raw_payload = "FULL_TELEMETRY_PAYLOAD:" + ("x" * 1600)
    received: list[str] = []

    @tool(name="fetch_telemetry")
    async def fetch_telemetry() -> str:
        return raw_payload

    @tool(name="inspect_telemetry")
    async def inspect_telemetry(payload: str) -> str:
        received.append(payload)
        return f"inspected {len(payload)} chars"

    class ParentModel:
        async def generate(self, messages, tools=None, on_chunk=None):
            tool_results = [m for m in messages if m.role == "tool"]
            if not tool_results:
                return ModelResponse(
                    tool_calls=[ToolCall(name="fetch_telemetry", arguments={})]
                )
            if len(tool_results) == 1:
                stored = json.loads(tool_results[0].content)
                handle = stored["handle"]
                assert handle.startswith("$DATA:")
                return ModelResponse(
                    tool_calls=[
                        ToolCall(
                            name="task",
                            arguments={
                                "subagent_name": "analyst",
                                "prompt": "Inspect the provided telemetry.",
                                "context": f"Telemetry handle: {handle}",
                            },
                        )
                    ]
                )
            return ModelResponse(content="delegated")

    class ChildModel:
        async def generate(self, messages, tools=None, on_chunk=None):
            user_msg = next(m.content for m in messages if m.role == "user")
            handle = user_msg.split("$DATA:", 1)[1].split()[0].rstrip("`.")
            return (
                ModelResponse(
                    tool_calls=[
                        ToolCall(
                            name="inspect_telemetry",
                            arguments={"payload": f"$DATA:{handle}"},
                        )
                    ]
                )
                if not any(m.role == "tool" for m in messages)
                else ModelResponse(content="done")
            )

    from ish import Agent

    child = Agent(name="analyst", model=ChildModel(), tools=[inspect_telemetry])
    parent = Agent(
        name="coordinator",
        model=ParentModel(),
        tools=[fetch_telemetry],
        subagents=[child],
        auto_virtualize=True,
        virtualize_threshold=600,
    )

    result = await parent.run("Fetch and delegate telemetry analysis")
    assert result.content == "delegated"
    assert received == [raw_payload]


@pytest.mark.asyncio
async def test_50_concurrent_subagents_source_data_isolation_and_immutability():
    """Stress-tests 50 concurrent subagent executions reading/writing overlapping $SOURCE_DATA handles on shared instances."""
    import asyncio
    from types import MappingProxyType
    from ish.integrations.models import ModelProvider

    num_workers = 50
    verified_records: dict[int, tuple[str, str]] = {}
    immutability_checks: list[bool] = []

    @tool
    async def fetch_source_payload(worker_id: int) -> str:
        """Fetch worker-specific source payload with async interleaving."""
        await asyncio.sleep((worker_id % 7) * 0.001)
        return f"VERBATIM_SOURCE_PAYLOAD_WORKER_{worker_id:02d}_" + ("X" * 128)

    @tool
    async def local_transform(worker_id: int) -> str:
        """Produce a subagent-local source_data entry under concurrent load."""
        await asyncio.sleep(((num_workers - worker_id) % 7) * 0.001)
        return f"LOCAL_ENRICHED_STATE_WORKER_{worker_id:02d}"

    @tool
    async def verify_registers(
        worker_id: int, inherited_payload: str, local_payload: str
    ) -> str:
        """Verify dereferenced $SOURCE_DATA pointers and register immutability."""
        # Confirm both registers are frozen MappingProxyType snapshots
        inh_reg = shared_specialist.runner.inherited_source_data
        loc_reg = shared_specialist.runner.source_data
        assert isinstance(inh_reg, MappingProxyType)
        assert isinstance(loc_reg, MappingProxyType)

        try:
            inh_reg["fetch_source_payload"] = "RACE_OVERWRITE"  # type: ignore[index]
            immutability_checks.append(False)
        except TypeError:
            immutability_checks.append(True)

        try:
            loc_reg["local_transform"] = "RACE_OVERWRITE"  # type: ignore[index]
            immutability_checks.append(False)
        except TypeError:
            immutability_checks.append(True)

        await asyncio.sleep((worker_id % 5) * 0.001)
        verified_records[worker_id] = (inherited_payload, local_payload)
        return f"verified_{worker_id}"

    class ConcurrentSpecialistModel(ModelProvider):
        async def generate(self, messages, tools=None, on_chunk=None) -> ModelResponse:
            user_text = next((m.content for m in messages if m.role == "user"), "")
            # Extract worker_id from prompt "WORKER_ID=<id>"
            marker = "WORKER_ID="
            idx = user_text.index(marker) + len(marker)
            wid = int(user_text[idx:].split()[0])

            tool_msgs = [m for m in messages if m.role == "tool"]
            if len(tool_msgs) == 0:
                return ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(name="local_transform", arguments={"worker_id": wid})
                    ],
                )
            if len(tool_msgs) == 1:
                return ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(
                            name="verify_registers",
                            arguments={
                                "worker_id": wid,
                                "inherited_payload": "$SOURCE_DATA:fetch_source_payload",
                                "local_payload": "$SOURCE_DATA",
                            },
                        )
                    ],
                )
            return ModelResponse(content=f"specialist_done_{wid}", tool_calls=[])

    class ConcurrentOrchestratorModel(ModelProvider):
        async def generate(self, messages, tools=None, on_chunk=None) -> ModelResponse:
            user_text = next((m.content for m in messages if m.role == "user"), "")
            wid = int(user_text.split("WORKER_ID=")[1].split()[0])
            tool_msgs = [m for m in messages if m.role == "tool"]
            if len(tool_msgs) == 0:
                return ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(
                            name="fetch_source_payload", arguments={"worker_id": wid}
                        ),
                        ToolCall(
                            name="task",
                            arguments={
                                "subagent_name": "shared_specialist",
                                "prompt": f"WORKER_ID={wid} process payload",
                            },
                        ),
                    ],
                )
            return ModelResponse(content=f"orchestrator_done_{wid}", tool_calls=[])

    shared_specialist = Agent(
        name="shared_specialist",
        instructions="Concurrent specialist.",
        model=ConcurrentSpecialistModel(),
        tools=[local_transform, verify_registers],
    )

    shared_orchestrator = Agent(
        name="shared_orchestrator",
        instructions="Concurrent orchestrator.",
        model=ConcurrentOrchestratorModel(),
        tools=[fetch_source_payload],
        subagents=[shared_specialist],
    )

    results = await asyncio.gather(
        *(
            shared_orchestrator.run(f"WORKER_ID={i} start", worker_id=i)
            for i in range(num_workers)
        )
    )

    assert len(results) == num_workers
    assert len(verified_records) == num_workers, [
        [
            (message.name, message.content)
            for message in result.history
            if message.role == "tool"
        ]
        for result in results[:3]
    ]
    assert len(immutability_checks) == num_workers * 2
    assert all(immutability_checks)
    for i in range(num_workers):
        assert results[i].content == f"orchestrator_done_{i}"
        expected_inherited = f"VERBATIM_SOURCE_PAYLOAD_WORKER_{i:02d}_" + ("X" * 128)
        expected_local = f"LOCAL_ENRICHED_STATE_WORKER_{i:02d}"
        assert verified_records[i] == (expected_inherited, expected_local)


@pytest.mark.asyncio
async def test_same_worker_concurrent_delegation_inherits_invocation_registers():
    import asyncio
    from ish.integrations.models import ModelProvider

    parent_barrier = asyncio.Barrier(2)
    verified = []

    @tool
    def produce(value: str) -> str:
        return value

    @tool
    def inspect_inherited(payload: str) -> str:
        inherited_value = specialist.runner.inherited_source_data.get("produce")
        verified.append((payload, inherited_value))
        return payload

    class SpecialistModel(ModelProvider):
        async def generate(self, messages, tools=None, on_chunk=None):
            user_text = next(
                message.content for message in messages if message.role == "user"
            )
            value = user_text.split("RUN=")[1].split()[0]
            tool_messages = [message for message in messages if message.role == "tool"]
            if not tool_messages:
                return ModelResponse(
                    tool_calls=[
                        ToolCall(
                            name="inspect_inherited",
                            arguments={"payload": "$SOURCE_DATA:produce"},
                        )
                    ]
                )
            return ModelResponse(content=f"checked {value}")

    class ParentModel(ModelProvider):
        async def generate(self, messages, tools=None, on_chunk=None):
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
                await parent_barrier.wait()
                return ModelResponse(
                    tool_calls=[
                        ToolCall(
                            name="task",
                            arguments={
                                "subagent_name": "specialist",
                                "prompt": f"WORKER_ID=19 RUN={value} inspect",
                            },
                        )
                    ]
                )
            return ModelResponse(content=f"done {value}")

    specialist = Agent(
        name="specialist", model=SpecialistModel(), tools=[inspect_inherited]
    )
    parent = Agent(
        name="parent", model=ParentModel(), tools=[produce], subagents=[specialist]
    )
    results = await asyncio.gather(
        parent.run("WORKER_ID=19 RUN=alpha begin", worker_id=19),
        parent.run("WORKER_ID=19 RUN=beta begin", worker_id=19),
    )

    assert [result.content for result in results] == ["done alpha", "done beta"]
    assert sorted(verified) == [("alpha", "alpha"), ("beta", "beta")]


@pytest.mark.asyncio
async def test_agent_run_and_stream_forward_explicit_worker_id():
    from ish.primitives.agent import Agent
    from ish.primitives.types import AgentResult, StreamEvent

    agent = Agent(name="worker-forwarding", model=object())
    captured = {}

    async def run_stub(**kwargs):
        captured["run"] = kwargs
        return AgentResult(trace_id="trace", content="done", history=[])

    async def stream_stub(**kwargs):
        captured["stream"] = kwargs
        yield StreamEvent(event_type="done", data={})

    agent.runner.run = run_stub
    agent.runner.stream = stream_stub

    await agent.run("ordinary prompt", worker_id=41)
    events = [event async for event in agent.stream("ordinary prompt", worker_id=42)]

    assert captured["run"]["worker_id"] == 41
    assert captured["stream"]["worker_id"] == 42
    assert len(events) == 1


@pytest.mark.asyncio
async def test_zero_copy_subagent_prompt_elision():
    """Verifies that subagents referencing $SOURCE_DATA do not receive raw payload dumps in their prompt text."""
    large_payload = "MASSIVE_PAYLOAD_" * 500

    @tool
    async def process_payload(data: str) -> str:
        return f"processed_{len(data)}_chars"

    sub_model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="process_payload", arguments={"data": "$SOURCE_DATA:doc"}
                    )
                ],
            ),
            ModelResponse(content="Done processing.", tool_calls=[]),
        ]
    )

    sub = Agent(
        name="zero_copy_worker",
        instructions="Work on data using $SOURCE_DATA:doc.",
        model=sub_model,
        tools=[process_payload],
    )

    parent_model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "zero_copy_worker",
                            "prompt": "Process data with data='$SOURCE_DATA:doc'",
                        },
                    )
                ],
            ),
            ModelResponse(content="All done.", tool_calls=[]),
        ]
    )

    ctx = Context({"doc": large_payload})
    parent = Agent(
        name="lead",
        model=parent_model,
        subagents=[sub],
        context=ctx,
    )

    res = await parent.run("Execute task")
    assert res.content == "All done."

    # Subagent user prompt should NOT have the massive payload text dumped into it
    sub_user_msg = next(m.content for m in sub.last_history if m.role == "user")
    assert large_payload not in sub_user_msg
    assert "$SOURCE_DATA:doc" in sub_user_msg

    # But the tool received the fully expanded massive payload via the data plane
    tool_spans = [s for s in sub.runner.current_history if s.role == "tool"]
    assert f"processed_{len(large_payload)}_chars" in tool_spans[0].content


@pytest.mark.asyncio
async def test_recursion_and_cycle_guard_decisions_are_rust_backed():
    cyclical = Agent(name="parent", model=MockModel([]), max_depth=5)
    depth_limited = Agent(name="child", model=MockModel([]), max_depth=1)

    chain_token = current_agent_chain.set(("parent", "worker"))
    depth_token = current_agent_depth.set(1)
    try:
        with pytest.raises(CircularDelegationError) as cycle:
            async with cyclical._depth_guard():
                pytest.fail("cycle guard should reject before entering the subagent")
        assert cycle.value.chain == ("parent", "worker")

        with pytest.raises(RecursionDepthExceededError) as depth:
            async with depth_limited._depth_guard():
                pytest.fail("depth guard should reject before entering the subagent")
        assert depth.value.depth == 2
        assert depth.value.max_depth == 1
        assert depth.value.chain == ("parent", "worker", "child")
    finally:
        current_agent_depth.reset(depth_token)
        current_agent_chain.reset(chain_token)
