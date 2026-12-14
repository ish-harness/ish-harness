using System.Text.Json;
using Ish.Harness;

namespace Ish.Conformance.Probes;

/// <summary>The C# runner's probes of the call-form parity contract: every stream form and every policy form on the Agent
/// and on the client, the four registration forms, and every host handler kind synchronous and asynchronous in blocking and
/// asynchronous calls (the blocking forms are made from asynchronous code). Each returns the `&lt;kind&gt;_results` value of its
/// case kind; they go through the public SDK surface with a scripted host model, so they need no mock server.</summary>
internal static class ParityProbes
{
    private static readonly JsonElement ValueSchema =
        JsonDocument.Parse("""{"type":"object","properties":{"value":{"type":"string"}}}""").RootElement.Clone();

    private static object ToolCall(string name, object arguments) =>
        new { tool_calls = new[] { new { id = "call_1", name, arguments } } };

    // A host model: the responses in order, then {"content":"done"}; records each request.
    private static AgentRequest Scripted(List<JsonElement>? seen, params object[] responses)
    {
        var calls = 0;
        return new AgentRequest
        {
            Model = new ModelConfig { Name = "parity-probe" }, UserPrompt = "go",
            ModelProvider = JsonModels.Json((request, _) =>
            {
                if (seen is not null) lock (seen) seen.Add(request.Clone());
                var call = Interlocked.Increment(ref calls) - 1;
                return call < responses.Length ? responses[call] : new { content = "done" };
            }),
        };
    }

    private static Tool Echo(string name = "echo") =>
        new() { Name = name, Description = "Echo a value", Parameters = ValueSchema, Execute = (_, _) => $"{name}:ok" };

    private static AgentRequest EchoRequest() => Scripted(null, ToolCall("echo", new { value = "x" })) with { Tools = [Echo()] };

    // The echo request whose tool arguments Rust sends through the data-plane policy (sanitize_literal_arguments), so a
    // policy call is consulted.
    private static AgentRequest PolicyRequest() => EchoRequest() with { SanitizeLiteralArguments = true };

    private static string? Content(JsonElement result) => result.TryGetProperty("content", out var content) ? content.GetString() : null;

    private static string? Type(StreamEvent item) => item.EventType;

    // The event name of an SSE frame (its `event:` line).
    private static string? FrameEvent(string frame) =>
        frame.Split('\n').FirstOrDefault(line => line.StartsWith("event:", StringComparison.Ordinal))?["event:".Length..].Trim();

    private static readonly string[] StreamFormNames = ["stream", "stream_async", "stream_to", "stream_to_async", "stream_sse", "stream_sse_async",
        "stream_sse_to", "stream_sse_to_async"];

    /// <summary>agent_stream_forms: the eight stream forms on the Agent and on the client; their event types (SSE: each
    /// frame's event line) and the result content of the callback forms and of Run.</summary>
    public static async Task<object> StreamForms(IshClient client)
    {
        var types = new List<List<string?>>();
        var contents = new List<string?>();
        foreach (var onAgent in new[] { true, false })
        {
            Agent agent() => new(client, EchoRequest());
            contents.Add(Content(onAgent ? agent().Run() : client.Run(EchoRequest())));
            // stream: blocking pull
            types.Add([.. (onAgent ? agent().Stream() : client.Stream(EchoRequest())).Select(Type)]);
            // stream_async: asynchronous pull
            var pulled = new List<string?>();
            await foreach (var item in onAgent ? agent().StreamAsync() : client.StreamAsync(EchoRequest())) pulled.Add(Type(item));
            types.Add(pulled);
            // stream_to: blocking callback
            var pushed = new List<string?>();
            contents.Add(Content(onAgent ? agent().StreamTo(item => pushed.Add(Type(item))) : client.StreamTo(EchoRequest(), item => pushed.Add(Type(item)))));
            types.Add(pushed);
            // stream_to_async: asynchronous callback
            pushed = [];
            contents.Add(Content(await (onAgent ? agent().StreamToAsync(item => pushed.Add(Type(item))) : client.StreamToAsync(EchoRequest(), item => pushed.Add(Type(item))))));
            types.Add(pushed);
            // stream_sse / stream_sse_async: pulls of frames
            types.Add([.. (onAgent ? agent().StreamSse() : client.StreamSse(EchoRequest())).Select(FrameEvent)]);
            pulled = [];
            await foreach (var frame in onAgent ? agent().StreamSseAsync() : client.StreamSseAsync(EchoRequest())) pulled.Add(FrameEvent(frame));
            types.Add(pulled);
            // stream_sse_to / stream_sse_to_async: frames to a callback
            pushed = [];
            contents.Add(Content(onAgent ? agent().StreamSseTo(frame => pushed.Add(FrameEvent(frame))) : client.StreamSseTo(EchoRequest(), frame => pushed.Add(FrameEvent(frame)))));
            types.Add(pushed);
            pushed = [];
            contents.Add(Content(await (onAgent ? agent().StreamSseToAsync(frame => pushed.Add(FrameEvent(frame))) : client.StreamSseToAsync(EchoRequest(), frame => pushed.Add(FrameEvent(frame))))));
            types.Add(pushed);
        }
        var text = types.Select(list => string.Join(",", list)).ToList();
        return new
        {
            objects = new[] { "agent", "client" }, forms = StreamFormNames, content = contents[0],
            event_types = types[0], sse_event_types = types[4],
            all_forms_equal = text.All(t => t == text[0]) && contents.All(c => c == contents[0]),
        };
    }

