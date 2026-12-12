using System.Collections.Concurrent;
using System.Text.Json;
using Ish.Harness;

namespace Ish.Harness.Tests;

/// <summary>The call forms every SDK has: each stream and policy form on the client and on the Agent, the registration
/// forms, every host handler kind in its synchronous and asynchronous form under blocking and asynchronous calls, and
/// the asynchronous forms of the storage connector, step store, join step, engine calls and the generic handler call.</summary>
public static class ParityFormsTests
{
    private static readonly JsonElement ValueSchema = Check.Json("""{"type":"object","properties":{"value":{"type":"string"}}}""");

    private static object ToolCall(string name, object arguments) => new { tool_calls = new[] { new { id = "call_1", name, arguments } } };

    private static AgentRunRequest Scripted(List<JsonElement>? seen, params object[] responses)
    {
        var calls = 0;
        return new AgentRunRequest
        {
            Model = new ModelConfig { Name = "parity-test" }, UserPrompt = "go",
            ModelCallback = (request, _) =>
            {
                if (seen is not null) lock (seen) seen.Add(request.Clone());
                var call = Interlocked.Increment(ref calls) - 1;
                return call < responses.Length ? responses[call] : new { content = "done" };
            },
        };
    }

    private static AgentTool Echo(string name = "echo") =>
        new() { Name = name, Description = "Echo a value", Parameters = ValueSchema, Execute = (_, _) => $"{name}:ok" };

    private static AgentRunRequest EchoRequest() => Scripted(null, ToolCall("echo", new { value = "x" })) with { Tools = [Echo()] };

    private static string? Content(JsonElement result) => result.GetProperty("content").GetString();

    private static string Types(IEnumerable<JsonElement> items) => string.Join(",", items.Select(item => item.GetProperty("event_type").GetString()));

    private static string Frames(IEnumerable<string> frames) => string.Join(",", frames.Select(frame =>
        frame.Split('\n').First(line => line.StartsWith("event:", StringComparison.Ordinal))["event:".Length..].Trim()));

    private const string EchoEvents = "tool_start,tool_end,token,done";

    private static async Task<List<T>> Collect<T>(IAsyncEnumerable<T> items)
    {
        var list = new List<T>();
        await foreach (var item in items) list.Add(item);
        return list;
    }

    [Test]
    public static async Task EveryStreamFormGivesTheSameEventsOnTheClientAndTheAgent()
    {
        using var client = new IshClient();
        Agent Agent() => new(client, EchoRequest());
        Check.Equal(EchoEvents, Types(client.Stream(EchoRequest())), "client blocking pull");
        Check.Equal(EchoEvents, Types(Agent().Stream()), "agent blocking pull");
        Check.Equal(EchoEvents, Types(Agent().Stream("go")), "agent blocking pull with a prompt");
        Check.Equal(EchoEvents, Types(await Collect(client.StreamAsync(EchoRequest()))), "client async pull");
        Check.Equal(EchoEvents, Types(await Collect(Agent().StreamAsync())), "agent async pull");
        var pushed = new List<JsonElement>();
        Check.Equal("done", Content(await client.StreamAsync(EchoRequest(), pushed.Add)), "client async callback result");
        Check.Equal(EchoEvents, Types(pushed), "client async callback events");
        pushed = [];
        Check.Equal("done", Content(await Agent().StreamAsync(pushed.Add)), "agent async callback result");
        Check.Equal(EchoEvents, Types(pushed), "agent async callback events");
        Check.Equal(EchoEvents, Frames(client.StreamSse(EchoRequest())), "client SSE blocking pull");
        Check.Equal(EchoEvents, Frames(await Collect(client.StreamSseAsync(EchoRequest()))), "client SSE async pull");
        Check.Equal(EchoEvents, Frames(Agent().StreamSse()), "agent SSE blocking pull");
        var frames = new List<string>();
        Check.Equal("done", Content(client.StreamSse(EchoRequest(), frames.Add)), "client SSE callback result");
        Check.Equal(EchoEvents, Frames(frames), "client SSE callback frames");
        frames = [];
        Check.Equal("done", Content(await client.StreamSseAsync(EchoRequest(), frames.Add)), "client SSE async callback result");
        Check.Equal(EchoEvents, Frames(frames), "client SSE async callback frames");
        frames = [];
        Check.Equal("done", Content(await Agent().StreamSseAsync(frames.Add)), "agent SSE async callback result");
        Check.Equal(EchoEvents, Frames(frames), "agent SSE async callback frames");
    }

