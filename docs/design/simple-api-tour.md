# Tour: every public symbol in one script per language

This companion to [the simple API proposal](simple-agent-api.md) writes one program per SDK that uses every public symbol
of the proposed surface after rules 1–27 and the reviews of 6.8–6.10 and of 0.2.1: the top-level names of 0.2.0 other than `AcpServer`, which 0.2.1 removes (`Agent`, `Tool`, `AsyncTool`, `Subagent`,
`AsyncSubagent`, `Model`, `Trace`, the 41 remaining public classes, `AgentStream` and `EvalRun` among them, `Cancellation`,
`AgentRunResponse`, `StreamEvent`, `ModelConfig`, `ProviderKind`, `ModelChunks`) and the two namespaces, `types` and `errors`. Every class appears at least once, built and
called the simplest way the rules allow. Coverage is per symbol, not per method: the [before/after list](0.2.1-before-after.md)
has every method. The three session classes 0.2.1 adds (`AgentSession`, `AgentHttpServer`, `SessionEventStream`) need a
running agent and a client on the other side, so the conformance cases cover them, not this tour.

The six programs do the same things in the same order, section by section. Nothing here is implemented yet, and none of
it has been compiled: it is the target the generator has to produce.

What to look for, in every language:

- **No setup.** No client, runtime or options object is opened, passed or closed (rule 1).
- **Objects are values, built eagerly.** Every class is built from its members, like `Agent`, and its constructor creates
  the handle: an invalid configuration fails at construction, never at the first later call (Go `NewSandbox(...)` and Rust
  `Sandbox::new(...)` return the error; Go, Rust, Java and TypeScript take the optional members as one `<Type>Options`
  value after the required ones, Python and C# as named arguments).
- **Calls take what they need.** Required members are positional (rules 4, 20); optional ones are named arguments in
  Python, TypeScript and C#, and a request literal in Go, Java and Rust only when one is actually set (rule 16).
- **No empty objects.** Stateless classes are called statically: `Security.sanitize`, `CodeEvaluator.eval`,
  `Evaluation.evaluate_case`, `Decisions.decide`, `Web.fetch_page`, `Trace.parse` (rule 17).
- **No placeholders.** No call passes `None`, `nil`, `undefined` or a default to reach a later parameter; cancellation is
  a named option (rule 23).
- **One class per concept.** `Mailbox` (durable with a `path`), `McpClient.tools()`, `Fleet.list()` (rule 24).
- **Literals for nested data** in Python, TypeScript, C# and Go slices; Java and Rust name the type (rule 25).
- **No conversions.** Go uses `new(12)` and `errors.AsType`; Rust uses chained setters with no `.into()`, `Some` or
  `..Default::default()` (rule 26).
- **Plain functions and strings.** Tools, subagents, graph nodes and side effects are functions; models, skills and MCP
  servers are strings on `Agent` (rules 6, 7, 12, 18).

The only differences between the six are rows of the host-ergonomics table: case, construction syntax, error handling
(`must` in Go, `?` in Rust), the async model, enum spelling (Java and Rust write `AguiEventType.TOKEN`, the others may
write `"token"`), and the Go cell of "Tool kinds" (`ish.Tool{..., IsAsync: true}`).

## Python

```python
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
```

## TypeScript

```ts
// Every public symbol of the proposed ish API in one script (TypeScript).
import {
  A2aRouter, Agent, AgentRunResponse, AgentStream, AgentsMd, AguiEvent, AguiStream, ApprovalSession,
  AsyncSubagent, AsyncTool, BlobTable, Cancellation, CodeEvaluator, Context, ControlPlaneServer, CycleDetector,
  DataPolicy, Decisions, DocumentIndex, EvalRun, Evaluation, EventBus, Fleet, Graph, Guardrail, HttpServer, Mailbox, McpClient,
  McpServer, Memory, Metrics, Model, ModelConfig, ObjectTable, OtelExporter, Permissions, Persistence, Plan, ProviderKind,
  RemoteAgent, Sandbox, SandboxBackend, Scratchpad, SecretMasker, Security, SideEffect, Skills, StreamEvent, Subagent, Tool, Trace,
  Web, Workflow, errors, types,
} from "ish-harness";

// ---- 0. Output: every value is printed through one canonical rendering -------------------
// Strings print as they are; everything else as compact JSON: sorted keys, no null members, integral numbers without a fraction.
function render(value: unknown): void {
  const text = (v: unknown): string => {
    if (v === null || v === undefined) return "null";
    if (typeof v === "string") return JSON.stringify(v);
    if (typeof v === "number" || typeof v === "boolean") return String(v);
    if (Array.isArray(v)) return "[" + v.map(text).join(",") + "]";
    const members = v as Record<string, unknown>;
    return "{" + Object.keys(members).filter((k) => members[k] !== null && members[k] !== undefined).sort()
      .map((k) => JSON.stringify(k) + ":" + text(members[k])).join(",") + "}";
  };
  const base64 = (bytes: Uint8Array): string => {
    let binary = "";
    for (const b of bytes) binary += String.fromCharCode(b);
    return btoa(binary);
  };
  // Binary values (Uint8Array, Buffer) are rendered as base64 text, the wire form.
  const tree: unknown = JSON.parse(JSON.stringify(value ?? null, function (this: any, key: string, v: unknown) {
    const raw = this[key];
    return raw instanceof Uint8Array ? base64(raw) : v;
  }));
  console.log(typeof tree === "string" ? tree : text(tree));
}

// ---- 1. Tools and subagents: plain functions --------------------------------------------
const getWeather = (args: Record<string, unknown>) => `Sunny in ${args.city}`;
const fetchPage = async (args: Record<string, unknown>) => await Web.fetchPageAsync(String(args.url));
const research = (args: Record<string, unknown>) => `Notes on ${args.prompt}`;
const edit = async () => "Looks good.";

const weather = new Tool("get_weather", "Current weather for a city.", "city: string", getWeather);
const page = new AsyncTool("fetch_page", "Fetch a web page.", "url: string", fetchPage, { read_only: true });

// ---- 2. The agent: one value; objects and strings are members ---------------------------
const [context, memory, plan, events] = [new Context(), new Memory(), new Plan(), new EventBus()];
const sandbox = new Sandbox({ root_dir: "./work" });
const persistence = new Persistence({ path: "ish.db" });

const agent = new Agent({
  name: "assistant",
  model: "openai:gpt-4o",
  instructions: "You are a helpful assistant.",
  tools: [weather, page],
  subagents: [new Subagent("researcher", "Researches a topic.", research),
              new AsyncSubagent("editor", "Edits a draft.", edit)],
  context, memory, sandbox, plan, event_bus: events, persistence,
  skill_paths: ["./skills"], mcp_servers: ["npx -y mcp-server-time"], web: true, max_turns: 12,
});

const result: AgentRunResponse = agent.run("What's the weather in Oslo?");
render(result.content);
render(agent.run("And tomorrow?", { history: result.history }).content);

const cancellation = new Cancellation();
const stream: AgentStream = agent.stream("Plan a trip to Oslo.", { cancellation });
const show = (event: StreamEvent) => render(event.event_type);
for (const event of stream) show(event);
render(stream.result().content);

render((await agent.runAsync("Fetch https://example.com and summarise it.")).content);

const config: ModelConfig = { provider: ProviderKind.OPENAI_RESPONSES, name: "gpt-5", timeout: 180 };
const precise = new Agent({ model_config: config });
render(new Model("openai:gpt-4o").generate("Say hello."));
render(new RemoteAgent({ url: "https://agents.example.com/a2a" }).run("Summarise today's tickets."));

// ---- 3. State the agent reads and writes ------------------------------------------------
context.set("plan", { steps: 3 });
render(context.get("plan"));
memory.store("policy", "All changes need a review.");
render(memory.promptText());
sandbox.writeFile("notes.txt", "hello");
render(sandbox.readFile("notes.txt"));
render(sandbox.execute("ls"));
const box = new SandboxBackend({
  execute: () => ({ output: "", exit_code: 0 }), // the application runs the command where it wants
  upload_files: () => [],
  download_files: (download) => download.paths.map((path) => ({ path, error: "file_not_found" as const })),
  working_dir: "/work",
});
render(new Sandbox({ backend: box }).working_dir());
plan.updateSteps([{ title: "Research", status: "done" }]);
render(plan.markdown());
events.subscribe("orders.*");
events.publish("orders.created", { id: 1 });
const skills = new Skills();
skills.addSearchPath("./skills");
render(skills.activate("data-analyst").content);

// ---- 4. Documents and notes -------------------------------------------------------------
render(new DocumentIndex("./docs/guide.md").search("install"));
const pad = new Scratchpad();
pad.set("draft", "v1");
render(pad.get("draft"));
render(new AgentsMd({ path: "AGENTS.md" }).load());

// ---- 5. Data, security and policy -------------------------------------------------------
const objects = new ObjectTable();
render(objects.get(objects.store("large tool output")));
const blobs = new BlobTable();
render(blobs.get(blobs.store("report body").reference));
const masker = new SecretMasker();
masker.register("sk-live-123");
render(masker.mask("key is sk-live-123"));
render(Security.sanitize("mail me at ann@example.com", { mask_pii: true }));
render(new DataPolicy().check("fetch_page", "send_email"));
render(new Permissions().check("/etc/hosts"));
render(new Guardrail({ denied_commands: ["rm -rf"] }).check("rm -rf /"));
render(new CycleDetector().record("get_weather"));
render(CodeEvaluator.eval("2 + 2"));

// ---- 6. Workflows, jobs and durable state -----------------------------------------------
const planStep = (args: Record<string, unknown>) => ({ city: args.city, days: 3 });
const graph = new Graph({ entry: "plan" });
graph.addNode("plan", planStep);
graph.addNode("book", planStep, { requires_approval: true });
graph.addEdge("plan", "book");
graph.addEdge("book", "END");
const workflow = new Workflow("trip-1");
const paused = workflow.runGraph(graph, { city: "Oslo" });
render(paused.status);
if (paused.status !== "pending_approval" || paused.snapshot_id === undefined) throw new Error("the run did not pause for approval");
workflow.approve(paused.snapshot_id);
persistence.saveSnapshot("snapshot-1", { snapshot_id: "snapshot-1", status: "pending_approval",
  pending_actions: [{ id: "call-1", name: "delete_files", arguments: { path: "/tmp/demo" } }] });
render(new ApprovalSession(persistence, "snapshot-1", true).inspect().blocked);
new SideEffect(persistence).execute("intent-1", "step-1", "send_email", "stable_idempotency", () => ({ sent: true }));
const fleet = new Fleet([new Subagent("researcher", "Researches a topic.", research)]);
render(fleet.launch("researcher", "Rust FFI"));
fleet.drain();
render(fleet.list());

// ---- 7. Messaging and protocols ---------------------------------------------------------
const mailbox = new Mailbox();
mailbox.send("jobs", { id: 1 });
render(mailbox.pop());
const durable = new Mailbox({ path: "./mailbox.db" });
durable.send("jobs", { id: 2 });
render(durable.pop());
const router = new A2aRouter();
router.registerEndpoint("planner");
const planner = new Tool("planner", "Plans a trip.", "", () => "planned");
render(router.send({ sender: "me", recipient: "planner", action: "plan", payload: {} }, [planner]));
render(new McpServer({ server_name: "weather" }).serveStdio([weather]));
render(new McpClient({ command: "npx -y mcp-server-time" }).tools());
render(new AguiEvent({ event_type: "token", data: { text: "Hi" } }).sse());
render(new AguiStream().emit("token"));
render(Trace.parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"));

// ---- 8. Servers, evaluation and observability -------------------------------------------
const serve = new Tool("run", "Run the agent on a prompt.", "prompt: string", (args: Record<string, unknown>) => agent.run(String(args.prompt)).content);
render(new HttpServer([serve]).start());
render(new ControlPlaneServer({ port: 8787 }).status());
render(Evaluation.evaluateCase({ input: "2+2", expected_output_contains: "4" }, { content: "4" }));
const run: EvalRun = Evaluation.prepareRun([{ input: "2+2", expected_output_contains: "4" }]);
run.recordCase({ content: "4" });
render(run.finish());
const question: types.DecisionQuestion = { type: "choice", name: "intent", instructions: "Pick the intent.", choices: ["refund", "question"] };
render(Decisions.decide("I want a refund.", [question]));
render(new Metrics().snapshot());
render(new OtelExporter({ service_name: "demo", export_to_memory: true }).exportedSpans());

// ---- 9. Errors --------------------------------------------------------------------------
const deleteFiles = new Tool("delete_files", "Delete files.", "path: string", () => "deleted", { requires_approval: true });
try {
  new Agent({ model: "openai:gpt-4o", tools: [deleteFiles] }).run("Delete the files in /tmp/demo.");
} catch (error) {
  if (error instanceof errors.ApprovalRequiredError && error.details) render(`needs approval: ${error.details.reason}`);
} finally {
  cancellation.cancel();
}
```

## Go

```go
// Every public symbol of the proposed ish API in one program (Go).
package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"sort"
	"strconv"
	"strings"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func check(err error) {
	if err != nil {
		panic(err)
	}
}

func must[T any](value T, err error) T {
	if err != nil {
		panic(err)
	}
	return value
}

// ---- 0. Output: every value is printed through one canonical rendering -----------------------
// Strings print as they are; everything else as compact JSON: sorted keys, no null members, integral numbers without a fraction.
func render(value any) {
	raw, err := json.Marshal(value)
	if err != nil {
		panic(err)
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.UseNumber()
	var tree any
	if err := decoder.Decode(&tree); err != nil {
		panic(err)
	}
	if text, ok := tree.(string); ok {
		fmt.Print(text + "\n")
		return
	}
	fmt.Print(canonical(tree) + "\n")
}

func canonical(v any) string {
	switch x := v.(type) {
	case nil:
		return "null"
	case bool:
		return strconv.FormatBool(x)
	case string:
		var b strings.Builder
		b.WriteByte('"')
		for _, r := range x {
			switch {
			case r == '"':
				b.WriteString(`\"`)
			case r == '\\':
				b.WriteString(`\\`)
			case r == '\b':
				b.WriteString(`\b`)
			case r == '\f':
				b.WriteString(`\f`)
			case r == '\n':
				b.WriteString(`\n`)
			case r == '\r':
				b.WriteString(`\r`)
			case r == '\t':
				b.WriteString(`\t`)
			case r < 0x20:
				fmt.Fprintf(&b, `\u%04x`, r)
			default:
				b.WriteRune(r)
			}
		}
		b.WriteByte('"')
		return b.String()
	case json.Number:
		if i, err := x.Int64(); err == nil {
			return strconv.FormatInt(i, 10)
		}
		f, _ := strconv.ParseFloat(x.String(), 64)
		if f == math.Trunc(f) && math.Abs(f) < 1e15 {
			return strconv.FormatInt(int64(f), 10)
		}
		return strconv.FormatFloat(f, 'f', -1, 64)
	case []any:
		parts := make([]string, len(x))
		for i, item := range x {
			parts[i] = canonical(item)
		}
		return "[" + strings.Join(parts, ",") + "]"
	case map[string]any:
		keys := make([]string, 0, len(x))
		for k, item := range x {
			if item != nil {
				keys = append(keys, k)
			}
		}
		sort.Strings(keys)
		parts := make([]string, len(keys))
		for i, k := range keys {
			parts[i] = canonical(k) + ":" + canonical(x[k])
		}
		return "{" + strings.Join(parts, ",") + "}"
	}
	panic(fmt.Sprintf("render: unexpected %T", v))
}

