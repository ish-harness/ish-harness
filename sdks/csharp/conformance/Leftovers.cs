using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;

namespace Ish.Conformance.Probes;

/// <summary>The C# runner's probes of the leftover agent surface: agent-callable workflows, the agent's resume claim and
/// reconciliation, a stream with a host policy, the agent's SSE frames (sync and async) and the per-run history. Each
/// returns the `&lt;kind&gt;_results` value of its case kind, the same object sdks/conformance/rust/src/leftovers.rs
/// reports. They go through the public SDK surface with a scripted host model, so they need no mock server.</summary>
internal static class Leftovers
{
    private static readonly JsonElement ValueSchema =
        JsonDocument.Parse("""{"type":"object","properties":{"value":{"type":"string"}}}""").RootElement.Clone();

    /// <summary>A scripted host model (the responses in order, then {"content":"done"}) recording each request.</summary>
    private sealed class Script(params object[] responses)
    {
        private int _calls;
        public List<JsonElement> Requests { get; } = [];

        public AsyncHostModelProvider Model => (request, _) =>
        {
            lock (Requests) Requests.Add(request.Clone());
            var call = Interlocked.Increment(ref _calls) - 1;
            return ValueTask.FromResult<object?>(call < responses.Length ? responses[call] : new { content = "done" });
        };
    }

    private static object ToolCall(string name, object arguments) =>
        new { tool_calls = new[] { new { id = "call_1", name, arguments } } };

    private static AgentTool Tool(string name, string description, Func<JsonElement, CancellationToken, ValueTask<object?>> execute) =>
        new() { Name = name, Description = description, Parameters = ValueSchema, ExecuteAsync = execute };

    private static AgentRunRequest Request(Script script) =>
        new() { Model = new ModelConfig { Name = "leftovers-probe" }, ModelCallbackAsync = script.Model };

    private static string? Content(JsonElement result) =>
        result.TryGetProperty("content", out var content) ? content.GetString() : null;

    /// <summary>agent_workflows: tool `lookup` and workflow `publish`; the model calls the workflow, a metrics observer of
    /// after_tool events counts it by entity type; then a tool and a workflow of the same name.</summary>
    public static object Workflows(IshClient client)
    {
        using var metrics = new MetricsInterceptor(client);
        var observer = metrics.Observer(new MetricsObserverRequest { Events = [MetricsObserverRequestEventsItem.AfterTool] });
        var calls = new List<object>();
        Func<JsonElement, CancellationToken, ValueTask<object?>> Record(string name) => (arguments, _) =>
        {
            lock (calls) calls.Add(new { name, arguments = arguments.Clone() });
            return ValueTask.FromResult<object?>($"{name}:ok");
        };
        var script = new Script(ToolCall("publish", new { value = "q3" }), new { content = "published" });
        var agent = new Agent(client, Request(script) with
        {
            Tools = [Tool("lookup", "Look a value up", Record("lookup"))],
            Workflows = [Tool("publish", "Publish a report", Record("publish"))],
            LifecycleObservers = [observer],
        });
        var result = agent.Run("publish the report");
        var toolNames = script.Requests.Count == 0 || !script.Requests[0].TryGetProperty("tools", out var tools) ? new List<string?>() :
            tools.EnumerateArray().Select(tool => tool.TryGetProperty("function", out var function) && function.TryGetProperty("name", out var fn)
                ? fn.GetString() : tool.TryGetProperty("name", out var plain) ? plain.GetString() : null).ToList();
        string? duplicate = null;
        try
        {
            new Agent(client, Request(new Script()) with
            {
                Tools = [Tool("publish", "a tool", Record("publish"))],
                Workflows = [Tool("publish", "a workflow", Record("publish"))],
            }).Run("go");
        }
        catch (IshException error) { duplicate = error.Message; }
        return new
        {
            content = Content(result), model_tool_names = toolNames, workflow_calls = calls,
            lifecycle_calls = metrics.CallCounts(), duplicate_name_error = duplicate,
        };
    }

