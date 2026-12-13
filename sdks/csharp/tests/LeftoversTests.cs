using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>The leftover agent surface: ReasoningEffort, Workflows, the agent's resume claim and reconciliation, the
/// sync and async SSE forms and StreamWithPolicy. Rust decides each behaviour; these check the SDK passes it through.</summary>
public static class LeftoversTests
{
    // A scripted host model: the responses in order, then "done"; every request it sees is recorded.
    private static AgentRequest Scripted(List<JsonElement> seen, params object[] responses)
    {
        var calls = 0;
        return new AgentRequest
        {
            Model = new ModelConfig { Name = "leftovers-test" },
            ModelProvider = JsonModels.JsonAsync((request, _) =>
            {
                lock (seen) seen.Add(request.Clone());
                var call = Interlocked.Increment(ref calls) - 1;
                return ValueTask.FromResult<object?>(call < responses.Length ? responses[call] : new { content = "done" });
            }),
        };
    }

    private static object Call(string tool, object arguments) => new { tool_calls = new[] { new { id = "call_1", name = tool, arguments } } };

    private static Tool Tool(string name, Func<JsonElement, CancellationToken, ValueTask<object?>> execute) => new()
    {
        Name = name, Description = name, ExecuteAsync = execute,
        Parameters = Check.Json("""{"type":"object","properties":{"value":{"type":"string"}}}"""),
    };

    [Test]
    public static void ReasoningEffortReplacesTheModelsValue()
    {
        using var client = new IshClient();
        var seen = new List<JsonElement>();
        var request = Scripted(seen, new { content = "ok" });
        client.Run(request with { Model = request.Model! with { ReasoningEffort = "low" }, ReasoningEffort = "high", UserPrompt = "go" });
        Check.Equal("high", seen[0].GetProperty("options").GetProperty("reasoning_effort").GetString(), "Rust applies the agent's value");
        seen.Clear();
        client.Run(request with { Model = request.Model! with { ReasoningEffort = "low" }, UserPrompt = "go" });
        Check.Equal("low", seen[0].GetProperty("options").GetProperty("reasoning_effort").GetString(), "absent keeps the model's");
    }

    [Test]
    public static void WorkflowsAreHostToolsReportedAsWorkflows()
    {
        using var client = new IshClient();
        using var metrics = new MetricsInterceptor(client);
        var observer = metrics.Observer(new MetricsObserverRequest { Events = [MetricsObserverRequestEventsItem.AfterTool] });
        var calls = new List<string>();
        var seen = new List<JsonElement>();
        var agent = new Agent(client, Scripted(seen, Call("publish", new { value = "q3" }), new { content = "published" }) with
        {
            Tools = [Tool("lookup", (_, _) => ValueTask.FromResult<object?>("lookup:ok"))],
            Workflows = [Tool("publish", (args, _) =>
            {
                calls.Add(args.GetProperty("value").GetString()!);
                return ValueTask.FromResult<object?>("publish:ok");
            })],
            LifecycleObservers = [observer],
        });
        Check.Equal("published", agent.Run("publish").GetProperty("content").GetString(), "content");
        Check.Equal("lookup,publish", string.Join(",", seen[0].GetProperty("tools").EnumerateArray()
            .Select(tool => tool.TryGetProperty("function", out var f) ? f.GetProperty("name").GetString() : tool.GetProperty("name").GetString())), "model tools");
        Check.Equal("q3", string.Join(",", calls), "the workflow's executor ran");
        Check.Equal("""{"workflow":1}""", JsonSerializer.Serialize(metrics.CallCounts()), "lifecycle entity type");
        var duplicate = Check.Throws<IshException>(() => new Agent(client, Scripted([]) with
        {
            Tools = [Tool("publish", (_, _) => ValueTask.FromResult<object?>(""))],
            Workflows = [Tool("publish", (_, _) => ValueTask.FromResult<object?>(""))],
        }).Run("go"), "duplicate");
        Check.Equal("Duplicate tool name: publish", duplicate.Message, "Rust's message");
    }