// ---- 1. Tools and subagents: plain functions --------------------------------------------
func getWeather(args map[string]any, _ *ish.Cancellation) (any, error) {
	return fmt.Sprintf("Sunny in %v", args["city"]), nil
}

func fetchPage(args map[string]any, _ *ish.Cancellation) (any, error) {
	return ish.Web.FetchPage(fmt.Sprint(args["url"]))
}

func research(args map[string]any, _ *ish.Cancellation) (any, error) {
	return fmt.Sprintf("Notes on %v", args["prompt"]), nil
}

func edit(map[string]any, *ish.Cancellation) (any, error) { return "Looks good.", nil }

func planStep(args map[string]any, _ *ish.Cancellation) (any, error) {
	return map[string]any{"city": args["city"], "days": 3}, nil
}

func main() {
	weather := ish.Tool{Name: "get_weather", Description: "Current weather for a city.", Parameters: "city: string", Function: getWeather}
	page := ish.Tool{Name: "fetch_page", Description: "Fetch a web page.", Parameters: "url: string", Function: fetchPage, ReadOnly: new(true), IsAsync: true}

	// ---- 2. The agent: one value; objects and strings are members -----------------------
	context := must(ish.NewContext(ish.ContextOptions{}))
	memory := must(ish.NewMemory(ish.MemoryOptions{}))
	plan := must(ish.NewPlan())
	events := must(ish.NewEventBus(ish.EventBusOptions{}))
	sandbox := must(ish.NewSandbox(ish.SandboxOptions{RootDir: new("./work")}))
	persistence := must(ish.NewPersistence(ish.PersistenceOptions{Path: "ish.db"}))

	agent := ish.Agent{
		Name:         new("assistant"),
		Model:        "openai:gpt-4o",
		Instructions: new("You are a helpful assistant."),
		Tools:        []ish.Tool{weather, page},
		Subagents: []ish.Subagent{
			{Name: "researcher", Description: "Researches a topic.", Function: research},
			{Name: "editor", Description: "Edits a draft.", Function: edit, IsAsync: true},
		},
		Context: context, Memory: memory, Sandbox: sandbox, Plan: plan, EventBus: events, Persistence: persistence,
		SkillPaths: []string{"./skills"}, McpServers: []string{"npx -y mcp-server-time"}, Web: true, MaxTurns: new(12),
	}

	var result ish.AgentRunResponse = must(agent.Run("What's the weather in Oslo?"))
	render(result.Content)
	render(must(agent.RunWith("And tomorrow?", types.AgentRunRequest{History: result.History})).Content)

	cancellation := must(ish.NewCancellation())
	var stream *ish.AgentStream = must(agent.StreamWith("Plan a trip to Oslo.", types.AgentRunRequest{Cancellation: cancellation}))
	for event, err := range stream.Events() {
		var e ish.StreamEvent = must(event, err)
		render(e.EventType)
	}
	render(must(stream.Result()).Content)

	render(must(agent.RunAsync("Fetch https://example.com and summarise it.").Wait()).Content)

	precise := ish.Agent{ModelConfig: &ish.ModelConfig{Provider: new(ish.ProviderKindOpenaiResponses), Name: new("gpt-5"), Timeout: new(180.0)}}
	_ = precise
	render(must(ish.Model{Model: "openai:gpt-4o"}.Generate("Say hello.")))
	render(must(ish.RemoteAgent{URL: new("https://agents.example.com/a2a")}.Run("Summarise today's tickets.")))

	// ---- 3. State the agent reads and writes --------------------------------------------
	must(context.Set("plan", map[string]any{"steps": 3}))
	render(must(context.Get("plan")))
	check(memory.Store("policy", "All changes need a review."))
	render(must(memory.PromptText()))
	must(sandbox.WriteFile("notes.txt", "hello"))
	render(must(sandbox.ReadFile("notes.txt")))
	render(must(sandbox.Execute("ls")))
	box := must(ish.NewSandboxBackend(ish.SandboxBackendOptions{
		Execute: func(types.SandboxCommand) (types.SandboxCommandResult, error) { // the application runs the command where it wants
			return types.SandboxCommandResult{ExitCode: 0}, nil
		},
		UploadFiles:   func(types.SandboxUpload) ([]types.SandboxFile, error) { return nil, nil },
		DownloadFiles: func(types.SandboxDownload) ([]types.SandboxFile, error) { return nil, nil },
		WorkingDir:    new("/work"),
	}))
	render(must(must(ish.NewSandbox(ish.SandboxOptions{Backend: box})).WorkingDir()))
	must(plan.UpdateSteps([]types.PlanStepUpdate{{Title: "Research", Status: "done"}}))
	render(must(plan.Markdown()))
	must(events.Subscribe("orders.*"))
	must(events.Publish("orders.created", map[string]any{"id": 1}))
	skills := must(ish.NewSkills())
	must(skills.AddSearchPath("./skills"))
	render(must(skills.Activate("data-analyst")).Content)

	// ---- 4. Documents and notes ---------------------------------------------------------
	render(must(must(ish.NewDocumentIndex("./docs/guide.md", ish.DocumentIndexOptions{})).Search("install")))
	pad := must(ish.NewScratchpad(ish.ScratchpadOptions{}))
	check(pad.Set("draft", "v1"))
	render(must(pad.Get("draft")))
	render(must(must(ish.NewAgentsMd(ish.AgentsMdOptions{Path: "AGENTS.md"})).Load()))

	// ---- 5. Data, security and policy ----------------------------------------------------
	objects := must(ish.NewObjectTable(ish.ObjectTableOptions{}))
	render(must(objects.Get(must(objects.Store("large tool output")))))
	blobs := must(ish.NewBlobTable(ish.BlobTableOptions{}))
	render(must(blobs.Get(must(blobs.Store("report body")).Reference)))
	masker := must(ish.NewSecretMasker(ish.SecretMaskerOptions{}))
	must(masker.Register("sk-live-123"))
	render(must(masker.Mask("key is sk-live-123")))
	render(must(ish.Security.SanitizeWith("mail me at ann@example.com", types.SecuritySanitizeRequest{MaskPii: new(true)})))
	render(must(must(ish.NewDataPolicy(ish.DataPolicyOptions{})).Check("fetch_page", "send_email")))
	render(must(must(ish.NewPermissions(ish.PermissionsOptions{})).Check("/etc/hosts")))
	render(must(must(ish.NewGuardrail(ish.GuardrailOptions{DeniedCommands: []string{"rm -rf"}})).Check("rm -rf /")))
	render(must(must(ish.NewCycleDetector(ish.CycleDetectorOptions{})).Record("get_weather")))
	render(must(ish.CodeEvaluator.Eval("2 + 2")))

	// ---- 6. Workflows, jobs and durable state --------------------------------------------
	graph := must(ish.NewGraph(ish.GraphOptions{Entry: new("plan")}))
	must(graph.AddNode("plan", planStep))
	must(graph.AddNodeWith("book", planStep, types.WorkflowGraphAddNodeRequest{RequiresApproval: true}))
	must(graph.AddEdge("plan", "book"))
	must(graph.AddEdge("book", "END"))
	workflow := must(ish.NewWorkflow("trip-1", ish.WorkflowOptions{}))
	paused := must(workflow.RunGraph(graph, map[string]any{"city": "Oslo"}))
	render(paused.Status)
	if paused.Status != types.GraphRunStatusPendingApproval || paused.SnapshotID == nil {
		panic("the run did not pause for approval")
	}
	check(workflow.Approve(*paused.SnapshotID))
	check(persistence.SaveSnapshot("snapshot-1", map[string]any{"snapshot_id": "snapshot-1", "status": "pending_approval",
		"pending_actions": []any{map[string]any{"id": "call-1", "name": "delete_files", "arguments": map[string]any{"path": "/tmp/demo"}}}}))
	render(must(must(ish.NewApprovalSession(persistence, "snapshot-1", true, ish.ApprovalSessionOptions{})).Inspect()).Blocked)
	must((&ish.SideEffect{Persistence: persistence}).Execute("intent-1", "step-1", "send_email", "stable_idempotency",
		func(map[string]any, *ish.Cancellation) (any, error) { return map[string]any{"sent": true}, nil }))
	fleet := must(ish.NewFleet([]ish.Subagent{{Name: "researcher", Description: "Researches a topic.", Function: research}}, ish.FleetOptions{}))
	render(must(fleet.Launch("researcher", "Rust FFI")))
	must(fleet.Drain())
	render(must(fleet.List()))

	// ---- 7. Messaging and protocols ------------------------------------------------------
	mailbox := must(ish.NewMailbox(ish.MailboxOptions{}))
	must(mailbox.Send("jobs", map[string]any{"id": 1}))
	render(must(mailbox.Pop()))
	durable := must(ish.NewMailbox(ish.MailboxOptions{Path: new("./mailbox.db")}))
	must(durable.Send("jobs", map[string]any{"id": 2}))
	render(must(durable.Pop()))
	router := must(ish.NewA2aRouter(ish.A2aRouterOptions{}))
	must(router.RegisterEndpoint("planner"))
	planner := ish.Tool{Name: "planner", Description: "Plans a trip.", Function: func(map[string]any, *ish.Cancellation) (any, error) { return "planned", nil }}
	render(must(router.Send(types.A2aMessageInput{Sender: "me", Recipient: "planner", Action: new("plan"), Payload: map[string]any{}},
		[]ish.Tool{planner})))
	render(must(must(ish.NewMcpServer(ish.McpServerOptions{ServerName: "weather"})).ServeStdio([]ish.Tool{weather})))
	render(must(must(ish.NewMcpClient(ish.McpClientOptions{Command: new("npx -y mcp-server-time")})).Tools()))
	render(must(ish.AguiEvent{EventType: new(types.AguiEventTypeToken), Data: map[string]any{"text": "Hi"}}.Sse()))
	render(must(must(ish.NewAguiStream()).Emit("token")))
	render(must(ish.Trace.Parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")))

	// ---- 8. Servers, evaluation and observability ----------------------------------------
	serve := ish.Tool{Name: "run", Description: "Run the agent on a prompt.", Parameters: "prompt: string", Function: func(args map[string]any, _ *ish.Cancellation) (any, error) {
		response, err := agent.Run(fmt.Sprint(args["prompt"]))
		return response.Content, err
	}}
	render(must(must(ish.NewHttpServer([]ish.Tool{serve}, ish.HttpServerOptionsInit{})).Start()))
	render(must(must(ish.NewControlPlaneServer(ish.ControlPlaneServerOptions{Port: 8787})).Status()))
	render(must(ish.Evaluation.EvaluateCase(map[string]any{"input": "2+2", "expected_output_contains": "4"}, map[string]any{"content": "4"})))
	run := must(ish.Evaluation.PrepareRun([]types.EvalCase{{Input: "2+2", ExpectedOutputContains: new("4")}}))
	must(run.RecordCase(map[string]any{"content": "4"}))
	render(must(run.Finish()))
	render(must(ish.Decisions.Decide("I want a refund.", []types.DecisionQuestion{{Type: "choice", Name: "intent",
		Instructions: "Pick the intent.", Choices: []string{"refund", "question"}}})))
	render(must(must(ish.NewMetrics()).Snapshot()))
	render(must(must(ish.NewOtelExporter(ish.OtelExporterOptions{ServiceName: new("demo"), ExportToMemory: true})).ExportedSpans()))

	// ---- 9. Errors -------------------------------------------------------------------------
	deleteFiles := ish.Tool{Name: "delete_files", Description: "Delete files.", Parameters: "path: string", RequiresApproval: true,
		Function: func(map[string]any, *ish.Cancellation) (any, error) { return "deleted", nil }}
	_, err := ish.Agent{Model: "openai:gpt-4o", Tools: []ish.Tool{deleteFiles}}.Run("Delete the files in /tmp/demo.")
	if approval, ok := errors.AsType[*isherrors.ApprovalRequiredError](err); ok && approval.Details != nil {
		render("needs approval: " + approval.Details.Reason)
	}
	cancellation.Cancel()
}
```

## C#

```csharp
// Every public symbol of the proposed ish API in one program (C#).
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

// ---- 0. Output: every value is printed through one canonical rendering -------------------
// Strings print as they are; everything else as compact JSON: sorted keys, no null members, integral numbers without a fraction.
Console.OutputEncoding = new UTF8Encoding(false);

static string Quote(string s)
{
    var b = new StringBuilder("\"");
    foreach (var c in s)
    {
        switch (c)
        {
            case '"': b.Append("\\\""); break;
            case '\\': b.Append("\\\\"); break;
            case '\b': b.Append("\\b"); break;
            case '\f': b.Append("\\f"); break;
            case '\n': b.Append("\\n"); break;
            case '\r': b.Append("\\r"); break;
            case '\t': b.Append("\\t"); break;
            default:
                if (c < 0x20) b.Append("\\u").Append(((int)c).ToString("x4")); else b.Append(c);
                break;
        }
    }
    return b.Append('"').ToString();
}

static string Canonical(JsonNode? node)
{
    switch (node)
    {
        case null: return "null";
        case JsonObject o:
            return "{" + string.Join(",", o.Where(p => p.Value is not null).OrderBy(p => p.Key, StringComparer.Ordinal)
                .Select(p => Quote(p.Key) + ":" + Canonical(p.Value))) + "}";
        case JsonArray a: return "[" + string.Join(",", a.Select(Canonical)) + "]";
    }
    var value = (JsonValue)node;
    switch (value.GetValueKind())
    {
        case JsonValueKind.String: return Quote(value.GetValue<string>());
        case JsonValueKind.True: return "true";
        case JsonValueKind.False: return "false";
        case JsonValueKind.Number:
            var raw = value.ToJsonString();
            if (long.TryParse(raw, System.Globalization.CultureInfo.InvariantCulture, out var whole)) return whole.ToString(System.Globalization.CultureInfo.InvariantCulture);
            var d = double.Parse(raw, System.Globalization.CultureInfo.InvariantCulture);
            return d == Math.Truncate(d) && Math.Abs(d) < 1e15 ? ((long)d).ToString(System.Globalization.CultureInfo.InvariantCulture)
                                                               : d.ToString("R", System.Globalization.CultureInfo.InvariantCulture);
        default: return "null";
    }
}

static void Render(object? value)
{
    var node = JsonSerializer.SerializeToNode(value);
    var line = node is JsonValue v && v.GetValueKind() == JsonValueKind.String ? v.GetValue<string>() : Canonical(node);
    Console.Out.Write(line + "\n");
}

// ---- 1. Tools and subagents: plain functions --------------------------------------------
static object GetWeather(JsonObject args, Cancellation c) => $"Sunny in {args["city"]}";
static async Task<object> FetchPage(JsonObject args, Cancellation c) => await Web.FetchPageAsync((string)args["url"]!);
static object Research(JsonObject args, Cancellation c) => $"Notes on {args["prompt"]}";
static Task<object> Edit(JsonObject args, Cancellation c) => Task.FromResult<object>("Looks good.");
static object PlanStep(JsonObject args, Cancellation c) => new { city = (string?)args["city"], days = 3 };

var weather = new Tool("get_weather", "Current weather for a city.", "city: string", GetWeather);
var page = new AsyncTool("fetch_page", "Fetch a web page.", "url: string", FetchPage, readOnly: true);

// ---- 2. The agent: one value; objects and strings are members ---------------------------
var (context, memory, plan, events) = (new Context(), new Memory(), new Plan(), new EventBus());
var sandbox = new Sandbox(rootDir: "./work");
var persistence = new Persistence(path: "ish.db");

var agent = new Agent
{
    Name = "assistant",
    Model = "openai:gpt-4o",
    Instructions = "You are a helpful assistant.",
    Tools = [weather, page],
    Subagents = [new Subagent("researcher", "Researches a topic.", Research),
                 new AsyncSubagent("editor", "Edits a draft.", Edit)],
    Context = context, Memory = memory, Sandbox = sandbox, Plan = plan, EventBus = events, Persistence = persistence,
    SkillPaths = ["./skills"], McpServers = ["npx -y mcp-server-time"], Web = true, MaxTurns = 12,
};

AgentRunResponse result = agent.Run("What's the weather in Oslo?");
Render(result.Content);
Render(agent.Run("And tomorrow?", history: result.History).Content);

var cancellation = new Cancellation();
AgentStream stream = agent.Stream("Plan a trip to Oslo.", cancellation: cancellation);
foreach (StreamEvent e in stream) Render(e.EventType);
Render(stream.Result().Content);

Render((await agent.RunAsync("Fetch https://example.com and summarise it.")).Content);

var precise = new Agent { ModelConfig = new ModelConfig { Provider = ProviderKind.OpenaiResponses, Name = "gpt-5", Timeout = 180 } };
Render(new Model("openai:gpt-4o").Generate("Say hello."));
Render(new RemoteAgent { Url = "https://agents.example.com/a2a" }.Run("Summarise today's tickets."));

// ---- 3. State the agent reads and writes ------------------------------------------------
context.Set("plan", new { steps = 3 });
Render(context.Get("plan"));
memory.Store("policy", "All changes need a review.");
Render(memory.PromptText());
sandbox.WriteFile("notes.txt", "hello");
Render(sandbox.ReadFile("notes.txt"));
Render(sandbox.Execute("ls"));
var box = new SandboxBackend(
    execute: command => new SandboxCommandResult { Output = "", ExitCode = 0 }, // the application runs the command where it wants
    uploadFiles: upload => [],
    downloadFiles: download => [],
    workingDir: "/work");
Render(new Sandbox(backend: box).WorkingDir());
plan.UpdateSteps([new() { Title = "Research", Status = "done" }]);
Render(plan.Markdown());
events.Subscribe("orders.*");
events.Publish("orders.created", new { id = 1 });
var skills = new Skills();
skills.AddSearchPath("./skills");
Render(skills.Activate("data-analyst").Content);

// ---- 4. Documents and notes -------------------------------------------------------------
Render(new DocumentIndex("./docs/guide.md").Search("install"));
var pad = new Scratchpad();
pad.Set("draft", "v1");
Render(pad.Get("draft"));
Render(new AgentsMd(path: "AGENTS.md").Load());

// ---- 5. Data, security and policy -------------------------------------------------------
var objects = new ObjectTable();
Render(objects.Get(objects.Store("large tool output")));
var blobs = new BlobTable();
Render(blobs.Get(blobs.Store("report body").Reference));
var masker = new SecretMasker();
masker.Register("sk-live-123");
Render(masker.Mask("key is sk-live-123"));
Render(Security.Sanitize("mail me at ann@example.com", maskPii: true));
Render(new DataPolicy().Check("fetch_page", "send_email"));
Render(new Permissions().Check("/etc/hosts"));
Render(new Guardrail(deniedCommands: ["rm -rf"]).Check("rm -rf /"));
Render(new CycleDetector().Record("get_weather"));
Render(CodeEvaluator.Eval("2 + 2"));

// ---- 6. Workflows, jobs and durable state -----------------------------------------------
var graph = new Graph(entry: "plan");
graph.AddNode("plan", PlanStep);
graph.AddNode("book", PlanStep, requiresApproval: true);
graph.AddEdge("plan", "book");
graph.AddEdge("book", "END");
var workflow = new Workflow("trip-1");
var paused = workflow.RunGraph(graph, new { city = "Oslo" });
Render(paused.Status);
if (!paused.Status.Equals(GraphRunStatus.PendingApproval) || paused.SnapshotId is null) throw new InvalidOperationException("the run did not pause for approval");
workflow.Approve(paused.SnapshotId);
persistence.SaveSnapshot("snapshot-1", new { snapshot_id = "snapshot-1", status = "pending_approval",
    pending_actions = new[] { new { id = "call-1", name = "delete_files", arguments = new { path = "/tmp/demo" } } } });
Render(new ApprovalSession(persistence, "snapshot-1", true).Inspect().Blocked);
new SideEffect(persistence).Execute("intent-1", "step-1", "send_email", "stable_idempotency", (args, c) => new { sent = true });
var fleet = new Fleet([new Subagent("researcher", "Researches a topic.", Research)]);
Render(fleet.Launch("researcher", "Rust FFI"));
fleet.Drain();
Render(fleet.List());

// ---- 7. Messaging and protocols ---------------------------------------------------------
var mailbox = new Mailbox();
mailbox.Send("jobs", new { id = 1 });
Render(mailbox.Pop());
var durable = new Mailbox(path: "./mailbox.db");
durable.Send("jobs", new { id = 2 });
Render(durable.Pop());
var router = new A2aRouter();
router.RegisterEndpoint("planner");
var planner = new Tool("planner", "Plans a trip.", "", (JsonObject args, Cancellation c) => (object)"planned");
Render(router.Send(new() { Sender = "me", Recipient = "planner", Action = "plan", Payload = new { } }, [planner]));
Render(new McpServer(serverName: "weather").ServeStdio([weather]));
Render(new McpClient(command: "npx -y mcp-server-time").Tools());
Render(new AguiEvent { EventType = "token", Data = new { text = "Hi" } }.Sse());
Render(new AguiStream().Emit("token"));
Render(Trace.Parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"));

// ---- 8. Servers, evaluation and observability -------------------------------------------
var serve = new Tool("run", "Run the agent on a prompt.", "prompt: string", (JsonObject args, Cancellation c) => (object)agent.Run((string)args["prompt"]!).Content);
Render(new HttpServer([serve]).Start());
Render(new ControlPlaneServer(port: 8787).Status());
Render(Evaluation.EvaluateCase(new { input = "2+2", expected_output_contains = "4" }, new { content = "4" }));
EvalRun run = Evaluation.PrepareRun([new() { Input = "2+2", ExpectedOutputContains = "4" }]);
run.RecordCase(new { content = "4" });
Render(run.Finish());
Render(Decisions.Decide("I want a refund.",
    [new() { Type = "choice", Name = "intent", Instructions = "Pick the intent.", Choices = ["refund", "question"] }]));
Render(new Metrics().Snapshot());
Render(new OtelExporter(serviceName: "demo", exportToMemory: true).ExportedSpans());

// ---- 9. Errors --------------------------------------------------------------------------
var deleteFiles = new Tool("delete_files", "Delete files.", "path: string", (args, c) => "deleted", requiresApproval: true);
try
{
    new Agent { Model = "openai:gpt-4o", Tools = [deleteFiles] }.Run("Delete the files in /tmp/demo.");
}
catch (ApprovalRequiredError error)
{
    if (error.Details is { } details)
    {
        Render($"needs approval: {details.Reason}");
    }
}
finally
{
    cancellation.Cancel();
}
```

## Java

```java
// Every public symbol of the proposed ish API in one program (Java).
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import io.github.ishharness.errors.ApprovalRequiredError;
import io.github.ishharness.types.*;
import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;

public final class Tour {
    // ---- 0. Output: every value is printed through one canonical rendering ---------------
    // Strings print as they are; everything else as compact JSON: sorted keys, no null members, integral numbers without a fraction.
    static final ObjectMapper MAPPER = new ObjectMapper();
    static final PrintStream OUT = new PrintStream(new FileOutputStream(FileDescriptor.out), true, StandardCharsets.UTF_8);

    static String quote(String s) {
        var b = new StringBuilder("\"");
        for (char c : s.toCharArray()) {
            switch (c) {
                case '"' -> b.append("\\\"");
                case '\\' -> b.append("\\\\");
                case '\b' -> b.append("\\b");
                case '\f' -> b.append("\\f");
                case '\n' -> b.append("\\n");
                case '\r' -> b.append("\\r");
                case '\t' -> b.append("\\t");
                default -> { if (c < 0x20) b.append(String.format("\\u%04x", (int) c)); else b.append(c); }
            }
        }
        return b.append('"').toString();
    }

    static String canonical(JsonNode n) {
        if (n == null || n.isNull() || n.isMissingNode()) return "null";
        if (n.isTextual() || n.isBinary()) return quote(n.asText());  // binary: base64 text, the wire form
        if (n.isBoolean()) return n.asBoolean() ? "true" : "false";
        if (n.isIntegralNumber()) return n.bigIntegerValue().toString();
        if (n.isNumber()) {
            double d = n.asDouble();
            return d == Math.rint(d) && Math.abs(d) < 1e15 ? Long.toString((long) d)
                                                            : java.math.BigDecimal.valueOf(d).stripTrailingZeros().toPlainString();
        }
        if (n.isArray()) {
            var parts = new java.util.ArrayList<String>();
            for (JsonNode item : n) parts.add(canonical(item));
            return "[" + String.join(",", parts) + "]";
        }
        var members = new java.util.TreeMap<String, JsonNode>();
        n.fields().forEachRemaining(e -> { if (!e.getValue().isNull()) members.put(e.getKey(), e.getValue()); });
        var parts = new java.util.ArrayList<String>();
        members.forEach((k, v) -> parts.add(quote(k) + ":" + canonical(v)));
        return "{" + String.join(",", parts) + "}";
    }

    static void render(Object value) {
        JsonNode node = MAPPER.valueToTree(value);
        OUT.print((node != null && (node.isTextual() || node.isBinary()) ? node.asText() : canonical(node)) + "\n");
    }

    // ---- 1. Tools and subagents: plain functions ----------------------------------------
    static Object getWeather(ObjectNode args, Cancellation c) { return "Sunny in " + args.get("city").asText(); }
    static CompletableFuture<Object> fetchPage(ObjectNode args, Cancellation c) {
        return Web.fetchPageAsync(args.get("url").asText()).thenApply(page -> page);
    }
    static Object research(ObjectNode args, Cancellation c) { return "Notes on " + args.get("prompt").asText(); }
    static CompletableFuture<Object> edit(ObjectNode args, Cancellation c) { return CompletableFuture.completedFuture("Looks good."); }
    static Object planStep(ObjectNode args, Cancellation c) { return Map.of("city", args.get("city").asText(), "days", 3); }

    public static void main(String[] argv) throws Exception {
        var weather = new Tool("get_weather", "Current weather for a city.", "city: string", Tour::getWeather);
        var page = new AsyncTool("fetch_page", "Fetch a web page.", "url: string", Tour::fetchPage).withReadOnly(true);

        // ---- 2. The agent: one value; objects and strings are members -------------------
        var context = new Context(new ContextOptions()); var memory = new Memory(new MemoryOptions()); var plan = new Plan(); var events = new EventBus(new EventBusOptions());
        var sandbox = new Sandbox(new SandboxOptions().withRootDir("./work"));
        var persistence = new Persistence(new PersistenceOptions().withPath("ish.db"));

        var agent = new Agent()
            .withName("assistant")
            .withModel("openai:gpt-4o")
            .withInstructions("You are a helpful assistant.")
            .withTools(List.of(weather, page))
            .withSubagents(List.of(new Subagent("researcher", "Researches a topic.", Tour::research),
                                   new AsyncSubagent("editor", "Edits a draft.", Tour::edit)))
            .withContext(context).withMemory(memory).withSandbox(sandbox).withPlan(plan).withEventBus(events)
            .withPersistence(persistence)
            .withSkillPaths(List.of("./skills")).withMcpServers(List.of("npx -y mcp-server-time"))
            .withWeb(true).withMaxTurns(12);

        AgentRunResponse result = agent.run("What's the weather in Oslo?");
        render(result.getContent());
        render(agent.run("And tomorrow?", new AgentRunRequest().withHistory(result.getHistory())).getContent());

        var cancellation = new Cancellation();
        AgentStream stream = agent.stream("Plan a trip to Oslo.", new AgentRunRequest().withCancellation(cancellation));
        for (StreamEvent e : stream) render(e.getEventType());
        render(stream.result().getContent());

        render(agent.runAsync("Fetch https://example.com and summarise it.").get().getContent());

        var precise = new Agent().withModelConfig(new ModelConfig().withProvider(ProviderKind.OPENAI_RESPONSES)
            .withName("gpt-5").withTimeout(180.0));
        render(new Model("openai:gpt-4o").generate("Say hello."));
        render(new RemoteAgent().withUrl("https://agents.example.com/a2a").run("Summarise today's tickets."));

        // ---- 3. State the agent reads and writes ----------------------------------------
        context.set("plan", Map.of("steps", 3));
        render(context.get("plan"));
        memory.store("policy", "All changes need a review.");
        render(memory.promptText());
        sandbox.writeFile("notes.txt", "hello");
        render(sandbox.readFile("notes.txt"));
        render(sandbox.execute("ls"));
        var box = new SandboxBackend(new SandboxBackendOptions()
            .withExecute(command -> new SandboxCommandResult().withOutput("").withExitCode(0)) // the application runs the command where it wants
            .withUploadFiles(upload -> List.of())
            .withDownloadFiles(download -> List.of())
            .withWorkingDir("/work"));
        render(new Sandbox(new SandboxOptions().withBackend(box)).workingDir());
        plan.updateSteps(List.of(new PlanStepUpdate().withTitle("Research").withStatus("done")));
        render(plan.markdown());
        events.subscribe("orders.*");
        events.publish("orders.created", Map.of("id", 1));
        var skills = new Skills();
        skills.addSearchPath("./skills");
        render(skills.activate("data-analyst").getContent());

        // ---- 4. Documents and notes -----------------------------------------------------
        render(new DocumentIndex("./docs/guide.md", new DocumentIndexOptions()).search("install"));
        var pad = new Scratchpad(new ScratchpadOptions());
        pad.set("draft", "v1");
        render(pad.get("draft"));
        render(new AgentsMd(new AgentsMdOptions().withPath("AGENTS.md")).load());

        // ---- 5. Data, security and policy -----------------------------------------------
        var objects = new ObjectTable(new ObjectTableOptions());
        render(objects.get(objects.store("large tool output")));
        var blobs = new BlobTable(new BlobTableOptions());
        render(blobs.get(blobs.store("report body").getReference()));
        var masker = new SecretMasker(new SecretMaskerOptions());
        masker.register("sk-live-123");
        render(masker.mask("key is sk-live-123"));
        render(Security.sanitize("mail me at ann@example.com", new SecuritySanitizeRequest().withMaskPii(true)));
        render(new DataPolicy(new DataPolicyOptions()).check("fetch_page", "send_email"));
        render(new Permissions(new PermissionsOptions()).check("/etc/hosts"));
        render(new Guardrail(new GuardrailOptions().withDeniedCommands(List.of("rm -rf"))).check("rm -rf /"));
        render(new CycleDetector(new CycleDetectorOptions()).record("get_weather"));
        render(CodeEvaluator.eval("2 + 2"));

        // ---- 6. Workflows, jobs and durable state ---------------------------------------
        var graph = new Graph(new GraphOptions().withEntry("plan"));
        graph.addNode("plan", Tour::planStep);
        graph.addNode("book", Tour::planStep, new WorkflowGraphAddNodeRequest().withRequiresApproval(true));
        graph.addEdge("plan", "book");
        graph.addEdge("book", "END");
        var workflow = new Workflow("trip-1", new WorkflowOptions());
        var paused = workflow.runGraph(graph, Map.of("city", "Oslo"));
        render(paused.getStatus());
        if (!GraphRunStatus.PENDING_APPROVAL.equals(paused.getStatus())) throw new IllegalStateException("the run did not pause for approval");
        workflow.approve(java.util.Objects.requireNonNull(paused.getSnapshotId()));
        persistence.saveSnapshot("snapshot-1", Map.of("snapshot_id", "snapshot-1", "status", "pending_approval",
            "pending_actions", List.of(Map.of("id", "call-1", "name", "delete_files", "arguments", Map.of("path", "/tmp/demo")))));
        render(new ApprovalSession(persistence, "snapshot-1", true, new ApprovalSessionOptions()).inspect().getBlocked());
        new SideEffect(persistence).execute("intent-1", "step-1", "send_email", SideEffectCapabilityTier.STABLE_IDEMPOTENCY,
            (args, c) -> Map.of("sent", true));
        var fleet = new Fleet(List.of(new Subagent("researcher", "Researches a topic.", Tour::research)), new FleetOptions());
        render(fleet.launch("researcher", "Rust FFI"));
        fleet.drain();
        render(fleet.list());

        // ---- 7. Messaging and protocols -------------------------------------------------
        var mailbox = new Mailbox(new MailboxOptions());
        mailbox.send("jobs", Map.of("id", 1));
        render(mailbox.pop());
        var durable = new Mailbox(new MailboxOptions().withPath("./mailbox.db"));
        durable.send("jobs", Map.of("id", 2));
        render(durable.pop());
        var router = new A2aRouter(new A2aRouterOptions());
        router.registerEndpoint("planner");
        var planner = new Tool("planner", "Plans a trip.", "", (ObjectNode args, Cancellation c) -> "planned");
        render(router.send(new A2aMessageInput().withSender("me").withRecipient("planner").withAction("plan")
            .withPayload(Map.of()), List.of(planner)));
        render(new McpServer(new McpServerOptions().withServerName("weather")).serveStdio(List.of(weather)));
        render(new McpClient(new McpClientOptions().withCommand("npx -y mcp-server-time")).tools());
        render(new AguiEvent().withEventType(AguiEventType.TOKEN).withData(Map.of("text", "Hi")).sse());
        render(new AguiStream().emit(AguiEventType.TOKEN));
        render(Trace.parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"));

        // ---- 8. Servers, evaluation and observability -----------------------------------
        var serve = new Tool("run", "Run the agent on a prompt.", "prompt: string", (ObjectNode args, Cancellation c) -> agent.run(args.get("prompt").asText()).getContent());
        render(new HttpServer(List.of(serve), new HttpServerOptionsInit()).start());
        render(new ControlPlaneServer(new ControlPlaneServerOptions().withPort(8787)).status());
        render(Evaluation.evaluateCase(Map.of("input", "2+2", "expected_output_contains", "4"), Map.of("content", "4")));
        EvalRun run = Evaluation.prepareRun(List.of(new EvalCase().withInput("2+2").withExpectedOutputContains("4")));
        run.recordCase(Map.of("content", "4"));
        render(run.finish());
        render(Decisions.decide("I want a refund.", List.of(new DecisionQuestion().withType("choice").withName("intent")
            .withInstructions("Pick the intent.").withChoices(List.of("refund", "question")))));
        render(new Metrics().snapshot());
        render(new OtelExporter(new OtelExporterOptions().withServiceName("demo").withExportToMemory(true)).exportedSpans());

        // ---- 9. Errors ------------------------------------------------------------------
        var deleteFiles = new Tool("delete_files", "Delete files.", "path: string", (args, c) -> "deleted").withRequiresApproval(true);
        try {
            new Agent().withModel("openai:gpt-4o").withTools(List.of(deleteFiles)).run("Delete the files in /tmp/demo.");
        } catch (ApprovalRequiredError error) {
            if (error.getDetails() != null) {
                render("needs approval: " + error.getDetails().getReason());
            }
        } finally {
            cancellation.cancel();
        }
    }
}
```

## Rust

```rust
//! Every public symbol of the proposed ish API in one program (Rust).
use ish_harness::errors::Error;
use ish_harness::types::{A2aMessageInput, AgentRunRequest, AguiEventType, DecisionQuestion, EvalCase, PlanStepUpdate, GraphRunStatus, SandboxCommand, SandboxCommandResult, SandboxDownload, SandboxUpload,
                         SecuritySanitizeRequest, WorkflowGraphAddNodeRequest,
                         SideEffectCapabilityTier};
use ish_harness::{
    A2aRouter, A2aRouterOptions, Agent, AgentRunResponse, AgentStream, AgentsMd, AgentsMdOptions, AguiEvent, AguiStream,
    ApprovalSession, ApprovalSessionOptions, AsyncSubagent, AsyncTool, BlobTable, BlobTableOptions, Cancellation, CodeEvaluator,
    Context, ContextOptions, ControlPlaneServer, ControlPlaneServerOptions, CycleDetector, CycleDetectorOptions, DataPolicy,
    DataPolicyOptions, Decisions, DocumentIndex, DocumentIndexOptions, EvalRun, Evaluation, EventBus, EventBusOptions, Fleet,
    FleetOptions, Graph, GraphOptions, Guardrail, GuardrailOptions, HttpServer, HttpServerOptionsInit, Mailbox, MailboxOptions,
    McpClient, McpClientOptions, McpServer, McpServerOptions, Memory, MemoryOptions, Metrics, Model, ModelConfig, ObjectTable,
    ObjectTableOptions, OtelExporter, OtelExporterOptions, Permissions, PermissionsOptions, Persistence, PersistenceOptions,
    Plan, ProviderKind, RemoteAgent, Sandbox, SandboxBackend, SandboxBackendOptions, SandboxOptions, Scratchpad, ScratchpadOptions, SecretMasker, SecretMaskerOptions,
    Security, SideEffect, Skills, StreamEvent, Subagent, Tool, Trace, Web, Workflow, WorkflowOptions,
};
use serde_json::{json, Map, Value};

type Args = Map<String, Value>;

// ---- 0. Output: every value is printed through one canonical rendering -----------------------
// Strings print as they are; everything else as compact JSON: sorted keys, no null members, integral numbers without a fraction.
fn render<T: serde::Serialize>(value: T) {
    fn quote(s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }
    fn text(v: &Value) -> String {
        match v {
            Value::Null => "null".to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
                (Some(i), _, _) => i.to_string(),
                (_, Some(u), _) => u.to_string(),
                (_, _, Some(f)) if f.fract() == 0.0 && f.abs() < 1e15 => (f as i64).to_string(),
                (_, _, Some(f)) => f.to_string(),
                _ => "null".to_string(),
            },
            Value::String(s) => quote(s),
            Value::Array(items) => format!("[{}]", items.iter().map(text).collect::<Vec<_>>().join(",")),
            Value::Object(members) => {
                let mut keys: Vec<&String> = members.iter().filter(|(_, m)| !m.is_null()).map(|(k, _)| k).collect();
                keys.sort();
                format!("{{{}}}", keys.iter().map(|k| format!("{}:{}", quote(k), text(&members[k.as_str()]))).collect::<Vec<_>>().join(","))
            }
        }
    }
    // A top-level `Vec<u8>` / `&[u8]` is binary: rendered as base64 text, the wire form (binary members of SDK types already serialize so).
    let name = std::any::type_name::<T>();
    let tree = serde_json::to_value(value).expect("a serializable value");
    let tree = match (&tree, matches!(name, "alloc::vec::Vec<u8>" | "&alloc::vec::Vec<u8>" | "&[u8]")) {
        (Value::Array(items), true) => {
            const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let bytes: Vec<u8> = items.iter().map(|b| b.as_u64().unwrap_or(0) as u8).collect();
            let mut out = String::new();
            for chunk in bytes.chunks(3) {
                let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
                for i in 0..4 {
                    if i <= chunk.len() { out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char) } else { out.push('=') }
                }
            }
            Value::String(out)
        }
        _ => tree,
    };
    match tree {
        Value::String(s) => println!("{s}"),
        other => println!("{}", text(&other)),
    }
}

// ---- 1. Tools and subagents: plain functions --------------------------------------------
fn get_weather(args: Args, _: Cancellation) -> Result<String, Error> { Ok(format!("Sunny in {}", args["city"])) }
async fn fetch_page(args: Args, _: Cancellation) -> Result<String, Error> {
    Web::fetch_page_async(args["url"].as_str().unwrap_or_default()).await
}
fn research(args: Args, _: Cancellation) -> Result<String, Error> { Ok(format!("Notes on {}", args["prompt"].as_str().unwrap_or_default())) }
async fn edit(_: Args, _: Cancellation) -> Result<&'static str, Error> { Ok("Looks good.") }
fn plan_step(args: Args, _: Cancellation) -> Result<Value, Error> { Ok(json!({"city": args["city"], "days": 3})) }

#[tokio::main]
async fn main() -> Result<(), Error> {
    let weather = Tool::new("get_weather", "Current weather for a city.", "city: string", get_weather);
    let page = AsyncTool::new("fetch_page", "Fetch a web page.", "url: string", fetch_page).read_only(true);

    // ---- 2. The agent: one value; objects and strings are members -----------------------
    let (context, memory, plan, events) = (Context::new(ContextOptions::new())?, Memory::new(MemoryOptions::new())?, Plan::new()?, EventBus::new(EventBusOptions::new())?);
    let sandbox = Sandbox::new(SandboxOptions::new().root_dir("./work"))?;
    let persistence = Persistence::new(PersistenceOptions::new().path("ish.db"))?;

    let agent = Agent::new()
        .name("assistant")
        .model("openai:gpt-4o")
        .instructions("You are a helpful assistant.")
        .tools([&weather, &page])
        .subagents([Subagent::new("researcher", "Researches a topic.", research), AsyncSubagent::new("editor", "Edits a draft.", edit)])
        .context(&context).memory(&memory).sandbox(&sandbox).plan(&plan).event_bus(&events).persistence(&persistence)
        .skill_paths(["./skills"]).mcp_servers(["npx -y mcp-server-time"]).web(true).max_turns(12);

    let result: AgentRunResponse = agent.run("What's the weather in Oslo?")?;
    render(result.content);
    render(agent.run_with("And tomorrow?", AgentRunRequest::new().history(&result.history))?.content);

    let cancellation = Cancellation::new();
    let stream: AgentStream = agent.stream_with("Plan a trip to Oslo.", AgentRunRequest::new().cancellation(&cancellation))?;
    while let Some(event) = stream.next()? {
        let event: StreamEvent = event;
        render(event.event_type);
    }
    render(stream.result()?.content);

    render(agent.run_async("Fetch https://example.com and summarise it.").await?.content);

    let _precise = Agent::new().model_config(ModelConfig::new().provider(ProviderKind::OPENAI_RESPONSES).name("gpt-5").timeout(180.0));
    render(Model::new("openai:gpt-4o").generate("Say hello.")?);
    render(RemoteAgent::new().url("https://agents.example.com/a2a").run("Summarise today's tickets.")?);

    // ---- 3. State the agent reads and writes --------------------------------------------
    context.set("plan", json!({"steps": 3}))?;
    render(context.get("plan")?);
    memory.store("policy", "All changes need a review.")?;
    render(memory.prompt_text()?);
    sandbox.write_file("notes.txt", "hello")?;
    render(sandbox.read_file("notes.txt")?);
    render(sandbox.execute("ls")?);
    let apart = SandboxBackend::new(
        SandboxBackendOptions::new()
            .execute(|_command: SandboxCommand| Ok(SandboxCommandResult::new().output("").exit_code(0))) // the application runs the command where it wants
            .upload_files(|_upload: SandboxUpload| Ok(vec![]))
            .download_files(|_download: SandboxDownload| Ok(vec![]))
            .working_dir("/work"),
    )?;
    render(Sandbox::new(SandboxOptions::new().backend(&apart))?.working_dir()?);
    plan.update_steps([PlanStepUpdate::new().title("Research").status("done")])?;
    render(plan.markdown()?);
    events.subscribe("orders.*")?;
    events.publish("orders.created", json!({"id": 1}))?;
    let skills = Skills::new()?;
    skills.add_search_path("./skills")?;
    render(skills.activate("data-analyst")?.content);

    // ---- 4. Documents and notes ---------------------------------------------------------
    render(DocumentIndex::new("./docs/guide.md", DocumentIndexOptions::new())?.search("install")?);
    let pad = Scratchpad::new(ScratchpadOptions::new())?;
    pad.set("draft", "v1")?;
    render(pad.get("draft")?);
    render(AgentsMd::new(AgentsMdOptions::new().path("AGENTS.md"))?.load()?);

    // ---- 5. Data, security and policy ----------------------------------------------------
    let objects = ObjectTable::new(ObjectTableOptions::new())?;
    render(objects.get(&objects.store("large tool output")?)?);
    let blobs = BlobTable::new(BlobTableOptions::new())?;
    render(blobs.get(&blobs.store("report body")?.reference)?);
    let masker = SecretMasker::new(SecretMaskerOptions::new())?;
    masker.register("sk-live-123")?;
    render(masker.mask("key is sk-live-123")?);
    render(Security::sanitize_with("mail me at ann@example.com", SecuritySanitizeRequest::new().mask_pii(true))?);
    render(DataPolicy::new(DataPolicyOptions::new())?.check("fetch_page", "send_email")?);
    render(Permissions::new(PermissionsOptions::new())?.check("/etc/hosts")?);
    render(Guardrail::new(GuardrailOptions::new().denied_commands(["rm -rf"]))?.check("rm -rf /")?);
    render(CycleDetector::new(CycleDetectorOptions::new())?.record("get_weather")?);
    render(CodeEvaluator::eval("2 + 2")?);

    // ---- 6. Workflows, jobs and durable state --------------------------------------------
    let graph = Graph::new(GraphOptions::new().entry("plan"))?;
    graph.add_node("plan", plan_step)?;
    graph.add_node_with("book", plan_step, WorkflowGraphAddNodeRequest::new().requires_approval(true))?;
    graph.add_edge("plan", "book")?;
    graph.add_edge("book", "END")?;
    let workflow = Workflow::new("trip-1", WorkflowOptions::new())?;
    let paused = workflow.run_graph(&graph, json!({"city": "Oslo"}))?;
    render(&paused.status);
    assert!(paused.status == GraphRunStatus::PENDING_APPROVAL, "the run did not pause for approval");
    workflow.approve(paused.snapshot_id.as_deref().expect("a paused run has a snapshot_id"))?;
    persistence.save_snapshot("snapshot-1", json!({"snapshot_id": "snapshot-1", "status": "pending_approval",
        "pending_actions": [{"id": "call-1", "name": "delete_files", "arguments": {"path": "/tmp/demo"}}]}))?;
    render(ApprovalSession::new(&persistence, "snapshot-1", true, ApprovalSessionOptions::new())?.inspect()?.blocked);
    SideEffect::new(&persistence).execute("intent-1", "step-1", "send_email",
        SideEffectCapabilityTier::STABLE_IDEMPOTENCY, |_: Args, _: Cancellation| Ok(json!({"sent": true})))?;
    let fleet = Fleet::new([Subagent::new("researcher", "Researches a topic.", research)], FleetOptions::new())?;
    render(fleet.launch("researcher", "Rust FFI")?);
    fleet.drain()?;
    render(fleet.list()?);

    // ---- 7. Messaging and protocols ------------------------------------------------------
    let mailbox = Mailbox::new(MailboxOptions::new())?;
    mailbox.send("jobs", json!({"id": 1}))?;
    render(mailbox.pop()?);
    let durable = Mailbox::new(MailboxOptions::new().path("./mailbox.db"))?;
    durable.send("jobs", json!({"id": 2}))?;
    render(durable.pop()?);
    let router = A2aRouter::new(A2aRouterOptions::new())?;
    router.register_endpoint("planner")?;
    let planner = Tool::new("planner", "Plans a trip.", "", |_: Args, _: Cancellation| Ok("planned"));
    render(router.send(A2aMessageInput::new().sender("me").recipient("planner").action("plan").payload(json!({})), [&planner])?);
    render(McpServer::new(McpServerOptions::new().server_name("weather"))?.serve_stdio([&weather])?);
    render(McpClient::new(McpClientOptions::new().command("npx -y mcp-server-time"))?.tools()?);
    render(AguiEvent::new().event_type(AguiEventType::TOKEN).data(json!({"text": "Hi"})).sse()?);
    render(AguiStream::new()?.emit(AguiEventType::TOKEN)?);
    render(Trace::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")?);

    // ---- 8. Servers, evaluation and observability ----------------------------------------
    let served = agent.clone();
    let serve = Tool::new("run", "Run the agent on a prompt.", "prompt: string", move |args: Args, _: Cancellation| {
        Ok(served.run(args["prompt"].as_str().unwrap_or_default())?.content)
    });
    render(HttpServer::new([&serve], HttpServerOptionsInit::new())?.start()?);
    render(ControlPlaneServer::new(ControlPlaneServerOptions::new().port(8787))?.status()?);
    render(Evaluation::evaluate_case(json!({"input": "2+2", "expected_output_contains": "4"}), json!({"content": "4"}))?);
    let run: EvalRun = Evaluation::prepare_run([EvalCase::new().input("2+2").expected_output_contains("4")])?;
    run.record_case(json!({"content": "4"}))?;
    render(run.finish()?);
    let question = DecisionQuestion::new().r#type("choice").name("intent").instructions("Pick the intent.").choices(["refund", "question"]);
    render(Decisions::decide("I want a refund.", [question])?);
    render(Metrics::new()?.snapshot()?);
    render(OtelExporter::new(OtelExporterOptions::new().service_name("demo").export_to_memory(true))?.exported_spans()?);

    // ---- 9. Errors -------------------------------------------------------------------------
    let delete_files = Tool::new("delete_files", "Delete files.", "path: string", |_: Args, _: Cancellation| Ok("deleted"))
        .requires_approval(true);
    let outcome = Agent::new().model("openai:gpt-4o").tools([&delete_files]).run("Delete the files in /tmp/demo.");
    if let Err(Error::ApprovalRequired(error)) = outcome {
        if let Some(details) = &error.details {
            render(format!("needs approval: {}", details.reason));
        }
    }
    cancellation.cancel();
    Ok(())
}
```

