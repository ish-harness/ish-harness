# Tour: every public symbol in one script per language

This companion to [the simple API proposal](simple-agent-api.md) writes one program per SDK that uses every public symbol
of the proposed surface after rules 1–22: the 57 top-level names (`Agent`, `Tool`, `AsyncTool`, `Subagent`,
`AsyncSubagent`, `Model`, `Trace`, the 45 public classes, `Cancellation`, `AgentStream`, `AgentRunResponse`, `StreamEvent`,
`ModelConfig`, `ProviderKind`) and the two namespaces, `types` and `errors`. Every class appears at least once, built and
called the simplest way the rules allow. Coverage is per symbol, not per method: the [before/after list](simple-api-before-after.md)
has every method.

The six programs do the same things in the same order, section by section. Nothing here is implemented yet, and none of
it has been compiled: it is the target the generator has to produce.

What to look for, in every language:

- **No setup.** No client, runtime or options object is opened, passed or closed (rule 1).
- **Objects are values.** Every class is built from its members, like `Agent`; Rust creates the handle on first use, so
  construction cannot fail (rule 19).
- **Calls take what they need.** Required members are positional (rules 4, 20); optional ones are named arguments in
  Python, TypeScript and C#, and a request literal in Go, Java and Rust only when one is actually set (rule 16).
- **No empty objects.** Stateless classes are called statically: `Security.sanitize`, `CodeEvaluator.eval_code`,
  `Evaluation.evaluate_case`, `Decisions.decide`, `WebTools.fetch_page`, `HttpServerPolicy.json_body`, `Trace.parse` (rule 17).
- **Plain functions and strings.** Tools, subagents, graph nodes and side effects are functions; models, skills and MCP
  servers are strings on `Agent` (rules 6, 7, 12, 18).

The only differences between the six are rows of the host-ergonomics table: case, construction syntax, error handling
(`must` in Go, `?` in Rust), the async model, enum spelling (Java and Rust write `AguiEventType.TOKEN`, the others may
write `"token"`), and the Go cell of "Tool kinds" (`ish.Tool{..., Async: true}`).

## Python

```python
"""Every public symbol of the proposed ish API in one script (Python)."""
import asyncio

from ish import (
    A2aRouter, AcpServer, Agent, AgentRunResponse, AgentStream, AgentsMd, AguiEvent, AguiStream, ApprovalSession,
    AsyncJobStore, AsyncSubagent, AsyncTool, BlobTable, Bm25Index, BoundedMailbox, Cancellation, CodeEvaluator, Context,
    ControlPlaneServer, CycleDetector, DataPolicy, Decisions, DocumentIndex, DurableMailbox, Evaluation, EventBus, Fleet,
    Graph, Guardrail, HttpServer, HttpServerPolicy, McpClient, McpServer, McpToolSet, Memory, Metrics, Model, ModelConfig,
    ObjectTable, Otel, Permissions, Persistence, Plan, ProviderKind, RemoteAgent, Sandbox, Scratchpad, SecretMasker,
    Security, SideEffect, Skills, StreamEvent, Subagent, Tool, Trace, WebTools, Workflow, errors, types,
)

# ---- 1. Tools and subagents: plain functions --------------------------------------------
def get_weather(arguments, cancellation):
    return f"Sunny in {arguments['city']}"

async def fetch_page(arguments, cancellation):
    return await WebTools.fetch_page_async(arguments["url"])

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
    context=context, memory=memory, sandbox=sandbox, plan=plan, events=events, persistence=persistence,
    skill_paths=["./skills"], mcp_servers=["npx -y mcp-server-time"], web=True, max_turns=12,
)

result: AgentRunResponse = agent.run("What's the weather in Oslo?")
print(result.content)
print(agent.run("And tomorrow?", history=result.history).content)

cancellation = Cancellation()
stream: AgentStream = agent.stream("Plan a trip to Oslo.", cancellation)
for event in stream:
    event: StreamEvent
    print(event.event_type)
print(stream.result().content)

async def main():
    print((await agent.run_async("Fetch https://example.com and summarise it.")).content)

asyncio.run(main())

precise = Agent(model_config=ModelConfig(provider=ProviderKind.OPENAI_RESPONSES, name="gpt-5", timeout=180.0))
print(Model(model="openai:gpt-4o").generate([{"role": "user", "content": "Say hello."}]))
print(RemoteAgent(url="https://agents.example.com/a2a").run("Summarise today's tickets."))

# ---- 3. State the agent reads and writes ------------------------------------------------
context.set("plan", {"steps": 3})
print(context.get("plan"))
memory.store("policy", "All changes need a review.")
print(memory.prompt_text())
sandbox.write_file("notes.txt", "hello")
print(sandbox.read_file("notes.txt"), sandbox.execute("ls"))
plan.update_steps([types.PlanStepUpdate(title="Research", status="done")])
print(plan.markdown())
events.subscribe("orders.*")
events.publish("orders.created", {"id": 1})
skills = Skills()
skills.add_search_path("./skills")
print(skills.activate("data-analyst").content)

# ---- 4. Documents and notes -------------------------------------------------------------
print(DocumentIndex("./docs/guide.md").search("install"))
bm25 = Bm25Index()
bm25.add_document("Rust owns the agent loop.")
print(bm25.num_docs())
pad = Scratchpad()
pad.set("draft", "v1")
print(pad.get("draft"))
print(AgentsMd(path="AGENTS.md").load())

# ---- 5. Data, security and policy -------------------------------------------------------
objects = ObjectTable()
print(objects.get(objects.store("large tool output")))
blobs = BlobTable()
print(blobs.get(blobs.store("report body").reference))
masker = SecretMasker()
masker.register("sk-live-123")
print(masker.mask("key is sk-live-123"))
print(Security.sanitize("mail me at a@b.c", mask_pii=True))
print(DataPolicy().check("fetch_page", "send_email"))
print(Permissions().explain("write", "/etc/hosts"))
print(Guardrail(denied_commands=["rm -rf"]).check("rm -rf /"))
print(CycleDetector().record("get_weather"))
print(CodeEvaluator.eval_code("2 + 2"))

# ---- 6. Workflows, jobs and durable state -----------------------------------------------
def plan_step(arguments, cancellation):
    return {"city": arguments["city"], "days": 3}

graph = Graph()
graph.add_node("plan", plan_step)
graph.add_node("book", plan_step)
graph.add_edge("plan", "book")
workflow = Workflow("trip-1")
print(workflow.run_graph(graph, {"city": "Oslo"}))
workflow.approve("snapshot-1")
print(ApprovalSession(persistence, "snapshot-1").inspect())
SideEffect(persistence).execute("intent-1", "step-1", "send_email", "stable_idempotency",
                                lambda arguments, cancellation: {"sent": True})
fleet = Fleet([Tool("researcher", "Researches a topic.", "prompt: string", research)])
print(fleet.launch("researcher", "Rust FFI"))
print(AsyncJobStore().list())

# ---- 7. Messaging and protocols ---------------------------------------------------------
mailbox = BoundedMailbox()
mailbox.send("jobs", {"id": 1})
print(mailbox.pop())
durable = DurableMailbox("./mailbox.db")
durable.send("jobs", {"id": 2})
print(durable.pop())
router = A2aRouter()
router.register_endpoint("planner")
print(router.send(types.A2aMessage(sender="me", recipient="planner", action="plan", payload={}), [weather]))
print(AcpServer().serve_rpc('{"jsonrpc": "2.0", "id": 1, "method": "initialize"}', [weather]))
print(McpServer(server_name="weather").serve_stdio([weather]))
print(McpClient(command="npx -y mcp-server-time").list_tools())
print(McpToolSet(command="npx -y mcp-server-time").tools())
print(AguiEvent(event_type="token", data={"text": "Hi"}).sse())
print(AguiStream().emit("token"))
print(Trace.parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"))

# ---- 8. Servers, evaluation and observability -------------------------------------------
print(HttpServer([weather]).start())
print(HttpServerPolicy.json_body({"ok": True}))
print(ControlPlaneServer(port=8787).status())
print(Evaluation.evaluate_case({"input": "2+2", "expected": "4"}, "4"))
print(Decisions.decide("I want a refund.", [types.DecisionQuestion(
    type="choice", name="intent", instructions="Pick the intent.", choices=["refund", "question"])]))
print(Metrics().snapshot())
print(Otel(service_name="demo", export_to_memory=True).exported_spans())

# ---- 9. Errors --------------------------------------------------------------------------
delete_files = Tool("delete_files", "Delete files.", "path: string", lambda arguments, cancellation: "deleted",
                    requires_approval=True)
try:
    Agent(model="openai:gpt-4o", tools=[delete_files]).run("Delete the files in /tmp/demo.")
except errors.ApprovalRequiredError as error:
    print("needs approval:", error.details.reason)
finally:
    cancellation.cancel()
```

