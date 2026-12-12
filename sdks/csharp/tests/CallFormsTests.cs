using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>Every agent call has a blocking and an asynchronous form with the same overloads; a blocking call serves its
/// handlers synchronously, so a pending handler task ends it with Rust's async_handler_in_sync_call; tools, workflows
/// and subagents register as lists or one at a time.</summary>
public static class CallFormsTests
{
    private static AgentRunRequest Scripted(List<JsonElement> seen, params object[] responses)
    {
        var calls = 0;
        return new AgentRunRequest
        {
            Model = new ModelConfig { Name = "call-forms-test" },
            UserPrompt = "go",
            ModelCallbackAsync = (request, _) =>
            {
                lock (seen) seen.Add(request.Clone());
                var call = Interlocked.Increment(ref calls) - 1;
                return ValueTask.FromResult<object?>(call < responses.Length ? responses[call] : new { content = "done" });
            },
        };
    }

    private static readonly object EchoCall = new { tool_calls = new[] { new { id = "call_1", name = "echo", arguments = new { value = "x" } } } };

    private static AgentTool Tool(string name, Func<JsonElement, CancellationToken, ValueTask<object?>>? execute = null) => new()
    {
        Name = name, Description = name, Parameters = Check.Json("""{"type":"object","properties":{"value":{"type":"string"}}}"""),
        ExecuteAsync = execute ?? ((_, _) => ValueTask.FromResult<object?>($"{name}:ok")),
    };

    private static async ValueTask<object?> Pending(JsonElement _, CancellationToken __)
    {
        await Task.Yield();
        return "echo:ok";
    }

    // Still pending when the blocking call looks at it (a Task.Yield continuation can finish first on a busy machine).
    private static ValueTask<object?> Unsettled() => new(new TaskCompletionSource<object?>().Task);

    [Test]
    public static async Task APendingHandlerFailsTheBlockingFormsAndIsAwaitedByTheAsyncForms()
    {
        using var client = new IshClient();
        AgentRunRequest Request() => Scripted([], EchoCall, new { content = "done" }) with { Tools = [Tool("echo", Pending)] };
        AgentRunRequest Blocked() => Request() with { Tools = [Tool("echo", (_, _) => Unsettled())] };
        Func<JsonElement, CancellationToken, ValueTask<object?>> allow = (_, _) => ValueTask.FromResult<object?>(true);
        foreach (var (form, call) in new (string, Action)[]
                 {
                     ("Run", () => client.Run(Blocked())),
                     ("Stream", () => client.Stream(Blocked(), _ => { })),
                     ("RunWithPolicy", () => client.RunWithPolicy(Blocked(), allow)),
                     ("StreamWithPolicy", () => client.StreamWithPolicy(Blocked(), _ => { }, allow)),
                     ("Agent.StreamSse", () => new Agent(client, Blocked()).StreamSse(_ => { })),
                 })
        {
            var error = Check.Throws<AsyncHandlerInSyncCallException>(call, form);
            Check.Equal("async_handler_in_sync_call", error.Code, $"{form}: Rust's code");
        }
        Check.Equal("done", (await client.RunAsync(Request())).GetProperty("content").GetString(), "RunAsync awaits the handler");
        Check.Equal("done", (await client.RunWithPolicyAsync(Request(), allow)).GetProperty("content").GetString(), "RunWithPolicyAsync");
        Check.Equal("done", (await client.StreamWithPolicyAsync(Request(), _ => { }, allow)).GetProperty("content").GetString(), "StreamWithPolicyAsync");
        var events = new List<string>();
        await foreach (var item in client.StreamAsync(Request())) events.Add(item.GetProperty("event_type").GetString()!);
        Check.That(events.Contains("tool_end") && events[^1] == "done", "StreamAsync awaits the handler");
    }

    [Test]
    public static void APendingPolicyDecisionFailsABlockingCallWithTheSameCode()
    {
        using var client = new IshClient();
        // A literal tool argument makes Rust ask the host policy.
        var request = Scripted([], EchoCall, new { content = "done" }) with { Tools = [Tool("echo")], SanitizeLiteralArguments = true };
        var asked = 0;
        ValueTask<object?> Later(JsonElement _, CancellationToken __) { Interlocked.Increment(ref asked); return Unsettled(); }
        var error = Check.Throws<AsyncHandlerInSyncCallException>(() => client.StreamWithPolicy(request, _ => { }, Later), "pending decision");
        Check.Equal("async_handler_in_sync_call", error.Code, "Rust's code");
        Check.That(asked == 1, "the decision was asked once");
    }

    [Test]
    public static void ToolsWorkflowsAndSubagentsRegisterAsListsOrOneAtATime()
    {
        using var client = new IshClient();
        var helper = new AgentSubagent { Name = "helper", Description = "Helps", Instructions = "Help." };
        string[] Names(AgentRunRequest request)
        {
            var seen = new List<JsonElement>();
            var scripted = Scripted(seen, new { content = "done" });
            client.Run(request with { Model = scripted.Model, ModelCallbackAsync = scripted.ModelCallbackAsync, UserPrompt = "go" });
            return [.. PortSupport.ToolNamesOf(seen[0]).Order(StringComparer.Ordinal)];
        }
        var lists = Names(new AgentRunRequest { Tools = [Tool("echo"), Tool("lookup")], Workflows = [Tool("publish")], Subagents = [helper] });
        var single = Names(new AgentRunRequest().AddTool(Tool("echo")).AddTool(Tool("lookup")).AddWorkflow(Tool("publish")).AddSubagent(helper));
        Check.Equal("echo,lookup,publish,task", string.Join(",", lists), "the model's tools");
        Check.Equal(string.Join(",", lists), string.Join(",", single), "one at a time equals the lists");
        var seenByAgent = new List<JsonElement>();
        var agent = new Agent(client, Scripted(seenByAgent, new { content = "done" }))
            .AddTool(Tool("echo")).AddTool(Tool("lookup")).AddWorkflow(Tool("publish")).AddSubagent(helper);
        agent.Run("go");
        Check.Equal(string.Join(",", lists), string.Join(",", PortSupport.ToolNamesOf(seenByAgent[0]).Order(StringComparer.Ordinal)), "Agent.Add*");
    }
}
