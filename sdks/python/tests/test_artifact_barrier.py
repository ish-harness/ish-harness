from ish import AgentRequest
from mock_model import host_model, host_of, with_request, MockModel
import os
import pytest
from ish import Agent, tool, ModelResponse, ToolCall, PersistenceStore


@pytest.mark.asyncio
async def test_artifact_barrier_disabled_terminates_immediately(tmp_path):
    target_file = str(tmp_path / "output.json")
    mock_model = MockModel(
        [
            ModelResponse(content="Done without writing file.", tool_calls=[]),
        ]
    )

    agent = Agent(request=AgentRequest(
        agent_name="test_agent",
        model_provider=host_model(mock_model),
        artifact_barrier=False,
        expected_artifacts=[target_file],
        persistence_handle=PersistenceStore(path=str(tmp_path / "test.db")),
    ))

    result = await agent.run_async("Please write the file.")
    assert result.content == "Done without writing file."
    assert not os.path.exists(target_file)
    assert not any("[System Checklist Barrier]" in m.content for m in result.history)
    assert result.verification["status"] == "not_configured"


@pytest.mark.asyncio
async def test_artifact_barrier_passes_when_artifact_already_exists(tmp_path):
    target_file = str(tmp_path / "receipt.txt")
    with open(target_file, "w", encoding="utf-8", newline="") as f:
        f.write("existing content")

    mock_model = MockModel(
        [
            ModelResponse(content="I completed the report.", tool_calls=[]),
        ]
    )

    agent = Agent(request=AgentRequest(
        agent_name="test_agent",
        model_provider=host_model(mock_model),
        artifact_barrier=True,
        expected_artifacts=[target_file],
        persistence_handle=PersistenceStore(path=str(tmp_path / "test.db")),
    ))

    result = await agent.run_async("Finalize the task.")
    assert result.content == "I completed the report."
    assert not any("[System Checklist Barrier]" in m.content for m in result.history)
    assert result.verification["status"] == "passed"
    assert result.verification["expected_artifacts"] == [target_file]
    assert result.verification["missing_artifacts"] == []


@pytest.mark.asyncio
async def test_artifact_barrier_self_heals_missing_artifact(tmp_path):
    target_file = str(tmp_path / "manifest.json")

    @tool(name='write_manifest', description='Write content to manifest.json.')
    def write_manifest(content: str) -> str:
        """Write content to manifest.json."""
        with open(target_file, "w", encoding="utf-8", newline="") as f:
            f.write(content)
        return "written"

    # Turn 1: Model prematurely terminates with content and no tool calls.
    # Turn 2: Barrier intercepts, injects checklist prompt. Model calls write_manifest.
    # Turn 3: Model completes task after file exists.
    mock_model = MockModel(
        [
            ModelResponse(content="Prematurely done.", tool_calls=[]),
            ModelResponse(
                content="Writing required manifest file.",
                tool_calls=[
                    ToolCall(
                        name="write_manifest", arguments={"content": '{"status": "ok"}'}
                    )
                ],
            ),
            ModelResponse(content="All artifacts created successfully.", tool_calls=[]),
        ]
    )

    agent = Agent(request=AgentRequest(
        agent_name="writer_agent",
        model_provider=host_model(mock_model),
        tools=[write_manifest],
        artifact_barrier=True,
        expected_artifacts=[target_file],
        persistence_handle=PersistenceStore(path=str(tmp_path / "test.db")),
    ))

    result = await agent.run_async("Generate the manifest.")
    assert os.path.exists(target_file)
    assert result.content == "All artifacts created successfully."
    assert result.verification["status"] == "passed"

    # Check history contains the system checklist barrier prompt
    barrier_messages = [
        m for m in result.history if "[System Checklist Barrier]" in m.content
    ]
    assert len(barrier_messages) == 1
    assert "manifest.json" in barrier_messages[0].content