## TypeScript

```ts
// Every public symbol of the proposed ish API in one script (TypeScript).
import {
  A2aRouter, AcpServer, Agent, AgentRunResponse, AgentStream, AgentsMd, AguiEvent, AguiStream, ApprovalSession,
  AsyncJobStore, AsyncSubagent, AsyncTool, BlobTable, Bm25Index, BoundedMailbox, Cancellation, CodeEvaluator, Context,
  ControlPlaneServer, CycleDetector, DataPolicy, Decisions, DocumentIndex, DurableMailbox, Evaluation, EventBus, Fleet,
  Graph, Guardrail, HttpServer, HttpServerPolicy, McpClient, McpServer, McpToolSet, Memory, Metrics, Model, ModelConfig,
  ObjectTable, Otel, Permissions, Persistence, Plan, ProviderKind, RemoteAgent, Sandbox, Scratchpad, SecretMasker,
  Security, SideEffect, Skills, StreamEvent, Subagent, Tool, Trace, WebTools, Workflow, errors, types,
} from "ish-harness";

// ---- 1. Tools and subagents: plain functions --------------------------------------------
const getWeather = (args: Record<string, unknown>) => `Sunny in ${args.city}`;
const fetchPage = async (args: Record<string, unknown>) => await WebTools.fetchPageAsync(String(args.url));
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
  context, memory, sandbox, plan, events, persistence,
  skill_paths: ["./skills"], mcp_servers: ["npx -y mcp-server-time"], web: true, max_turns: 12,
});

const result: AgentRunResponse = agent.run("What's the weather in Oslo?");
console.log(result.content);
console.log(agent.run("And tomorrow?", undefined, { history: result.history }).content);

const cancellation = new Cancellation();
const stream: AgentStream = agent.stream("Plan a trip to Oslo.", cancellation);
for (const event of stream as Iterable<StreamEvent>) console.log(event.event_type);
console.log(stream.result()?.content);

console.log((await agent.runAsync("Fetch https://example.com and summarise it.")).content);

const config: ModelConfig = { provider: ProviderKind.OPENAI_RESPONSES, name: "gpt-5", timeout: 180 };
const precise = new Agent({ model_config: config });
console.log(new Model({ model: "openai:gpt-4o" }).generate([{ role: "user", content: "Say hello." }]));
console.log(new RemoteAgent({ url: "https://agents.example.com/a2a" }).run("Summarise today's tickets."));

// ---- 3. State the agent reads and writes ------------------------------------------------
context.set("plan", { steps: 3 });
console.log(context.get("plan"));
memory.store("policy", "All changes need a review.");
console.log(memory.promptText());
sandbox.writeFile("notes.txt", "hello");
console.log(sandbox.readFile("notes.txt"), sandbox.execute("ls"));
plan.updateSteps([{ title: "Research", status: "done" }]);
console.log(plan.markdown());
events.subscribe("orders.*");
events.publish("orders.created", { id: 1 });
const skills = new Skills();
skills.addSearchPath("./skills");
console.log(skills.activate("data-analyst").content);

// ---- 4. Documents and notes -------------------------------------------------------------
console.log(new DocumentIndex({ source: "./docs/guide.md" }).search("install"));
const bm25 = new Bm25Index();
bm25.addDocument("Rust owns the agent loop.");
console.log(bm25.numDocs());
const pad = new Scratchpad();
pad.set("draft", "v1");
console.log(pad.get("draft"));
console.log(new AgentsMd({ path: "AGENTS.md" }).load());

// ---- 5. Data, security and policy -------------------------------------------------------
const objects = new ObjectTable();
console.log(objects.get(objects.store("large tool output")));
const blobs = new BlobTable();
console.log(blobs.get(blobs.store("report body").reference));
const masker = new SecretMasker();
masker.register("sk-live-123");
console.log(masker.mask("key is sk-live-123"));
console.log(Security.sanitize("mail me at a@b.c", { mask_pii: true }));
console.log(new DataPolicy().check("fetch_page", "send_email"));
console.log(new Permissions().explain("write", "/etc/hosts"));
console.log(new Guardrail({ denied_commands: ["rm -rf"] }).check("rm -rf /"));
console.log(new CycleDetector().record("get_weather"));
console.log(CodeEvaluator.evalCode("2 + 2"));

// ---- 6. Workflows, jobs and durable state -----------------------------------------------
const planStep = (args: Record<string, unknown>) => ({ city: args.city, days: 3 });
const graph = new Graph();
graph.addNode("plan", planStep);
graph.addNode("book", planStep);
graph.addEdge("plan", "book");
const workflow = new Workflow({ workflow_id: "trip-1" });
console.log(workflow.runGraph(graph, { city: "Oslo" }));
workflow.approve("snapshot-1");
console.log(new ApprovalSession({ persistence, snapshot_id: "snapshot-1" }).inspect());
new SideEffect({ persistence }).execute("intent-1", "step-1", "send_email", "stable_idempotency", () => ({ sent: true }));
const fleet = new Fleet({ tools: [new Tool("researcher", "Researches a topic.", "prompt: string", research)] });
console.log(fleet.launch("researcher", "Rust FFI"));
console.log(new AsyncJobStore().list());

// ---- 7. Messaging and protocols ---------------------------------------------------------
const mailbox = new BoundedMailbox();
mailbox.send("jobs", { id: 1 });
console.log(mailbox.pop());
const durable = new DurableMailbox({ path: "./mailbox.db" });
durable.send("jobs", { id: 2 });
console.log(durable.pop());
const router = new A2aRouter();
router.registerEndpoint("planner");
console.log(router.send({ sender: "me", recipient: "planner", action: "plan", payload: {} }, [weather]));
console.log(new AcpServer().serveRpc('{"jsonrpc": "2.0", "id": 1, "method": "initialize"}', [weather]));
console.log(new McpServer({ server_name: "weather" }).serveStdio([weather]));
console.log(new McpClient({ command: "npx -y mcp-server-time" }).listTools());
console.log(new McpToolSet({ command: "npx -y mcp-server-time" }).tools());
console.log(new AguiEvent({ event_type: "token", data: { text: "Hi" } }).sse());
console.log(new AguiStream().emit("token"));
console.log(Trace.parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"));

// ---- 8. Servers, evaluation and observability -------------------------------------------
console.log(new HttpServer({ tools: [weather] }).start());
console.log(HttpServerPolicy.jsonBody({ ok: true }));
console.log(new ControlPlaneServer({ port: 8787 }).status());
console.log(Evaluation.evaluateCase({ input: "2+2", expected: "4" }, "4"));
console.log(Decisions.decide("I want a refund.",
  [{ type: "choice", name: "intent", instructions: "Pick the intent.", choices: ["refund", "question"] }]));
console.log(new Metrics().snapshot());
console.log(new Otel({ service_name: "demo", export_to_memory: true }).exportedSpans());

// ---- 9. Errors --------------------------------------------------------------------------
const deleteFiles = new Tool("delete_files", "Delete files.", "path: string", () => "deleted", { requires_approval: true });
try {
  new Agent({ model: "openai:gpt-4o", tools: [deleteFiles] }).run("Delete the files in /tmp/demo.");
} catch (error) {
  if (error instanceof errors.ApprovalRequiredError) console.log("needs approval:", error.details.reason);
} finally {
  cancellation.cancel();
}
```