    /// <summary>agent_resume_claim: the agent's resume claim and reconciliation on its persistence store.</summary>
    public static object ResumeClaim(IshClient client)
    {
        using var store = new PersistenceStore(client, new PersistenceCreateRequest { Mode = PersistenceCreateRequestMode.Memory });
        var agent = new Agent(client, new AgentRunRequest { PersistenceHandle = store.Handle });
        client.PersistenceSnapshotSave(new PersistenceSnapshotSaveRequest
        {
            Handle = store.Handle, SnapshotId = "snap_claim",
            Payload = new Dictionary<string, object?>
            {
                ["snapshot_id"] = "snap_claim", ["trace_id"] = "tr_claim", ["status"] = "pending_approval", ["step_index"] = 0,
                ["history_json"] = "[]", ["pending_actions_json"] = """[{"id":"call_1","name":"write","arguments":{}}]""",
            },
        });
        var before = agent.GetResumeClaim("snap_claim");
        var session = client.ApprovalResumeSessionBegin(new ApprovalResumeSessionBeginRequest { PersistenceHandle = store.Handle, SnapshotId = "snap_claim" }).Handle;
        client.CloseHandle(session);
        var during = agent.GetResumeClaim("snap_claim");
        var reconciled = agent.ReconcileResume("snap_claim", "retry", processStopped: true, safeToRetry: true);
        var after = agent.GetResumeClaim("snap_claim");
        var missing = agent.ReconcileResume("snap_missing", "completed", processStopped: true);
        string? unknownResolutionCode = null;
        try { agent.ReconcileResume("snap_claim", "bogus", processStopped: true); }
        catch (IshException error) { unknownResolutionCode = error.Code; }
        return new
        {
            claim_before = before, claim_during_status = during?.Status, reconciled,
            claim_after_status = after?.Status, missing_reconciled = missing, unknown_resolution_code = unknownResolutionCode,
        };
    }

    /// <summary>agent_stream_policy: a client-level stream whose host policy sanitizes a literal tool argument, in the
    /// synchronous and the asynchronous form; the async form must give the same results.</summary>
    public static async Task<object> StreamPolicy(IshClient client)
    {
        static object Decide(JsonElement request) =>
            request.TryGetProperty("action", out var action) && action.GetString() == "sanitize"
                ? new { allowed = true, sanitized_payload = request.GetProperty("payload").GetString()!.Replace("password=hunter2", "password=[REDACTED_PASSWORD]", StringComparison.Ordinal) }
                : true;
        (AgentRunRequest Request, List<string?> Arguments, SortedSet<string> Actions, List<string?> Events) Setup()
        {
            var arguments = new List<string?>();
            var script = new Script(ToolCall("echo", new { value = "password=hunter2" }), new { content = "done" });
            var request = Request(script) with
            {
                UserPrompt = "go", SanitizeLiteralArguments = true,
                Tools = [Tool("echo", "Echo a value", (args, _) =>
                {
                    lock (arguments) arguments.Add(args.GetProperty("value").GetString());
                    return ValueTask.FromResult<object?>("echo:ok");
                })],
            };
            return (request, arguments, new SortedSet<string>(StringComparer.Ordinal), []);
        }
        object Results(JsonElement result, List<string?> arguments, SortedSet<string> actions, List<string?> events) =>
            new { content = Content(result), tool_arguments = arguments, policy_actions = actions.ToList(), event_types = events };

        var sync = Setup();
        using var policy = new DataPlanePolicy(client, null, request =>
        {
            lock (sync.Actions) sync.Actions.Add(request.GetProperty("action").GetString()!);
            return Decide(request);
        });
        var syncResult = client.StreamWithPolicy(sync.Request, item => sync.Events.Add(item.GetProperty("event_type").GetString()), policy);
        var syncOut = Results(syncResult, sync.Arguments, sync.Actions, sync.Events);

        var later = Setup();
        var asyncResult = await client.StreamWithPolicyAsync(later.Request, item => later.Events.Add(item.GetProperty("event_type").GetString()),
            async (request, _) =>
            {
                await Task.Yield();
                lock (later.Actions) later.Actions.Add(request.GetProperty("action").GetString()!);
                return Decide(request);
            });
        var asyncOut = Results(asyncResult, later.Arguments, later.Actions, later.Events);
        return JsonSerializer.Serialize(syncOut) == JsonSerializer.Serialize(asyncOut) ? syncOut : new { sync = syncOut, async = asyncOut };
    }