    [Test]
    public static void ResumeClaimAndReconcileUseTheAgentsStore()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client, new PersistenceCreateRequest { Mode = PersistenceCreateRequestMode.Memory });
        client.PersistenceSnapshotSave(new PersistenceSnapshotSaveRequest
        {
            Handle = store.Handle, SnapshotId = "snap",
            Payload = new Dictionary<string, object?>
            {
                ["snapshot_id"] = "snap", ["trace_id"] = "tr", ["status"] = "pending_approval", ["step_index"] = 0,
                ["history_json"] = "[]", ["pending_actions_json"] = """[{"id":"call_1","name":"write","arguments":{}}]""",
            },
        });
        var agent = new Agent(client, new AgentRequest { PersistenceHandle = store.Handle });
        Check.That(agent.GetResumeClaim("snap") is null, "no claim before a resume");
        client.CloseHandle(client.ApprovalResumeSessionBegin(new ApprovalResumeSessionBeginRequest { PersistenceHandle = store.Handle, SnapshotId = "snap" }).Handle);
        Check.Equal("running", agent.GetResumeClaim("snap")?.Status, "an unfinished resume");
        Check.That(agent.ReconcileResume("snap", "retry", processStopped: true, safeToRetry: true), "reconciled");
        Check.Equal("retry_authorized", agent.GetResumeClaim("snap")?.Status, "after");
        Check.That(!agent.ReconcileResume("missing", "completed", processStopped: true), "a missing snapshot");
        Check.Throws<IshException>(() => new Agent(client, new AgentRequest()).GetResumeClaim("snap"), "no store: Rust's handle error");
    }

    [Test]
    public static async Task StreamSseSyncAndAsyncGiveTheSameFrames()
    {
        using var client = new IshClient();
        Agent Make() => new(client, Scripted([], Call("echo", new { value = "x" })) with
        {
            Tools = [Tool("echo", (_, _) => ValueTask.FromResult<object?>("echo:ok"))],
        });
        static string Name(string frame) => frame.Split('\n')[0];
        var sync = new List<string>();
        Check.Equal("done", Make().StreamSseTo("go", sync.Add).GetProperty("content").GetString(), "the sync form returns the result");
        var later = new List<string>();
        await foreach (var frame in Make().StreamSseAsync("go")) later.Add(frame);
        Check.Equal("event: tool_start,event: tool_end,event: token,event: done", string.Join(",", sync.Select(Name)), "sync frames");
        Check.Equal(string.Join(",", sync.Select(Name)), string.Join(",", later.Select(Name)), "async frames");
        Check.That(sync.All(frame => frame.EndsWith("\n\n", StringComparison.Ordinal)), "framed by Rust");
    }

    [Test]
    public static async Task StreamWithPolicySanitizesInBothForms()
    {
        using var client = new IshClient();
        static object Decide(JsonElement request) => request.GetProperty("action").GetString() == "sanitize"
            ? new { allowed = true, sanitized_payload = request.GetProperty("payload").GetString()!.Replace("hunter2", "[REDACTED]", StringComparison.Ordinal) }
            : true;
        AgentRequest Make(List<string> seen) => Scripted([], Call("echo", new { value = "password=hunter2" })) with
        {
            UserPrompt = "go", SanitizeLiteralArguments = true,
            Tools = [Tool("echo", (args, _) =>
            {
                lock (seen) seen.Add(args.GetProperty("value").GetString()!);
                return ValueTask.FromResult<object?>("echo:ok");
            })],
        };
        using var policy = new DataPlanePolicy(client, null).WithEngine(Decide);
        var syncArgs = new List<string>();
        var events = new List<string?>();
        var result = client.StreamTo(Make(syncArgs) with { DataPolicyHandle = policy.Handle }, item => events.Add(item.EventType));
        Check.Equal("done", result.GetProperty("content").GetString(), "sync result");
        Check.Equal("password=[REDACTED]", string.Join(",", syncArgs), "sync sanitized");
        Check.Equal("tool_start,tool_end,token,done", string.Join(",", events), "sync events");
        var asyncArgs = new List<string>();
        await client.StreamWithPolicyAsync(Make(asyncArgs), _ => { }, async (request, _) =>
        {
            await Task.Yield();
            return Decide(request);
        });
        Check.Equal("password=[REDACTED]", string.Join(",", asyncArgs), "async sanitized");
    }
}