## Go

```go
// Every public symbol of the proposed ish API in one program (Go).
package main

import (
	"errors"
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func must[T any](value T, err error) T {
	if err != nil {
		panic(err)
	}
	return value
}

// ---- 1. Tools and subagents: plain functions --------------------------------------------
func getWeather(args map[string]any, _ *ish.Cancellation) (any, error) {
	return fmt.Sprintf("Sunny in %v", args["city"]), nil
}

func fetchPage(args map[string]any, _ *ish.Cancellation) (any, error) {
	return ish.WebTools.FetchPage(fmt.Sprint(args["url"]))
}

func research(args map[string]any, _ *ish.Cancellation) (any, error) {
	return fmt.Sprintf("Notes on %v", args["prompt"]), nil
}

func edit(map[string]any, *ish.Cancellation) (any, error) { return "Looks good.", nil }

func planStep(args map[string]any, _ *ish.Cancellation) (any, error) {
	return map[string]any{"city": args["city"], "days": 3}, nil
}

func main() {
	weather := ish.Tool{Name: "get_weather", Description: "Current weather for a city.", Parameters: "city: string", Run: getWeather}
	page := ish.Tool{Name: "fetch_page", Description: "Fetch a web page.", Parameters: "url: string", Run: fetchPage, ReadOnly: true, Async: true}

	// ---- 2. The agent: one value; objects and strings are members -----------------------
	context, memory, plan, events := &ish.Context{}, &ish.Memory{}, &ish.Plan{}, &ish.EventBus{}
	sandbox := &ish.Sandbox{RootDir: "./work"}
	persistence := &ish.Persistence{Path: "ish.db"}

	agent := ish.Agent{
		Name:         "assistant",
		Model:        "openai:gpt-4o",
		Instructions: "You are a helpful assistant.",
		Tools:        []ish.Tool{weather, page},
		Subagents: []ish.Subagent{
			ish.Subagent{Name: "researcher", Description: "Researches a topic.", Run: research},
			ish.Subagent{Name: "editor", Description: "Edits a draft.", Run: edit, Async: true},
		},
		Context: context, Memory: memory, Sandbox: sandbox, Plan: plan, Events: events, Persistence: persistence,
		SkillPaths: []string{"./skills"}, McpServers: []string{"npx -y mcp-server-time"}, Web: true, MaxTurns: ish.Ptr(12),
	}

	var result ish.AgentRunResponse = must(agent.Run("What's the weather in Oslo?"))
	fmt.Println(result.Content)
	fmt.Println(must(agent.RunWith("And tomorrow?", nil, types.AgentRunRequest{History: result.History})).Content)

	cancellation := ish.NewCancellation()
	var stream *ish.AgentStream = must(agent.StreamWith("Plan a trip to Oslo.", cancellation, types.AgentRunRequest{}))
	for event := range stream.Events() {
		var e ish.StreamEvent = event
		fmt.Println(e.EventType)
	}
	fmt.Println(must(stream.Result()).Content)

	fmt.Println(must(agent.RunAsync("Fetch https://example.com and summarise it.").Wait()).Content)

	precise := ish.Agent{ModelConfig: &ish.ModelConfig{Provider: ish.ProviderKindOpenaiResponses, Name: "gpt-5", Timeout: ish.Ptr(180.0)}}
	_ = precise
	fmt.Println(must(ish.Model{Model: "openai:gpt-4o"}.Generate([]any{map[string]any{"role": "user", "content": "Say hello."}})))
	fmt.Println(must(ish.RemoteAgent{URL: "https://agents.example.com/a2a"}.Run("Summarise today's tickets.")))

	// ---- 3. State the agent reads and writes --------------------------------------------
	must(context.Set("plan", map[string]any{"steps": 3}))
	fmt.Println(must(context.Get("plan")))
	must(memory.Store("policy", "All changes need a review."))
	fmt.Println(must(memory.PromptText()))
	must(sandbox.WriteFile("notes.txt", "hello"))
	fmt.Println(must(sandbox.ReadFile("notes.txt")), must(sandbox.Execute("ls")))
	must(plan.UpdateSteps([]types.PlanStepUpdate{{Title: "Research", Status: "done"}}))
	fmt.Println(must(plan.Markdown()))
	must(events.Subscribe("orders.*"))
	must(events.Publish("orders.created", map[string]any{"id": 1}))
	skills := &ish.Skills{}
	must(skills.AddSearchPath("./skills"))
	fmt.Println(must(skills.Activate("data-analyst")).Content)

	// ---- 4. Documents and notes ---------------------------------------------------------
	fmt.Println(must((&ish.DocumentIndex{Source: "./docs/guide.md"}).Search("install")))
	bm25 := &ish.Bm25Index{}
	must(bm25.AddDocument("Rust owns the agent loop."))
	fmt.Println(must(bm25.NumDocs()))
	pad := &ish.Scratchpad{}
	must(pad.Set("draft", "v1"))
	fmt.Println(must(pad.Get("draft")))
	fmt.Println(must((&ish.AgentsMd{Path: "AGENTS.md"}).Load()))

	// ---- 5. Data, security and policy ----------------------------------------------------
	objects := &ish.ObjectTable{}
	fmt.Println(must(objects.Get(must(objects.Store("large tool output")))))
	blobs := &ish.BlobTable{}
	fmt.Println(must(blobs.Get(must(blobs.Store("report body")).Reference)))
	masker := &ish.SecretMasker{}
	must(masker.Register("sk-live-123"))
	fmt.Println(must(masker.Mask("key is sk-live-123")))
	fmt.Println(must(ish.Security.SanitizeWith("mail me at a@b.c", types.SecuritySanitizeRequest{MaskPii: true})))
	fmt.Println(must((&ish.DataPolicy{}).Check("fetch_page", "send_email")))
	fmt.Println(must((&ish.Permissions{}).Explain("write", "/etc/hosts")))
	fmt.Println(must((&ish.Guardrail{DeniedCommands: []string{"rm -rf"}}).Check("rm -rf /")))
	fmt.Println(must((&ish.CycleDetector{}).Record("get_weather")))
	fmt.Println(must(ish.CodeEvaluator.EvalCode("2 + 2")))

	// ---- 6. Workflows, jobs and durable state --------------------------------------------
	graph := &ish.Graph{}
	must(graph.AddNode("plan", planStep))
	must(graph.AddNode("book", planStep))
	must(graph.AddEdge("plan", "book"))
	workflow := &ish.Workflow{WorkflowID: "trip-1"}
	fmt.Println(must(workflow.RunGraph(graph, map[string]any{"city": "Oslo"})))
	must(workflow.Approve("snapshot-1"))
	fmt.Println(must((&ish.ApprovalSession{Persistence: persistence, SnapshotID: "snapshot-1"}).Inspect()))
	must((&ish.SideEffect{Persistence: persistence}).Execute("intent-1", "step-1", "send_email", "stable_idempotency",
		func(map[string]any, *ish.Cancellation) (any, error) { return map[string]any{"sent": true}, nil }))
	fleet := &ish.Fleet{Tools: []ish.Tool{ish.Tool{Name: "researcher", Description: "Researches a topic.", Parameters: "prompt: string", Run: research}}}
	fmt.Println(must(fleet.Launch("researcher", "Rust FFI")))
	fmt.Println(must((&ish.AsyncJobStore{}).List()))

	// ---- 7. Messaging and protocols ------------------------------------------------------
	mailbox := &ish.BoundedMailbox{}
	must(mailbox.Send("jobs", map[string]any{"id": 1}))
	fmt.Println(must(mailbox.Pop()))
	durable := &ish.DurableMailbox{Path: "./mailbox.db"}
	must(durable.Send("jobs", map[string]any{"id": 2}))
	fmt.Println(must(durable.Pop()))
	router := &ish.A2aRouter{}
	must(router.RegisterEndpoint("planner"))
	fmt.Println(must(router.Send(types.A2aMessage{Sender: "me", Recipient: "planner", Action: "plan", Payload: map[string]any{}},
		[]ish.Tool{weather})))
	fmt.Println(must((&ish.AcpServer{}).ServeRpc(`{"jsonrpc": "2.0", "id": 1, "method": "initialize"}`, []ish.Tool{weather})))
	fmt.Println(must((&ish.McpServer{ServerName: "weather"}).ServeStdio([]ish.Tool{weather})))
	fmt.Println(must((&ish.McpClient{Command: "npx -y mcp-server-time"}).ListTools()))
	fmt.Println(must((&ish.McpToolSet{Command: "npx -y mcp-server-time"}).Tools()))
	fmt.Println(must(ish.AguiEvent{EventType: "token", Data: map[string]any{"text": "Hi"}}.Sse()))
	fmt.Println(must((&ish.AguiStream{}).Emit("token")))
	fmt.Println(must(ish.Trace.Parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")))

	// ---- 8. Servers, evaluation and observability ----------------------------------------
	fmt.Println(must((&ish.HttpServer{Tools: []ish.Tool{weather}}).Start()))
	fmt.Println(must(ish.HttpServerPolicy.JsonBody(map[string]any{"ok": true})))
	fmt.Println(must((&ish.ControlPlaneServer{Port: ish.Ptr(8787)}).Status()))
	fmt.Println(must(ish.Evaluation.EvaluateCase(map[string]any{"input": "2+2", "expected": "4"}, "4")))
	fmt.Println(must(ish.Decisions.Decide("I want a refund.", []types.DecisionQuestion{{Type: "choice", Name: "intent",
		Instructions: "Pick the intent.", Choices: []string{"refund", "question"}}})))
	fmt.Println(must((&ish.Metrics{}).Snapshot()))
	fmt.Println(must((&ish.Otel{ServiceName: "demo", ExportToMemory: true}).ExportedSpans()))

	// ---- 9. Errors -------------------------------------------------------------------------
	deleteFiles := ish.Tool{Name: "delete_files", Description: "Delete files.", Parameters: "path: string", RequiresApproval: true,
		Run: func(map[string]any, *ish.Cancellation) (any, error) { return "deleted", nil }}
	_, err := ish.Agent{Model: "openai:gpt-4o", Tools: []ish.Tool{deleteFiles}}.Run("Delete the files in /tmp/demo.")
	var approval *isherrors.ApprovalRequiredError
	if errors.As(err, &approval) {
		fmt.Println("needs approval:", approval.Details.Reason)
	}
	cancellation.Cancel()
}
```