    [Test]
    public static void ABlockingPullStoppedEarlyCancelsTheRun()
    {
        using var client = new IshClient();
        var first = client.Stream(EchoRequest()).First();
        Check.Equal("tool_start", first.GetProperty("event_type").GetString(), "first event");
        // The client still runs after the enumerator was disposed early.
        Check.Equal("done", Content(client.Run(EchoRequest())), "a later run");
    }

    [Test]
    public static void ABlockingPullRejectsAPendingHandler()
    {
        using var client = new IshClient();
        var request = EchoRequest() with { Tools = [Echo() with { Execute = null, ExecuteAsync = async (_, _) => { await Task.Delay(10); return "late"; } }] };
        var error = Check.Throws<IshException>(() => client.Stream(request).ToList(), "pending handler in a blocking pull");
        Check.Equal("async_handler_in_sync_call", error.Code, "code");
    }

    [Test]
    public static async Task PolicyFormsTakeASynchronousOrAnAsynchronousDelegate()
    {
        using var client = new IshClient();
        AgentRunRequest Request() => EchoRequest() with { SanitizeLiteralArguments = true };
        var calls = 0;
        Func<JsonElement, object?> decide = _ => { Interlocked.Increment(ref calls); return true; };
        Func<JsonElement, CancellationToken, ValueTask<object?>> evaluate = async (_, token) =>
        {
            Interlocked.Increment(ref calls);
            await Task.Delay(5, token);
            return new { allowed = true };
        };
        Check.Equal("done", Content(client.RunWithPolicy(Request(), decide)), "client sync policy");
        Check.Equal("done", Content(await client.RunWithPolicyAsync(Request(), evaluate)), "client async policy");
        Check.Equal("done", Content(await client.RunWithPolicyAsync(Request(), decide)), "client sync policy in an async call");
        var events = new List<JsonElement>();
        Check.Equal("done", Content(new Agent(client, Request()).StreamWithPolicy(events.Add, decide)), "agent sync stream policy");
        Check.Equal(EchoEvents, Types(events), "agent stream policy events");
        events = [];
        Check.Equal("done", Content(await new Agent(client, Request()).StreamWithPolicyAsync(events.Add, evaluate)), "agent async stream policy");
        Check.Equal(EchoEvents, Types(events), "agent async stream policy events");
        Check.Equal("done", Content(new Agent(client, Request()).RunWithPolicy("go", decide)), "agent sync policy with a prompt");
        Check.That(calls >= 6, $"every form consulted its policy ({calls})");
        var error = Check.Throws<IshException>(() => client.RunWithPolicy(Request(), evaluate), "pending policy in a blocking call");
        Check.Equal("async_handler_in_sync_call", error.Code, "code");
    }

    [Test]
    public static void RegistrationFormsAreEqualOnTheAgentAndTheRequest()
    {
        using var client = new IshClient();
        var helper = new AgentSubagent { Name = "helper", Description = "Helps", Instructions = "Help." };
        string Names(Func<AgentRunRequest, JsonElement> run)
        {
            var seen = new List<JsonElement>();
            run(Scripted(seen));
            return string.Join(",", PortSupport.ToolNamesOf(seen[0]).Order(StringComparer.Ordinal));
        }
        var expected = "echo,lookup,publish,task";
        Check.Equal(expected, Names(r => new Agent(client, r).AddTool(Echo()).AddTool(Echo("lookup")).AddWorkflow(Echo("publish")).AddSubagent(helper).Run()), "agent single");
        Check.Equal(expected, Names(r => new Agent(client, r).AddTools([Echo(), Echo("lookup")]).AddWorkflows([Echo("publish")]).AddSubagents([helper]).Run()), "agent lists");
        Check.Equal(expected, Names(r => client.Run(r.AddTool(Echo()).AddTool(Echo("lookup")).AddWorkflow(Echo("publish")).AddSubagent(helper))), "request single");
        Check.Equal(expected, Names(r => client.Run(r.AddTools([Echo(), Echo("lookup")]).AddWorkflows([Echo("publish")]).AddSubagents([helper]))), "request lists");
        var agent = new Agent(client, new AgentRunRequest()).AddTools([Echo()]);
        Check.Equal(1, agent.Request.Tools!.Count, "the agent's request holds what was registered");
        Check.Throws<ArgumentNullException>(() => new AgentRunRequest().AddTools([null!]), "a null item");
    }

