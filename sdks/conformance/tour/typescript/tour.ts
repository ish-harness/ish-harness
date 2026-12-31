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