@pytest.mark.asyncio
async def test_artifact_barrier_bounded_retries_prevent_infinite_loop(tmp_path):
    missing_file = str(tmp_path / "uncreated.txt")

    # Model stubbornly says it is done without writing the file
    mock_model = MockModel(
        [
            ModelResponse(content="Turn 0: Done.", tool_calls=[]),
            ModelResponse(content="Turn 1: Still claiming done.", tool_calls=[]),
            ModelResponse(content="Turn 2: Final stubborn response.", tool_calls=[]),
        ]
    )

    agent = Agent(request=AgentRequest(
        agent_name="stubborn_agent",
        model_provider=host_model(mock_model),
        artifact_barrier=True,
        expected_artifacts=[missing_file],
        max_artifact_retries=2,
        persistence_handle=PersistenceStore(path=str(tmp_path / "test.db")),
    ))

    result = await agent.run_async("Write uncreated.txt")
    assert result.content == "Turn 2: Final stubborn response."
    assert not os.path.exists(missing_file)
    assert result.verification["status"] == "incomplete"
    assert result.verification["missing_artifacts"] == [missing_file]

    # Barrier triggered exactly 2 times (bounded by max_artifact_retries=2)
    barrier_messages = [
        m for m in result.history if "[System Checklist Barrier]" in m.content
    ]
    assert len(barrier_messages) == 2


@pytest.mark.asyncio
async def test_artifact_barrier_per_run_override(tmp_path):
    dynamic_file = str(tmp_path / "dynamic_log.txt")

    @tool(name='create_log', description='Test helper for create_log.')
    def create_log(msg: str) -> str:
        with open(dynamic_file, "w", encoding="utf-8", newline="") as f:
            f.write(msg)
        return "created"

    mock_model = MockModel(
        [
            ModelResponse(content="I think I'm finished.", tool_calls=[]),
            ModelResponse(
                content="Creating log now.",
                tool_calls=[
                    ToolCall(name="create_log", arguments={"msg": "log entry"})
                ],
            ),
            ModelResponse(content="Finished with log.", tool_calls=[]),
        ]
    )

    # Agent initialized without barrier, but enabled dynamically in run()
    agent = Agent(request=AgentRequest(
        agent_name="override_agent",
        model_provider=host_model(mock_model),
        tools=[create_log],
        artifact_barrier=False,
        persistence_handle=PersistenceStore(path=str(tmp_path / "test.db")),
    ))

    result = await with_request(agent, expected_artifacts=[dynamic_file], artifact_barrier=True).run_async("Run task")
    assert os.path.exists(dynamic_file)
    assert result.content == "Finished with log."


@pytest.mark.asyncio
async def test_artifact_barrier_streaming_support(tmp_path):
    stream_file = str(tmp_path / "streamed_artifact.csv")

    @tool(name='save_csv', description='Test helper for save_csv.')
    def save_csv(content: str) -> str:
        with open(stream_file, "w", encoding="utf-8", newline="") as f:
            f.write(content)
        return "saved"

    mock_model = MockModel(
        [
            ModelResponse(content="Initial stream complete.", tool_calls=[]),
            ModelResponse(
                content="Saving CSV file.",
                tool_calls=[ToolCall(name="save_csv", arguments={"content": "a,b,c"})],
            ),
            ModelResponse(content="Stream ended with file.", tool_calls=[]),
        ]
    )

    agent = host_of(Agent(request=AgentRequest(
        agent_name="stream_agent",
        model_provider=host_model(mock_model),
        tools=[save_csv],
        artifact_barrier=True,
        expected_artifacts=[stream_file],
        persistence_handle=PersistenceStore(path=str(tmp_path / "test.db")),
    )))

    events = []
    async for ev in agent.stream_async("Stream with artifact"):
        events.append(ev)

    assert os.path.exists(stream_file)
    final_content = agent.runner.last_history[-1].content
    assert final_content == "Stream ended with file."