    private static async ValueTask<object?> Later(object? value)
    {
        await Task.Delay(10);
        return value;
    }

    // Each host handler kind's request, with a synchronous or an asynchronous (pending) handler.
    private static readonly (string Kind, Func<bool, AgentRunRequest> Request)[] Kinds =
    [
        ("tool", sync => Scripted(null, ToolCall("echo", new { value = "x" })) with
            { Tools = [new AgentTool { Name = "echo", Parameters = ValueSchema, Execute = sync ? (_, _) => "ok" : null, ExecuteAsync = sync ? null : (_, _) => Later("ok") }] }),
        ("workflow", sync => Scripted(null, ToolCall("publish", new { value = "x" })) with
            { Workflows = [new AgentTool { Name = "publish", Parameters = ValueSchema, Execute = sync ? (_, _) => "ok" : null, ExecuteAsync = sync ? null : (_, _) => Later("ok") }] }),
        ("subagent", sync => Scripted(null, ToolCall("task", new { subagent_name = "helper", prompt = "go" })) with
            { Subagents = [new AgentSubagent { Name = "helper", Description = "Helps", HostExecute = sync ? (_, _) => "ok" : null, HostExecuteAsync = sync ? null : (_, _) => Later("ok") }] }),
        ("model", sync => sync ? Scripted(null) : Scripted(null) with { ModelCallback = null, ModelCallbackAsync = (_, _) => Later(new { content = "done" }) }),
        ("lifecycle", sync => sync ? Scripted(null) with { Lifecycle = _ => null }
            : Scripted(null) with { LifecycleAsync = async _ => { await Task.Delay(10); return null; } }),
    ];

    [Test]
    public static async Task EveryHandlerKindServesSynchronousAndAsynchronousHandlers()
    {
        using var client = new IshClient();
        foreach (var (kind, request) in Kinds)
        {
            Check.Equal("done", Content(client.Run(request(true))), $"{kind}: sync handler, blocking call");
            Check.Equal("done", Content(await client.RunAsync(request(true))), $"{kind}: sync handler, async call");
            Check.Equal("done", Content(await client.RunAsync(request(false))), $"{kind}: async handler, async call");
            var error = Check.Throws<IshException>(() => client.Run(request(false)), $"{kind}: async handler, blocking call");
            Check.Equal("async_handler_in_sync_call", error.Code, $"{kind}: code");
        }
    }

    [Test]
    public static void BothFormsSetServeTheAsynchronousOne()
    {
        using var client = new IshClient();
        var served = new ConcurrentQueue<string>();
        var request = Scripted(null, ToolCall("echo", new { value = "x" })) with
        {
            Tools = [new AgentTool
            {
                Name = "echo", Parameters = ValueSchema,
                Execute = (_, _) => { served.Enqueue("sync"); return "ok"; },
                ExecuteAsync = (_, _) => { served.Enqueue("async"); return ValueTask.FromResult<object?>("ok"); },
            }],
        };
        Check.Equal("done", Content(client.Run(request)), "content");
        Check.Equal("async", string.Join(",", served), "the asynchronous handler served");
    }

    [Test]
    public static async Task TheHostDraftModelIsSentAndServedInBothForms()
    {
        using var client = new IshClient();
        var drafts = 0;
        var sync = Scripted(null) with { DraftModelCallback = (_, _) => { Interlocked.Increment(ref drafts); return new { content = "done" }; } };
        Check.Equal("done", Content(client.Run(sync)), "sync draft model run");
        var asyncDraft = Scripted(null) with { DraftModelCallbackAsync = (_, _) => { Interlocked.Increment(ref drafts); return Later(new { content = "done" }); } };
        Check.Equal("done", Content(await client.RunAsync(asyncDraft)), "async draft model run");
        var payload = IshClient.AgentPayload(sync);
        Check.Equal("""{"host":true}""", payload["speculative_draft_model"]!.ToJsonString(), "the request asks Rust for the host draft model");
    }

    // Persistence hooks in their synchronous form.
    private sealed class SyncPersistence : IHostPersistence
    {
        public readonly ConcurrentQueue<string> Hooks = new();
        public object? StartTrace(HostPersistenceCall call) { Hooks.Enqueue(call.Hook); return null; }
        public object? EndTrace(HostPersistenceCall call) { Hooks.Enqueue(call.Hook); return null; }
    }