    /// <summary>agent_policy_forms: the four policy forms on the Agent and on the client, the blocking forms with a
    /// synchronous allow-all policy and the asynchronous forms with an asynchronous (pending) one.</summary>
    public static async Task<object> PolicyForms(IshClient client)
    {
        var counts = new List<int>();
        var contents = new List<string?>();
        var types = new List<string>();
        var requests = 0;
        Func<JsonElement, object?> decide = _ => { Interlocked.Increment(ref requests); return true; };
        Func<JsonElement, CancellationToken, ValueTask<object?>> evaluate = async (_, token) =>
        {
            Interlocked.Increment(ref requests);
            await Task.Delay(5, token);
            return true;
        };
        async Task Once(Func<Task<JsonElement>> call, List<string?>? events = null)
        {
            requests = 0;
            contents.Add(Content(await call()));
            counts.Add(requests);
            if (events is not null) types.Add(string.Join(",", events));
        }
        foreach (var onAgent in new[] { true, false })
        {
            Agent agent() => new(client, PolicyRequest());
            await Once(() => Task.FromResult(onAgent ? agent().RunWithPolicy(decide) : client.RunWithPolicy(PolicyRequest(), decide)));
            await Once(() => onAgent ? agent().RunWithPolicyAsync(evaluate) : client.RunWithPolicyAsync(PolicyRequest(), evaluate));
            var events = new List<string?>();
            await Once(() => Task.FromResult(onAgent ? agent().StreamWithPolicy(item => events.Add(Type(item)), decide)
                : client.StreamWithPolicy(PolicyRequest(), item => events.Add(Type(item)), decide)), events);
            var asyncEvents = new List<string?>();
            await Once(() => onAgent ? agent().StreamWithPolicyAsync(item => asyncEvents.Add(Type(item)), evaluate)
                : client.StreamWithPolicyAsync(PolicyRequest(), item => asyncEvents.Add(Type(item)), evaluate), asyncEvents);
        }
        return new
        {
            objects = new[] { "agent", "client" }, forms = new[] { "run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async" },
            content = contents[0], policy_requests = counts[0],
            all_forms_equal = contents.All(c => c == contents[0]) && counts.All(c => c == counts[0]) && types.All(t => t == types[0]),
            lambda_kinds = new[] { "sync", "async" },
        };
    }

    /// <summary>agent_registration_forms: tools echo and lookup, workflow publish and the portable subagent helper registered
    /// one at a time and as lists, on the Agent and on the request; the sorted tool names the model first sees.</summary>
    public static object RegistrationForms(IshClient client)
    {
        var helper = new SubagentDefinition { Name = "helper", Description = "Helps", Instructions = "Help." };
        List<string?> Names(Func<AgentRequest, JsonElement> run)
        {
            var seen = new List<JsonElement>();
            run(Scripted(seen));
            var tools = seen[0].TryGetProperty("tools", out var list) ? list.EnumerateArray().ToList() : [];
            return [.. tools.Select(tool => tool.TryGetProperty("function", out var function) && function.TryGetProperty("name", out var fn)
                ? fn.GetString() : tool.TryGetProperty("name", out var plain) ? plain.GetString() : null).Order(StringComparer.Ordinal)];
        }
        var results = new[]
        {
            Names(request => new Agent(client, request).AddTool(Echo()).AddTool(Echo("lookup")).AddWorkflow(Echo("publish")).AddSubagent(helper).Run()),
            Names(request => new Agent(client, request).AddTools([Echo(), Echo("lookup")]).AddWorkflows([Echo("publish")]).AddSubagents([helper]).Run()),
            Names(request => client.Run(request.AddTool(Echo()).AddTool(Echo("lookup")).AddWorkflow(Echo("publish")).AddSubagent(helper))),
            Names(request => client.Run(request.AddTools([Echo(), Echo("lookup")]).AddWorkflows([Echo("publish")]).AddSubagents([helper]))),
        };
        return new
        {
            objects = new[] { "agent", "request" }, forms = new[] { "single", "list" }, model_tool_names = results[0],
            all_equal = results.All(names => names.SequenceEqual(results[0])),
        };
    }

    // A host persistence object whose end_trace answers synchronously.
    private static readonly HostPersistence SyncTraceStore = new() { EndTrace = _ => { } };

    // A host persistence object whose end_trace answers with a still-pending task.
    private static readonly HostPersistence PendingTraceStore = new() { EndTraceAsync = async _ => await Later(null) };

    // A still-pending answer: completes after a short delay.
    private static async ValueTask<object?> Later(object? value)
    {
        await Task.Delay(10);
        return value;
    }

