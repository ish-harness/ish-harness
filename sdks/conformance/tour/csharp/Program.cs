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