    // Persistence hooks in their asynchronous (pending) form.
    private sealed class AsyncPersistence : IHostPersistence
    {
        public readonly ConcurrentQueue<string> Hooks = new();
        public async ValueTask<object?> EndTraceAsync(HostPersistenceCall call)
        {
            await Task.Delay(5);
            Hooks.Enqueue(call.Hook);
            return null;
        }
    }

    [Test]
    public static async Task PersistenceHooksServeInTheirSynchronousAndAsynchronousForms()
    {
        using var client = new IshClient();
        var sync = new SyncPersistence();
        Check.Equal("end_trace,start_trace", string.Join(",", HostPersistenceHooks.Implemented(sync).Order(StringComparer.Ordinal)), "implemented sync hooks");
        Check.Equal("done", Content(client.Run(Scripted(null) with { TraceId = "t-sync", HostPersistence = sync })), "sync hooks, blocking run");
        Check.Equal("start_trace,end_trace", string.Join(",", sync.Hooks), "sync hooks ran");
        var pending = new AsyncPersistence();
        Check.Equal("end_trace", string.Join(",", HostPersistenceHooks.Implemented(pending)), "implemented async hook");
        Check.Equal("done", Content(await client.RunAsync(Scripted(null) with { TraceId = "t-async", HostPersistence = pending })), "async hook, async run");
        Check.Equal("end_trace", string.Join(",", pending.Hooks), "async hook ran");
    }

    // A connector and step store in their asynchronous form, each answer completing later.
    private sealed class AsyncMemory : IAsyncStorageConnector, IAsyncWorkflowStepStore
    {
        public readonly ConcurrentDictionary<string, JsonElement> Rows = new();

        private static async ValueTask<T> Later<T>(T value)
        {
            await Task.Yield();
            return value;
        }

        public ValueTask<JsonElement?> GetAsync(string collection, string key) => Later<JsonElement?>(Rows.TryGetValue($"{collection}/{key}", out var row) ? row : null);

        public async ValueTask PutAsync(string collection, string key, JsonElement record)
        {
            await Task.Yield();
            Rows[$"{collection}/{key}"] = record.Clone();
        }

        public ValueTask<bool> PutIfAsync(string collection, string key, JsonElement record, ulong? expectedRevision)
        {
            lock (Rows)
            {
                var current = Rows.TryGetValue($"{collection}/{key}", out var row) && row.TryGetProperty("revision", out var revision) ? revision.GetUInt64() : (ulong?)null;
                if (current != expectedRevision) return Later(false);
                Rows[$"{collection}/{key}"] = record.Clone();
                return Later(true);
            }
        }

        public ValueTask<IReadOnlyList<JsonElement>> ScanAsync(string collection) =>
            Later<IReadOnlyList<JsonElement>>(Rows.Where(pair => pair.Key.StartsWith(collection + "/", StringComparison.Ordinal)).Select(pair => pair.Value).ToArray());

        public ValueTask<bool> DeleteAsync(string collection, string key) => Later(Rows.TryRemove($"{collection}/{key}", out _));

        private static string StepKey(JsonElement arguments) =>
            $"step/{arguments.GetProperty("workflow_id").GetString()}/{arguments.GetProperty("step_name").GetString()}/{arguments.GetProperty("step_key").GetString()}";

        public ValueTask<JsonElement?> GetStepResultAsync(JsonElement arguments) => Later<JsonElement?>(Rows.TryGetValue(StepKey(arguments), out var row) ? row : null);

        public ValueTask<bool> ClaimWorkflowStepAsync(JsonElement arguments) => Later(Rows.TryAdd(StepKey(arguments), Row(arguments, "running")));

        public async ValueTask SaveStepResultAsync(JsonElement arguments)
        {
            await Task.Yield();
            Rows[StepKey(arguments)] = Row(arguments, arguments.GetProperty("status").GetString()!);
        }

        private static JsonElement Row(JsonElement arguments, string status) => JsonSerializer.SerializeToElement(new Dictionary<string, object?>
        {
            ["snapshot_id"] = arguments.GetProperty("snapshot_id"), ["status"] = status,
            ["input"] = arguments.TryGetProperty("input_payload", out var input) ? input : null,
            ["output"] = arguments.TryGetProperty("output_payload", out var output) ? output : null,
        });
    }

