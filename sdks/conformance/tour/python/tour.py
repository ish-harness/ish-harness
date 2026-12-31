"""Every public symbol of the proposed ish API in one script (Python)."""
import asyncio
import base64
import dataclasses
import enum
import io
import json
import sys

from ish import (
    A2aRouter, Agent, AgentRunResponse, AgentStream, AgentsMd, AguiEvent, AguiStream, ApprovalSession,
    AsyncSubagent, AsyncTool, BlobTable, Cancellation, CodeEvaluator, Context, ControlPlaneServer, CycleDetector,
    DataPolicy, Decisions, DocumentIndex, EvalRun, Evaluation, EventBus, Fleet, Graph, Guardrail, HttpServer, Mailbox,
    McpClient, McpServer, Memory, Metrics, Model, ModelConfig, ObjectTable, OtelExporter, Permissions, Persistence, Plan,
    ProviderKind, RemoteAgent, Sandbox, SandboxBackend, Scratchpad, SecretMasker, Security, SideEffect, Skills, StreamEvent, Subagent,
    Tool, Trace, Web, Workflow, errors, types,
)

# ---- 0. Output: every value is printed through one canonical rendering -------------------
sys.stdout = io.TextIOWrapper(sys.stdout.buffer, encoding="utf-8", newline="\n")


def render(value):
    """Strings print as they are; everything else as compact JSON: sorted keys, no null members, integral numbers without a fraction."""
    def plain(v):
        if isinstance(v, enum.Enum):
            return plain(v.value)
        if dataclasses.is_dataclass(v) and not isinstance(v, type):
            return {f.metadata.get("key", f.name): plain(getattr(v, f.name)) for f in dataclasses.fields(v)}
        if isinstance(v, dict):
            return {str(k): plain(x) for k, x in v.items()}
        if isinstance(v, (list, tuple)):
            return [plain(x) for x in v]
        if isinstance(v, (bytes, bytearray)):
            return base64.b64encode(v).decode("ascii")
        if isinstance(v, float) and v.is_integer():
            return int(v)
        if v is None or isinstance(v, (bool, int, float, str)):
            return v
        return {k: plain(x) for k, x in vars(v).items() if not k.startswith("_")}

    def text(v):
        if v is None:
            return "null"
        if isinstance(v, bool):
            return "true" if v else "false"
        if isinstance(v, str):
            return json.dumps(v, ensure_ascii=False)
        if isinstance(v, (int, float)):
            return str(v)
        if isinstance(v, list):
            return "[" + ",".join(text(x) for x in v) + "]"
        return "{" + ",".join(json.dumps(k, ensure_ascii=False) + ":" + text(v[k]) for k in sorted(v) if v[k] is not None) + "}"

    tree = plain(value)
    sys.stdout.write((tree if isinstance(tree, str) else text(tree)) + "\n")

# ---- 1. Tools and subagents: plain functions --------------------------------------------
def get_weather(arguments, cancellation):
    return f"Sunny in {arguments['city']}"

async def fetch_page(arguments, cancellation):
    return await Web.fetch_page_async(arguments["url"])

def research(arguments, cancellation):
    return f"Notes on {arguments['prompt']}"

async def edit(arguments, cancellation):
    return "Looks good."

weather = Tool("get_weather", "Current weather for a city.", "city: string", get_weather)
page = AsyncTool("fetch_page", "Fetch a web page.", "url: string", fetch_page, read_only=True)

# ---- 2. The agent: one value; objects and strings are members ---------------------------
context, memory, plan, events = Context(), Memory(), Plan(), EventBus()
sandbox = Sandbox(root_dir="./work")
persistence = Persistence(path="ish.db")

agent = Agent(
    name="assistant",
    model="openai:gpt-4o",
    instructions="You are a helpful assistant.",
    tools=[weather, page],
    subagents=[Subagent("researcher", "Researches a topic.", research),
               AsyncSubagent("editor", "Edits a draft.", edit)],
    context=context, memory=memory, sandbox=sandbox, plan=plan, event_bus=events, persistence=persistence,
    skill_paths=["./skills"], mcp_servers=["npx -y mcp-server-time"], web=True, max_turns=12,
)

result: AgentRunResponse = agent.run("What's the weather in Oslo?")
render(result.content)
render(agent.run("And tomorrow?", history=result.history).content)

cancellation = Cancellation()
stream: AgentStream = agent.stream("Plan a trip to Oslo.", cancellation=cancellation)
for event in stream:
    event: StreamEvent
    render(event.event_type)
render(stream.result().content)

async def main():
    render((await agent.run_async("Fetch https://example.com and summarise it.")).content)

asyncio.run(main())

precise = Agent(model_config=ModelConfig(provider=ProviderKind.OPENAI_RESPONSES, name="gpt-5", timeout=180.0))
render(Model("openai:gpt-4o").generate("Say hello."))
render(RemoteAgent(url="https://agents.example.com/a2a").run("Summarise today's tickets."))