    /// <summary>host_handler_forms: each host handler kind, synchronous and asynchronous (a pending task), served by a
    /// blocking call (Run / RunWithPolicy) and by an asynchronous one (RunAsync / RunWithPolicyAsync): the run's content,
    /// or the code of the error that ends it.</summary>
    public static async Task<object> HandlerForms(IshClient client)
    {
        AgentRequest WithTool(bool sync, bool workflow, string name)
        {
            var tool = new Tool { Name = name, Description = "Echo a value", Parameters = ValueSchema };
            tool = sync ? tool with { Execute = (_, _) => "ok" } : tool with { ExecuteAsync = (_, _) => Later("ok") };
            var request = Scripted(null, ToolCall(name, new { value = "x" }));
            return workflow ? request with { Workflows = [tool] } : request with { Tools = [tool] };
        }
        AgentRequest Subagent(bool sync)
        {
            var subagent = sync ? new HostSubagent("helper", "Helps", (_, _, _) => "ok") : new HostSubagent("helper", "Helps", (_, _, _) => Later("ok"));
            return Scripted(null, ToolCall("task", new { subagent_name = "helper", prompt = "go" })) with { Subagents = [subagent] };
        }
        AgentRequest Model(bool sync) => sync
            ? Scripted(null)
            : Scripted(null) with { ModelProvider = JsonModels.JsonAsync((_, _) => Later(new { content = "done" })) };
        AgentRequest Lifecycle(bool sync) => sync
            ? Scripted(null) with { Lifecycle = _ => null }
            : Scripted(null) with { LifecycleAsync = async _ => { await Task.Delay(10); return null; } };
        AgentRequest Persistence(bool sync) => Scripted(null) with
        {
            HostPersistence = sync ? SyncTraceStore : PendingTraceStore,
        };
        var kinds = new (string Kind, Func<bool, AgentRequest> Request)[]
        {
            ("tool", sync => WithTool(sync, false, "echo")), ("workflow", sync => WithTool(sync, true, "publish")),
            ("subagent", Subagent), ("model", Model), ("lifecycle", Lifecycle), ("policy", _ => PolicyRequest()),
            ("persistence", Persistence),
        };
        Func<JsonElement, object?> decide = _ => true;
        Func<JsonElement, CancellationToken, ValueTask<object?>> evaluate = (_, _) => Later(true);
        async Task<string?> Outcome(Func<Task<JsonElement>> call)
        {
            try { return Content(await call()); }
            catch (IshException error) { return error.Code; }
        }
        var results = new Dictionary<string, object> { ["kinds"] = kinds.Select(k => k.Kind).ToArray() };
        foreach (var (kind, request) in kinds)
        {
            var policy = kind == "policy";
            Task<string?> Blocking(bool sync) => Outcome(() => Task.FromResult(!policy ? client.Run(request(sync))
                : sync ? client.RunWithPolicy(request(sync), decide) : client.RunWithPolicy(request(sync), evaluate)));
            Task<string?> Async(bool sync) => Outcome(() => !policy ? client.RunAsync(request(sync))
                : sync ? client.RunWithPolicyAsync(request(sync), decide) : client.RunWithPolicyAsync(request(sync), evaluate));
            results[kind] = new Dictionary<string, string?>
            {
                ["sync_in_blocking"] = await Blocking(true), ["sync_in_async"] = await Async(true),
                ["async_in_async"] = await Async(false), ["async_in_blocking"] = await Blocking(false),
            };
        }
        return results;
    }

    /// <summary>callable_requirements: a null handler or generate function is reported to Rust, whose error is raised.</summary>
    public static object CallableRequirements()
    {
        object Refused(Action action)
        {
            try { action(); return new { code = (string?)null, message = (string?)null }; }
            catch (IshException error) { return new { code = (string?)error.Code, message = (string?)error.Message }; }
        }
        return new
        {
            handler = Refused(() => new HostHandlers().Add("x", (HostHandler)null!)),
            generate = Refused(() => _ = new HostModelProvider((HostModelHandler)null!)),
        };
    }

    /// <summary>host_argument_checks: a value the host cannot hand Rust (a wrong sandbox, a host provider given as a model, an option no primitive takes) is reported to Rust, whose error is raised.</summary>
    public static object HostArgumentChecks()
    {
        object Refused(Action action)
        {
            try { action(); return new { code = (string?)null, message = (string?)null }; }
            catch (IshException error) { return new { code = (string?)error.Code, message = (string?)error.Message }; }
        }
        using var client = new IshClient(Environment.GetEnvironmentVariable("ISH_NATIVE_LIBRARY"));
        return new
        {
            sandbox_or_path = Refused(() => _ = Functions.FilesystemTools(42)),
            model_argument = Refused(() => _ = client.ModelArgumentCheck(new ModelArgumentCheckRequest { Field = ModelArgumentCheckRequestField.Model, HostProvider = true, Config = false })),
            options = Refused(() => _ = client.HostOptionsValidate(new HostOptionsValidateRequest { Kind = HostOptionsValidateRequestKind.HostSubagent, Options = ["bogus"] })),
        };
    }
}