## C#

```csharp
// Every public symbol of the proposed ish API in one program (C#).
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

// ---- 1. Tools and subagents: plain functions --------------------------------------------
static object GetWeather(JsonObject args, Cancellation c) => $"Sunny in {args["city"]}";
static async Task<object> FetchPage(JsonObject args, Cancellation c) => await WebTools.FetchPageAsync((string)args["url"]!);
static object Research(JsonObject args, Cancellation c) => $"Notes on {args["prompt"]}";
static Task<object> Edit(JsonObject args, Cancellation c) => Task.FromResult<object>("Looks good.");
static object PlanStep(JsonObject args, Cancellation c) => new { city = (string?)args["city"], days = 3 };

var weather = new Tool("get_weather", "Current weather for a city.", "city: string", GetWeather);
var page = new AsyncTool("fetch_page", "Fetch a web page.", "url: string", FetchPage, readOnly: true);

// ---- 2. The agent: one value; objects and strings are members ---------------------------
var (context, memory, plan, events) = (new Context(), new Memory(), new Plan(), new EventBus());
var sandbox = new Sandbox { RootDir = "./work" };
var persistence = new Persistence { Path = "ish.db" };

var agent = new Agent
{
    Name = "assistant",
    Model = "openai:gpt-4o",
    Instructions = "You are a helpful assistant.",
    Tools = [weather, page],
    Subagents = [new Subagent("researcher", "Researches a topic.", Research),
                 new AsyncSubagent("editor", "Edits a draft.", Edit)],
    Context = context, Memory = memory, Sandbox = sandbox, Plan = plan, Events = events, Persistence = persistence,
    SkillPaths = ["./skills"], McpServers = ["npx -y mcp-server-time"], Web = true, MaxTurns = 12,
};

AgentRunResponse result = agent.Run("What's the weather in Oslo?");
Console.WriteLine(result.Content);
Console.WriteLine(agent.Run("And tomorrow?", history: result.History).Content);

var cancellation = new Cancellation();
AgentStream stream = agent.Stream("Plan a trip to Oslo.", cancellation);
foreach (StreamEvent e in stream) Console.WriteLine(e.EventType);
Console.WriteLine(stream.Result()?.Content);

Console.WriteLine((await agent.RunAsync("Fetch https://example.com and summarise it.")).Content);

var precise = new Agent { ModelConfig = new ModelConfig { Provider = ProviderKind.OpenaiResponses, Name = "gpt-5", Timeout = 180 } };
Console.WriteLine(new Model { Model = "openai:gpt-4o" }.Generate([new { role = "user", content = "Say hello." }]));
Console.WriteLine(new RemoteAgent { Url = "https://agents.example.com/a2a" }.Run("Summarise today's tickets."));

// ---- 3. State the agent reads and writes ------------------------------------------------
context.Set("plan", new { steps = 3 });
Console.WriteLine(context.Get("plan"));
memory.Store("policy", "All changes need a review.");
Console.WriteLine(memory.PromptText());
sandbox.WriteFile("notes.txt", "hello");
Console.WriteLine($"{sandbox.ReadFile("notes.txt")} {sandbox.Execute("ls")}");
plan.UpdateSteps([new PlanStepUpdate { Title = "Research", Status = "done" }]);
Console.WriteLine(plan.Markdown());
events.Subscribe("orders.*");
events.Publish("orders.created", new { id = 1 });
var skills = new Skills();
skills.AddSearchPath("./skills");
Console.WriteLine(skills.Activate("data-analyst").Content);

// ---- 4. Documents and notes -------------------------------------------------------------
Console.WriteLine(new DocumentIndex { Source = "./docs/guide.md" }.Search("install"));
var bm25 = new Bm25Index();
bm25.AddDocument("Rust owns the agent loop.");
Console.WriteLine(bm25.NumDocs());
var pad = new Scratchpad();
pad.Set("draft", "v1");
Console.WriteLine(pad.Get("draft"));
Console.WriteLine(new AgentsMd { Path = "AGENTS.md" }.Load());

// ---- 5. Data, security and policy -------------------------------------------------------
var objects = new ObjectTable();
Console.WriteLine(objects.Get(objects.Store("large tool output")));
var blobs = new BlobTable();
Console.WriteLine(blobs.Get(blobs.Store("report body").Reference));
var masker = new SecretMasker();
masker.Register("sk-live-123");
Console.WriteLine(masker.Mask("key is sk-live-123"));
Console.WriteLine(Security.Sanitize("mail me at a@b.c", maskPii: true));
Console.WriteLine(new DataPolicy().Check("fetch_page", "send_email"));
Console.WriteLine(new Permissions().Explain("write", "/etc/hosts"));
Console.WriteLine(new Guardrail { DeniedCommands = ["rm -rf"] }.Check("rm -rf /"));
Console.WriteLine(new CycleDetector().Record("get_weather"));
Console.WriteLine(CodeEvaluator.EvalCode("2 + 2"));

// ---- 6. Workflows, jobs and durable state -----------------------------------------------
var graph = new Graph();
graph.AddNode("plan", PlanStep);
graph.AddNode("book", PlanStep);
graph.AddEdge("plan", "book");
var workflow = new Workflow { WorkflowId = "trip-1" };
Console.WriteLine(workflow.RunGraph(graph, new { city = "Oslo" }));
workflow.Approve("snapshot-1");
Console.WriteLine(new ApprovalSession { Persistence = persistence, SnapshotId = "snapshot-1" }.Inspect());
new SideEffect { Persistence = persistence }.Execute("intent-1", "step-1", "send_email", "stable_idempotency", (args, c) => new { sent = true });
var fleet = new Fleet { Tools = [new Tool("researcher", "Researches a topic.", "prompt: string", Research)] };
Console.WriteLine(fleet.Launch("researcher", "Rust FFI"));
Console.WriteLine(new AsyncJobStore().List());

// ---- 7. Messaging and protocols ---------------------------------------------------------
var mailbox = new BoundedMailbox();
mailbox.Send("jobs", new { id = 1 });
Console.WriteLine(mailbox.Pop());
var durable = new DurableMailbox { Path = "./mailbox.db" };
durable.Send("jobs", new { id = 2 });
Console.WriteLine(durable.Pop());
var router = new A2aRouter();
router.RegisterEndpoint("planner");
Console.WriteLine(router.Send(new A2aMessage { Sender = "me", Recipient = "planner", Action = "plan", Payload = new { } }, [weather]));
Console.WriteLine(new AcpServer().ServeRpc("""{"jsonrpc": "2.0", "id": 1, "method": "initialize"}""", [weather]));
Console.WriteLine(new McpServer { ServerName = "weather" }.ServeStdio([weather]));
Console.WriteLine(new McpClient { Command = "npx -y mcp-server-time" }.ListTools());
Console.WriteLine(new McpToolSet { Command = "npx -y mcp-server-time" }.Tools());
Console.WriteLine(new AguiEvent { EventType = "token", Data = new { text = "Hi" } }.Sse());
Console.WriteLine(new AguiStream().Emit("token"));
Console.WriteLine(Trace.Parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"));

// ---- 8. Servers, evaluation and observability -------------------------------------------
Console.WriteLine(new HttpServer { Tools = [weather] }.Start());
Console.WriteLine(HttpServerPolicy.JsonBody(new { ok = true }));
Console.WriteLine(new ControlPlaneServer { Port = 8787 }.Status());
Console.WriteLine(Evaluation.EvaluateCase(new { input = "2+2", expected = "4" }, "4"));
Console.WriteLine(Decisions.Decide("I want a refund.",
    [new DecisionQuestion { Type = "choice", Name = "intent", Instructions = "Pick the intent.", Choices = ["refund", "question"] }]));
Console.WriteLine(new Metrics().Snapshot());
Console.WriteLine(new Otel { ServiceName = "demo", ExportToMemory = true }.ExportedSpans());

// ---- 9. Errors --------------------------------------------------------------------------
var deleteFiles = new Tool("delete_files", "Delete files.", "path: string", (args, c) => "deleted", requiresApproval: true);
try
{
    new Agent { Model = "openai:gpt-4o", Tools = [deleteFiles] }.Run("Delete the files in /tmp/demo.");
}
catch (ApprovalRequiredError error)
{
    Console.WriteLine($"needs approval: {error.Details.Reason}");
}
finally
{
    cancellation.Cancel();
}
```