    /// <summary>The event name of an SSE frame `event: &lt;name&gt;\ndata: &lt;json&gt;\n\n` when it is well formed.</summary>
    private static string? FrameEvent(string frame)
    {
        if (!frame.EndsWith("\n\n", StringComparison.Ordinal)) return null;
        var body = frame[..^2];
        var split = body.IndexOf('\n');
        if (split < 0 || !body.StartsWith("event: ", StringComparison.Ordinal) || !body[(split + 1)..].StartsWith("data: ", StringComparison.Ordinal)) return null;
        var name = body[7..split];
        try
        {
            var data = JsonNode.Parse(body[(split + 7)..]) as JsonObject;
            return data is not null && data["event"]?.GetValueKind() == JsonValueKind.String && data["event"]!.GetValue<string>() == name && data.ContainsKey("data") ? name : null;
        }
        catch (JsonException) { return null; }
    }

    private static Agent SseAgent(IshClient client) =>
        new(client, Request(new Script(ToolCall("echo", new { value = "x" }), new { content = "done" })) with
        {
            Tools = [Tool("echo", "Echo a value", (_, _) => ValueTask.FromResult<object?>("echo:ok"))],
        });

    /// <summary>agent_sse: the agent's SSE frames, through StreamSse (sync) and StreamSseAsync.</summary>
    public static async Task<object> Sse(IshClient client)
    {
        var syncFrames = new List<string>();
        SseAgent(client).StreamSse("go", syncFrames.Add);
        var asyncFrames = new List<string>();
        await foreach (var frame in SseAgent(client).StreamSseAsync("go")) asyncFrames.Add(frame);
        var first = syncFrames.Select(FrameEvent).ToList();
        var second = asyncFrames.Select(FrameEvent).ToList();
        return new
        {
            frame_events = first.Where(name => name is not null).ToList(),
            frames_well_formed = first.All(name => name is not null),
            sync_equals_async = first.SequenceEqual(second),
        };
    }

    /// <summary>agent_sse_forms: every stream form of the C# agent and its SSE form (Stream/StreamSse push, StreamAsync/
    /// StreamSseAsync async pull); the frames' events against the stream's.</summary>
    public static async Task<object> SseForms(IshClient client)
    {
        var pushEvents = new List<string?>();
        SseAgent(client).Stream("go", item => pushEvents.Add(item.GetProperty("event_type").GetString()));
        var pullEvents = new List<string?>();
        await foreach (var item in SseAgent(client).StreamAsync("go")) pullEvents.Add(item.GetProperty("event_type").GetString());
        var pushFrames = new List<string?>();
        SseAgent(client).StreamSse("go", frame => pushFrames.Add(FrameEvent(frame)));
        var pullFrames = new List<string?>();
        await foreach (var frame in SseAgent(client).StreamSseAsync("go")) pullFrames.Add(FrameEvent(frame));
        return new
        {
            frame_events = pushFrames,
            every_stream_form_has_an_sse_form = true,
            sse_forms_agree = pushFrames.SequenceEqual(pullFrames),
            sse_frames_match_stream_events = pushFrames.SequenceEqual(pushEvents) && pullFrames.SequenceEqual(pullEvents),
        };
    }