# ---- 3. State the agent reads and writes ------------------------------------------------
context.set("plan", {"steps": 3})
render(context.get("plan"))
memory.store("policy", "All changes need a review.")
render(memory.prompt_text())
sandbox.write_file("notes.txt", "hello")
render(sandbox.read_file("notes.txt"))
render(sandbox.execute("ls"))
box = SandboxBackend(
    execute=lambda command: types.SandboxCommandResult(output="", exit_code=0),  # the application runs it where it wants
    upload_files=lambda upload: [],
    download_files=lambda download: [{"path": path, "error": "file_not_found"} for path in download.paths],
    working_dir="/work",
)
render(Sandbox(backend=box).working_dir())
plan.update_steps([{"title": "Research", "status": "done"}])
render(plan.markdown())
events.subscribe("orders.*")
events.publish("orders.created", {"id": 1})
skills = Skills()
skills.add_search_path("./skills")
render(skills.activate("data-analyst").content)

# ---- 4. Documents and notes -------------------------------------------------------------
render(DocumentIndex("./docs/guide.md").search("install"))
pad = Scratchpad()
pad.set("draft", "v1")
render(pad.get("draft"))
render(AgentsMd(path="AGENTS.md").load())

# ---- 5. Data, security and policy -------------------------------------------------------
objects = ObjectTable()
render(objects.get(objects.store("large tool output")))
blobs = BlobTable()
render(blobs.get(blobs.store("report body").reference))
masker = SecretMasker()
masker.register("sk-live-123")
render(masker.mask("key is sk-live-123"))
render(Security.sanitize("mail me at ann@example.com", mask_pii=True))
render(DataPolicy().check("fetch_page", "send_email"))
render(Permissions().check("/etc/hosts"))
render(Guardrail(denied_commands=["rm -rf"]).check("rm -rf /"))
render(CycleDetector().record("get_weather"))
render(CodeEvaluator.eval("2 + 2"))

# ---- 6. Workflows, jobs and durable state -----------------------------------------------
def plan_step(arguments, cancellation):
    return {"city": arguments["city"], "days": 3}

graph = Graph(entry="plan")
graph.add_node("plan", plan_step)
graph.add_node("book", plan_step, requires_approval=True)
graph.add_edge("plan", "book")
graph.add_edge("book", "END")
workflow = Workflow("trip-1")
paused = workflow.run_graph(graph, {"city": "Oslo"})
render(paused.status)
if paused.status != "pending_approval" or paused.snapshot_id is None:
    raise RuntimeError("the run did not pause for approval")
workflow.approve(paused.snapshot_id)
persistence.save_snapshot("snapshot-1", {"snapshot_id": "snapshot-1", "status": "pending_approval",
                                         "pending_actions": [{"id": "call-1", "name": "delete_files", "arguments": {"path": "/tmp/demo"}}]})
render(ApprovalSession(persistence, "snapshot-1", True).inspect().blocked)
SideEffect(persistence).execute("intent-1", "step-1", "send_email", "stable_idempotency",
                                lambda arguments, cancellation: {"sent": True})
fleet = Fleet([Subagent("researcher", "Researches a topic.", research)])
render(fleet.launch("researcher", "Rust FFI"))
fleet.drain()
render(fleet.list())

# ---- 7. Messaging and protocols ---------------------------------------------------------
mailbox = Mailbox()
mailbox.send("jobs", {"id": 1})
render(mailbox.pop())
durable = Mailbox(path="./mailbox.db")
durable.send("jobs", {"id": 2})
render(durable.pop())
router = A2aRouter()
router.register_endpoint("planner")
planner = Tool("planner", "Plans a trip.", "", lambda message, cancellation: "planned")
render(router.send({"sender": "me", "recipient": "planner", "action": "plan", "payload": {}}, [planner]))
render(McpServer(server_name="weather").serve_stdio([weather]))
render(McpClient(command="npx -y mcp-server-time").tools())
render(AguiEvent(event_type="token", data={"text": "Hi"}).sse())
render(AguiStream().emit("token"))
render(Trace.parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"))

# ---- 8. Servers, evaluation and observability -------------------------------------------
serve = Tool("run", "Run the agent on a prompt.", "prompt: string", lambda arguments, cancellation: agent.run(arguments["prompt"]).content)
render(HttpServer([serve]).start())
render(ControlPlaneServer(port=8787).status())
render(Evaluation.evaluate_case({"input": "2+2", "expected_output_contains": "4"}, {"content": "4"}))
run: EvalRun = Evaluation.prepare_run([{"input": "2+2", "expected_output_contains": "4"}])
run.record_case({"content": "4"})
render(run.finish())
question: types.DecisionQuestion = {"type": "choice", "name": "intent", "instructions": "Pick the intent.",
                                    "choices": ["refund", "question"]}
render(Decisions.decide("I want a refund.", [question]))
render(Metrics().snapshot())
render(OtelExporter(service_name="demo", export_to_memory=True).exported_spans())

# ---- 9. Errors --------------------------------------------------------------------------
delete_files = Tool("delete_files", "Delete files.", "path: string", lambda arguments, cancellation: "deleted",
                    requires_approval=True)
try:
    Agent(model="openai:gpt-4o", tools=[delete_files]).run("Delete the files in /tmp/demo.")
except errors.ApprovalRequiredError as error:
    if error.details:
        render(f"needs approval: {error.details.reason}")
finally:
    cancellation.cancel()