## Java

```java
// Every public symbol of the proposed ish API in one program (Java).
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import io.github.ishharness.errors.ApprovalRequiredError;
import io.github.ishharness.types.*;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;

public final class Tour {
    // ---- 1. Tools and subagents: plain functions ----------------------------------------
    static Object getWeather(ObjectNode args, Cancellation c) { return "Sunny in " + args.get("city").asText(); }
    static CompletableFuture<Object> fetchPage(ObjectNode args, Cancellation c) {
        return WebTools.fetchPageAsync(args.get("url").asText()).thenApply(page -> page);
    }
    static Object research(ObjectNode args, Cancellation c) { return "Notes on " + args.get("prompt").asText(); }
    static CompletableFuture<Object> edit(ObjectNode args, Cancellation c) { return CompletableFuture.completedFuture("Looks good."); }
    static Object planStep(ObjectNode args, Cancellation c) { return Map.of("city", args.get("city").asText(), "days", 3); }

    public static void main(String[] argv) throws Exception {
        var weather = new Tool("get_weather", "Current weather for a city.", "city: string", Tour::getWeather);
        var page = new AsyncTool("fetch_page", "Fetch a web page.", "url: string", Tour::fetchPage).withReadOnly(true);

        // ---- 2. The agent: one value; objects and strings are members -------------------
        var context = new Context(); var memory = new Memory(); var plan = new Plan(); var events = new EventBus();
        var sandbox = new Sandbox().withRootDir("./work");
        var persistence = new Persistence().withPath("ish.db");

        var agent = new Agent()
            .withName("assistant")
            .withModel("openai:gpt-4o")
            .withInstructions("You are a helpful assistant.")
            .withTools(List.of(weather, page))
            .withSubagents(List.of(new Subagent("researcher", "Researches a topic.", Tour::research),
                                   new AsyncSubagent("editor", "Edits a draft.", Tour::edit)))
            .withContext(context).withMemory(memory).withSandbox(sandbox).withPlan(plan).withEvents(events)
            .withPersistence(persistence)
            .withSkillPaths(List.of("./skills")).withMcpServers(List.of("npx -y mcp-server-time"))
            .withWeb(true).withMaxTurns(12);

        AgentRunResponse result = agent.run("What's the weather in Oslo?");
        System.out.println(result.getContent());
        System.out.println(agent.run("And tomorrow?", new AgentRunRequest().withHistory(result.getHistory())).getContent());

        var cancellation = new Cancellation();
        AgentStream stream = agent.stream("Plan a trip to Oslo.", cancellation);
        for (StreamEvent e : stream) System.out.println(e.getEventType());
        System.out.println(stream.result().getContent());

        System.out.println(agent.runAsync("Fetch https://example.com and summarise it.").get().getContent());

        var precise = new Agent().withModelConfig(new ModelConfig().withProvider(ProviderKind.OPENAI_RESPONSES)
            .withName("gpt-5").withTimeout(180.0));
        System.out.println(new Model().withModel("openai:gpt-4o").generate(List.of(Map.of("role", "user", "content", "Say hello."))));
        System.out.println(new RemoteAgent().withUrl("https://agents.example.com/a2a").run("Summarise today's tickets."));

        // ---- 3. State the agent reads and writes ----------------------------------------
        context.set("plan", Map.of("steps", 3));
        System.out.println(context.get("plan"));
        memory.store("policy", "All changes need a review.");
        System.out.println(memory.promptText());
        sandbox.writeFile("notes.txt", "hello");
        System.out.println(sandbox.readFile("notes.txt") + " " + sandbox.execute("ls"));
        plan.updateSteps(List.of(new PlanStepUpdate().withTitle("Research").withStatus("done")));
        System.out.println(plan.markdown());
        events.subscribe("orders.*");
        events.publish("orders.created", Map.of("id", 1));
        var skills = new Skills();
        skills.addSearchPath("./skills");
        System.out.println(skills.activate("data-analyst").getContent());

        // ---- 4. Documents and notes -----------------------------------------------------
        System.out.println(new DocumentIndex().withSource("./docs/guide.md").search("install"));
        var bm25 = new Bm25Index();
        bm25.addDocument("Rust owns the agent loop.");
        System.out.println(bm25.numDocs());
        var pad = new Scratchpad();
        pad.set("draft", "v1");
        System.out.println(pad.get("draft"));
        System.out.println(new AgentsMd().withPath("AGENTS.md").load());

        // ---- 5. Data, security and policy -----------------------------------------------
        var objects = new ObjectTable();
        System.out.println(objects.get(objects.store("large tool output")));
        var blobs = new BlobTable();
        System.out.println(blobs.get(blobs.store("report body").getReference()));
        var masker = new SecretMasker();
        masker.register("sk-live-123");
        System.out.println(masker.mask("key is sk-live-123"));
        System.out.println(Security.sanitize("mail me at a@b.c", new SecuritySanitizeRequest().withMaskPii(true)));
        System.out.println(new DataPolicy().check("fetch_page", "send_email"));
        System.out.println(new Permissions().explain("write", "/etc/hosts"));
        System.out.println(new Guardrail().withDeniedCommands(List.of("rm -rf")).check("rm -rf /"));
        System.out.println(new CycleDetector().record("get_weather"));
        System.out.println(CodeEvaluator.evalCode("2 + 2"));

        // ---- 6. Workflows, jobs and durable state ---------------------------------------
        var graph = new Graph();
        graph.addNode("plan", Tour::planStep);
        graph.addNode("book", Tour::planStep);
        graph.addEdge("plan", "book");
        var workflow = new Workflow().withWorkflowId("trip-1");
        System.out.println(workflow.runGraph(graph, Map.of("city", "Oslo")));
        workflow.approve("snapshot-1");
        System.out.println(new ApprovalSession().withPersistence(persistence).withSnapshotId("snapshot-1").inspect());
        new SideEffect().withPersistence(persistence).execute("intent-1", "step-1", "send_email", SideEffectCapabilityTier.STABLE_IDEMPOTENCY,
            (args, c) -> Map.of("sent", true));
        var fleet = new Fleet().withTools(List.of(new Tool("researcher", "Researches a topic.", "prompt: string", Tour::research)));
        System.out.println(fleet.launch("researcher", "Rust FFI"));
        System.out.println(new AsyncJobStore().list());

        // ---- 7. Messaging and protocols -------------------------------------------------
        var mailbox = new BoundedMailbox();
        mailbox.send("jobs", Map.of("id", 1));
        System.out.println(mailbox.pop());
        var durable = new DurableMailbox().withPath("./mailbox.db");
        durable.send("jobs", Map.of("id", 2));
        System.out.println(durable.pop());
        var router = new A2aRouter();
        router.registerEndpoint("planner");
        System.out.println(router.send(new A2aMessage().withSender("me").withRecipient("planner").withAction("plan")
            .withPayload(Map.of()), List.of(weather)));
        System.out.println(new AcpServer().serveRpc("{\"jsonrpc\": \"2.0\", \"id\": 1, \"method\": \"initialize\"}", List.of(weather)));
        System.out.println(new McpServer().withServerName("weather").serveStdio(List.of(weather)));
        System.out.println(new McpClient().withCommand("npx -y mcp-server-time").listTools());
        System.out.println(new McpToolSet().withCommand("npx -y mcp-server-time").tools());
        System.out.println(new AguiEvent().withEventType(AguiEventType.TOKEN).withData(Map.of("text", "Hi")).sse());
        System.out.println(new AguiStream().emit(AguiEventType.TOKEN));
        System.out.println(Trace.parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"));

        // ---- 8. Servers, evaluation and observability -----------------------------------
        System.out.println(new HttpServer().withTools(List.of(weather)).start());
        System.out.println(HttpServerPolicy.jsonBody(Map.of("ok", true)));
        System.out.println(new ControlPlaneServer().withPort(8787).status());
        System.out.println(Evaluation.evaluateCase(Map.of("input", "2+2", "expected", "4"), "4"));
        System.out.println(Decisions.decide("I want a refund.", List.of(new DecisionQuestion().withType("choice").withName("intent")
            .withInstructions("Pick the intent.").withChoices(List.of("refund", "question")))));
        System.out.println(new Metrics().snapshot());
        System.out.println(new Otel().withServiceName("demo").withExportToMemory(true).exportedSpans());

        // ---- 9. Errors ------------------------------------------------------------------
        var deleteFiles = new Tool("delete_files", "Delete files.", "path: string", (args, c) -> "deleted").withRequiresApproval(true);
        try {
            new Agent().withModel("openai:gpt-4o").withTools(List.of(deleteFiles)).run("Delete the files in /tmp/demo.");
        } catch (ApprovalRequiredError error) {
            System.out.println("needs approval: " + error.getDetails().getReason());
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
use ish_harness::types::{A2aMessage, AgentRunRequest, AguiEventType, DecisionQuestion, PlanStepUpdate, SecuritySanitizeRequest,
                         SideEffectCapabilityTier};
use ish_harness::{
    A2aRouter, AcpServer, Agent, AgentRunResponse, AgentStream, AgentsMd, AguiEvent, AguiStream, ApprovalSession,
    AsyncJobStore, AsyncSubagent, AsyncTool, BlobTable, Bm25Index, BoundedMailbox, Cancellation, CodeEvaluator, Context,
    ControlPlaneServer, CycleDetector, DataPolicy, Decisions, DocumentIndex, DurableMailbox, Evaluation, EventBus, Fleet,
    Graph, Guardrail, HttpServer, HttpServerPolicy, McpClient, McpServer, McpToolSet, Memory, Metrics, Model, ModelConfig,
    ObjectTable, Otel, Permissions, Persistence, Plan, ProviderKind, RemoteAgent, Sandbox, Scratchpad, SecretMasker,
    Security, SideEffect, Skills, StreamEvent, Subagent, Tool, Trace, WebTools, Workflow,
};
use serde_json::{json, Map, Value};

type Args = Map<String, Value>;

// ---- 1. Tools and subagents: plain functions --------------------------------------------
fn get_weather(args: Args, _: &Cancellation) -> Result<Value, Error> { Ok(json!(format!("Sunny in {}", args["city"]))) }
async fn fetch_page(args: Args, _: Cancellation) -> Result<Value, Error> {
    Ok(json!(WebTools::fetch_page_async(args["url"].as_str().unwrap_or_default()).await?))
}
fn research(args: Args, _: &Cancellation) -> Result<Value, Error> { Ok(json!(format!("Notes on {}", args["prompt"]))) }
async fn edit(_: Args, _: Cancellation) -> Result<Value, Error> { Ok(json!("Looks good.")) }
fn plan_step(args: Args, _: &Cancellation) -> Result<Value, Error> { Ok(json!({"city": args["city"], "days": 3})) }

#[tokio::main]
async fn main() -> Result<(), Error> {
    let weather = Tool::new("get_weather", "Current weather for a city.", "city: string", get_weather);
    let page = AsyncTool::new("fetch_page", "Fetch a web page.", "url: string", fetch_page).read_only(true);

    // ---- 2. The agent: one value; objects and strings are members -----------------------
    let (context, memory, plan, events) = (Context::default(), Memory::default(), Plan::default(), EventBus::default());
    let sandbox = Sandbox { root_dir: "./work".into(), ..Default::default() };
    let persistence = Persistence { path: "ish.db".into(), ..Default::default() };

    let agent = Agent {
        name: "assistant".into(),
        model: "openai:gpt-4o".into(),
        instructions: "You are a helpful assistant.".into(),
        tools: vec![weather.clone(), page],
        subagents: vec![Subagent::new("researcher", "Researches a topic.", research),
                        AsyncSubagent::new("editor", "Edits a draft.", edit)],
        context: Some(context.clone()), memory: Some(memory.clone()), sandbox: Some(sandbox.clone()), plan: Some(plan.clone()),
        events: Some(events.clone()), persistence: Some(persistence.clone()),
        skill_paths: vec!["./skills".into()], mcp_servers: vec!["npx -y mcp-server-time".into()], web: true, max_turns: Some(12),
        ..Default::default()
    };

    let result: AgentRunResponse = agent.run("What's the weather in Oslo?")?;
    println!("{}", result.content);
    println!("{}", agent.run_with("And tomorrow?", None, AgentRunRequest { history: result.history.clone(), ..Default::default() })?.content);

    let cancellation = Cancellation::new();
    let mut stream: AgentStream = agent.stream_with("Plan a trip to Oslo.", Some(&cancellation), AgentRunRequest::default())?;
    while let Some(event) = stream.next()? {
        let event: StreamEvent = event;
        println!("{:?}", event.event_type);
    }
    println!("{}", stream.result()?.content);

    println!("{}", agent.run_async("Fetch https://example.com and summarise it.").await?.content);

    let _precise = Agent {
        model_config: Some(ModelConfig { provider: Some(ProviderKind::OPENAI_RESPONSES), name: "gpt-5".into(), timeout: Some(180.0), ..Default::default() }),
        ..Default::default()
    };
    println!("{:?}", Model { model: "openai:gpt-4o".into(), ..Default::default() }.generate(vec![json!({"role": "user", "content": "Say hello."})])?);
    println!("{:?}", RemoteAgent { url: "https://agents.example.com/a2a".into(), ..Default::default() }.run("Summarise today's tickets.")?);

    // ---- 3. State the agent reads and writes --------------------------------------------
    context.set("plan", json!({"steps": 3}))?;
    println!("{:?}", context.get("plan")?);
    memory.store("policy", "All changes need a review.")?;
    println!("{}", memory.prompt_text()?);
    sandbox.write_file("notes.txt", "hello")?;
    println!("{} {}", sandbox.read_file("notes.txt")?, sandbox.execute("ls")?);
    plan.update_steps(vec![PlanStepUpdate { title: "Research".into(), status: "done".into(), ..Default::default() }])?;
    println!("{:?}", plan.markdown()?);
    events.subscribe("orders.*")?;
    events.publish("orders.created", json!({"id": 1}))?;
    let skills = Skills::default();
    skills.add_search_path("./skills")?;
    println!("{}", skills.activate("data-analyst")?.content);

    // ---- 4. Documents and notes ---------------------------------------------------------
    println!("{}", DocumentIndex { source: "./docs/guide.md".into(), ..Default::default() }.search("install")?);
    let bm25 = Bm25Index::default();
    bm25.add_document("Rust owns the agent loop.")?;
    println!("{}", bm25.num_docs()?);
    let pad = Scratchpad::default();
    pad.set("draft", json!("v1"))?;
    println!("{:?}", pad.get("draft")?);
    println!("{}", AgentsMd { path: "AGENTS.md".into(), ..Default::default() }.load()?);

    // ---- 5. Data, security and policy ----------------------------------------------------
    let objects = ObjectTable::default();
    println!("{:?}", objects.get(&objects.store("large tool output")?)?);
    let blobs = BlobTable::default();
    println!("{:?}", blobs.get(&blobs.store("report body")?.reference)?);
    let masker = SecretMasker::default();
    masker.register("sk-live-123")?;
    println!("{}", masker.mask("key is sk-live-123")?);
    println!("{}", Security::sanitize_with("mail me at a@b.c", SecuritySanitizeRequest { mask_pii: true, ..Default::default() })?);
    println!("{}", DataPolicy::default().check("fetch_page", "send_email")?);
    println!("{:?}", Permissions::default().explain("write", "/etc/hosts")?);
    println!("{:?}", Guardrail { denied_commands: vec!["rm -rf".into()], ..Default::default() }.check("rm -rf /")?);
    println!("{:?}", CycleDetector::default().record("get_weather")?);
    println!("{}", CodeEvaluator::eval_code("2 + 2")?);

    // ---- 6. Workflows, jobs and durable state --------------------------------------------
    let graph = Graph::default();
    graph.add_node("plan", plan_step)?;
    graph.add_node("book", plan_step)?;
    graph.add_edge("plan", "book")?;
    let workflow = Workflow { workflow_id: "trip-1".into(), ..Default::default() };
    println!("{:?}", workflow.run_graph(&graph, json!({"city": "Oslo"}))?);
    workflow.approve("snapshot-1")?;
    println!("{:?}", ApprovalSession { persistence: persistence.clone(), snapshot_id: "snapshot-1".into(), ..Default::default() }.inspect()?);
    SideEffect { persistence: persistence.clone(), ..Default::default() }.execute(
        "intent-1", "step-1", "send_email", SideEffectCapabilityTier::STABLE_IDEMPOTENCY, |_: Args, _: &Cancellation| Ok(json!({"sent": true})))?;
    let fleet = Fleet { tools: vec![Tool::new("researcher", "Researches a topic.", "prompt: string", research)], ..Default::default() };
    println!("{:?}", fleet.launch("researcher", "Rust FFI")?);
    println!("{:?}", AsyncJobStore::default().list()?);

    // ---- 7. Messaging and protocols ------------------------------------------------------
    let mailbox = BoundedMailbox::default();
    mailbox.send("jobs", json!({"id": 1}))?;
    println!("{:?}", mailbox.pop()?);
    let durable = DurableMailbox { path: "./mailbox.db".into(), ..Default::default() };
    durable.send("jobs", json!({"id": 2}))?;
    println!("{:?}", durable.pop()?);
    let router = A2aRouter::default();
    router.register_endpoint("planner")?;
    let message = A2aMessage { sender: "me".into(), recipient: "planner".into(), action: "plan".into(), payload: json!({}), ..Default::default() };
    println!("{:?}", router.send(message, vec![weather.clone()])?);
    println!("{:?}", AcpServer::default().serve_rpc(r#"{"jsonrpc": "2.0", "id": 1, "method": "initialize"}"#, vec![weather.clone()])?);
    println!("{:?}", McpServer { server_name: "weather".into(), ..Default::default() }.serve_stdio(vec![weather.clone()])?);
    println!("{:?}", McpClient { command: "npx -y mcp-server-time".into(), ..Default::default() }.list_tools()?);
    println!("{:?}", McpToolSet { command: "npx -y mcp-server-time".into(), ..Default::default() }.tools()?);
    println!("{:?}", AguiEvent { event_type: Some(AguiEventType::TOKEN), data: json!({"text": "Hi"}), ..Default::default() }.sse()?);
    println!("{:?}", AguiStream::default().emit(AguiEventType::TOKEN)?);
    println!("{:?}", Trace::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")?);

    // ---- 8. Servers, evaluation and observability ----------------------------------------
    println!("{:?}", HttpServer { tools: vec![weather.clone()], ..Default::default() }.start()?);
    println!("{:?}", HttpServerPolicy::json_body(json!({"ok": true}))?);
    println!("{:?}", ControlPlaneServer { port: Some(8787), ..Default::default() }.status()?);
    println!("{:?}", Evaluation::evaluate_case(json!({"input": "2+2", "expected": "4"}), "4")?);
    let question = DecisionQuestion { r#type: "choice".into(), name: "intent".into(), instructions: "Pick the intent.".into(),
                                      choices: vec!["refund".into(), "question".into()], ..Default::default() };
    println!("{:?}", Decisions::decide("I want a refund.", vec![question])?);
    println!("{:?}", Metrics::default().snapshot()?);
    println!("{:?}", Otel { service_name: "demo".into(), export_to_memory: true, ..Default::default() }.exported_spans()?);

    // ---- 9. Errors -------------------------------------------------------------------------
    let delete_files = Tool::new("delete_files", "Delete files.", "path: string", |_: Args, _: &Cancellation| Ok(json!("deleted")))
        .requires_approval(true);
    let outcome = Agent { model: "openai:gpt-4o".into(), tools: vec![delete_files], ..Default::default() }.run("Delete the files in /tmp/demo.");
    if let Err(Error::ApprovalRequired(error)) = outcome {
        println!("needs approval: {}", error.details.reason);
    }
    cancellation.cancel();
    Ok(())
}
```