    /// <summary>agent_history: a run given an earlier exchange as History; what the model first sees, without the system prompt.</summary>
    public static object History(IshClient client)
    {
        var script = new Script(new { content = "continued" });
        var agent = new Agent(client, Request(script) with
        {
            History = JsonSerializer.SerializeToElement(new[]
            {
                new { role = "user", content = "earlier question" }, new { role = "assistant", content = "earlier answer" },
            }),
        });
        var result = agent.Run("and now?");
        var seen = script.Requests.Take(1).SelectMany(first => first.GetProperty("messages").EnumerateArray())
            .Where(message => message.GetProperty("role").GetString() != "system")
            .Select(message => new { role = message.GetProperty("role").GetString(), content = message.GetProperty("content").GetString() }).ToList();
        return new { content = Content(result), model_saw = seen };
    }

    private static AgentRunRequest EchoRequest(Func<JsonElement, CancellationToken, ValueTask<object?>>? echo = null) =>
        Request(new Script(ToolCall("echo", new { value = "x" }), new { content = "done" })) with
        {
            UserPrompt = "go",
            Tools = [Tool("echo", "Echo a value", echo ?? ((_, _) => ValueTask.FromResult<object?>("echo:ok")))],
        };

    private static async ValueTask<object?> PendingEcho(JsonElement _, CancellationToken __)
    {
        await Task.Yield();
        return "echo:ok";
    }

    private static readonly string[] CallFormNames = ["run", "run_async", "stream", "stream_async", "stream_sse", "stream_sse_async",
        "run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"];

    /// <summary>agent_call_forms: every agent call in its blocking and its asynchronous form (Run/RunAsync, Stream/StreamAsync,
    /// StreamSse/StreamSseAsync, RunWithPolicy/RunWithPolicyAsync, StreamWithPolicy/StreamWithPolicyAsync) with an allow-all
    /// policy for the policy forms; then a pending echo tool, which the blocking Run rejects with Rust's code and RunAsync awaits.</summary>
    public static async Task<object> CallForms(IshClient client)
    {
        Func<JsonElement, CancellationToken, ValueTask<object?>> allow = (_, _) => ValueTask.FromResult<object?>(true);
        List<string?> Types(List<JsonElement> items) => items.Select(item => item.GetProperty("event_type").GetString()).ToList();
        var outcomes = new List<object?>();
        outcomes.Add(Content(client.Run(EchoRequest())));
        outcomes.Add(Content(await client.RunAsync(EchoRequest())));
        var events = new List<JsonElement>();
        client.Stream(EchoRequest(), events.Add);
        outcomes.Add(Types(events));
        events = [];
        await foreach (var item in client.StreamAsync(EchoRequest())) events.Add(item);
        outcomes.Add(Types(events));
        var frames = new List<string?>();
        new Agent(client, EchoRequest()).StreamSse(frame => frames.Add(FrameEvent(frame)));
        outcomes.Add(frames);
        frames = [];
        await foreach (var frame in new Agent(client, EchoRequest()).StreamSseAsync()) frames.Add(FrameEvent(frame));
        outcomes.Add(frames);
        outcomes.Add(Content(client.RunWithPolicy(EchoRequest(), allow)));
        outcomes.Add(Content(await client.RunWithPolicyAsync(EchoRequest(), allow)));
        events = [];
        client.StreamWithPolicy(EchoRequest(), events.Add, allow);
        outcomes.Add(Types(events));
        events = [];
        await client.StreamWithPolicyAsync(EchoRequest(), events.Add, allow);
        outcomes.Add(Types(events));
        string Text(object? outcome) => JsonSerializer.Serialize(outcome);
        string? code = null;
        try { client.Run(EchoRequest(PendingEcho)); }
        catch (IshException error) { code = error.Code; }
        return new
        {
            forms = CallFormNames,
            content = outcomes[0],
            event_types = outcomes[2],
            sync_equals_async = Enumerable.Range(0, CallFormNames.Length / 2).All(pair => Text(outcomes[2 * pair]) == Text(outcomes[2 * pair + 1])),
            async_handler_in_sync_call = new { code, async_form_content = Content(await client.RunAsync(EchoRequest(PendingEcho))) },
        };
    }
}