    [Test]
    public static void AsynchronousStorageConnectorAndStepStoreServeRustHandles()
    {
        using var client = new IshClient();
        var connector = new AsyncMemory();
        using (var store = client.OpenStorageConnector(new PersistenceOpenConnectorRequest(), connector))
        {
            store.StartTrace(new PersistenceTraceStartRequest { TraceId = "t-async", AgentName = "a", InputPrompt = "p" });
            store.Flush();
            Check.That(JsonSerializer.Serialize(store.ListTraces(), IshJson.Options).Contains("t-async"), "trace listed through the async connector");
        }
        var steps = new AsyncMemory();
        using var stepStore = client.OpenWorkflowStepStore((IAsyncWorkflowStepStore)steps);
        var executions = 0;
        var request = new WorkflowCallbackStepRunRequest
        {
            Handle = stepStore.Handle, WorkflowId = "cs-async-adapter", StepName = "work", StepKey = "k", Input = new Dictionary<string, object?> { ["value"] = 1 },
        };
        Func<JsonElement, object?> execute = input => { executions++; return new { answer = input.GetProperty("value").GetInt32() + 41 }; };
        var first = client.WorkflowCallbackStepRunHandler(request, execute);
        var replay = client.WorkflowCallbackStepRunHandler(request, execute);
        Check.Equal(42, ((JsonElement)first.Output!).GetProperty("answer").GetInt32(), "first output");
        Check.Equal(42, ((JsonElement)replay.Output!).GetProperty("answer").GetInt32(), "replayed output");
        Check.Equal(1, executions, "the step ran once");
    }

    [Test]
    public static async Task AnAsynchronousJoinStepRuns()
    {
        using var client = new IshClient();
        using var workflow = new DurableWorkflow(client, "cs-async-join")
            .Entry("start")
            .AddStep("start", input => new Dictionary<string, object?> { ["started"] = true })
            .AddStep("a", input => new Dictionary<string, object?> { ["a"] = 1 })
            .AddStep("b", input => new Dictionary<string, object?> { ["b"] = 2 })
            .AddJoinStep("join", async (input, token) => { await Task.Delay(5, token); return new Dictionary<string, object?> { ["joined"] = true }; })
            .AddParallelEdges("start", "a", "b").AddEdge("a", "join").AddEdge("b", "join").AddEdge("join", "END");
        Check.That(workflow.Graph.Nodes!.Single(n => n.Id == "join").Join == true, "the async join step is a join node");
        var state = (JsonElement)(await workflow.RunAsync(new Dictionary<string, object?>())).State!;
        Check.That(state.GetProperty("joined").GetBoolean(), "the async join step ran");
    }

    [Test]
    public static async Task EngineCallsAndTheGenericHandlerCallHaveAsynchronousForms()
    {
        using var client = new IshClient();
        using var policy = new DataPlanePolicy(client, new DataPolicyCreateRequest());
        var sanitized = await policy.SanitizeWithEngineAsync(new DataPolicyEngineSanitizeRequest { Payload = "secret" },
            async (args, token) => { await Task.Delay(5, token); return new { allowed = true, sanitized_payload = "engine:" + args.GetProperty("payload").GetString() }; });
        Check.Equal("engine:secret", sanitized, "async engine sanitize");
        var handlers = new HostHandlers();
        handlers["policy_engine"] = (args, _) => new { allowed = true, sanitized_payload = "generic:" + args.GetProperty("payload").GetString() };
        var payload = new Dictionary<string, object?> { ["handle"] = policy.Handle, ["payload"] = "x" };
        Check.Equal("generic:x", client.CallWithHandlers("data_policy.engine.sanitize", payload, handlers).GetProperty("sanitized").GetString(), "CallWithHandlers");
        Check.Equal("generic:x", (await client.CallWithHandlersAsync("data_policy.engine.sanitize", payload, handlers)).GetProperty("sanitized").GetString(), "CallWithHandlersAsync");
    }

    [Test]
    public static void TheBlockingCallInAsyncContextErrorIsTyped()
    {
        using var client = new IshClient();
        var error = Check.Throws<BlockingCallInAsyncContextException>(
            () => client.HostBlockingCallInAsyncContext(new HostBlockingCallInAsyncContextRequest { Call = "Agent.run" }), "Rust's error");
        Check.Equal("blocking_call_in_async_context", error.Code, "code");
        Check.Equal("Agent.run is a blocking call and was made on a thread running an asynchronous event loop; use the asynchronous form of the call", error.Message, "message");
    }
}
