using System.Net.Sockets;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>The asynchronous host handlers (ValueTask-returning, with the call's CancellationToken) of McpServer, A2ARouter,
/// ACPServer and the workflow step handlers. These restore what sdks/csharp offered (Func&lt;..., CancellationToken,
/// ValueTask&lt;...&gt;&gt; handlers; the AgentHttpServer handler timeout is in PortHttpServerTests). See
/// sdks/generator/TEST_PORT_LEDGER.md.</summary>
public static class PortAsyncHandlerTests
{
    private static IReadOnlyDictionary<string, object?> Tool(string name) =>
        new Dictionary<string, object?> { ["name"] = name, ["description"] = name, ["inputSchema"] = new { type = "object" } };

    private static string CallTool(string name, int id = 1) =>
        Raw(new { jsonrpc = "2.0", id, method = "tools/call", @params = new { name, arguments = new { } } });

    [Test]
    public static async Task McpAsyncHandlersAwaitAndReceiveTheirRequestsToken()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        server.AddTool(Tool("later"), async (args, token) =>
        {
            await Task.Delay(30, token);
            return "async-result";
        });
        using var source = new CancellationTokenSource();
        CancellationToken seen = default;
        server.AddTool(Tool("token"), (args, token) =>
        {
            seen = token;
            return ValueTask.FromResult<object?>("saw-token");
        });
        var later = (await server.HandleRequestAsync(CallTool("later")))!;
        Check.Equal("async-result", El(later["result"]).GetProperty("content")[0].GetProperty("text").GetString(), "awaited result");
        var answered = server.HandleRequest(CallTool("token", 2), source.Token)!;
        Check.Equal("saw-token", El(answered["result"]).GetProperty("content")[0].GetProperty("text").GetString(), "token handler result");
        Check.That(seen.CanBeCanceled && seen != source.Token, "the handler gets its request's own cancellable token");

        // Cancelling the call while a handler runs cancels that handler's token.
        using var midway = new CancellationTokenSource();
        var cancelled = new TaskCompletionSource();
        server.AddTool(Tool("wait"), async (args, token) =>
        {
            midway.Cancel();
            try { await Task.Delay(Timeout.Infinite, token); }
            catch (OperationCanceledException) { cancelled.TrySetResult(); throw; }
            return "never";
        });
        try { await server.HandleRequestAsync(CallTool("wait", 3), midway.Token); }
        catch (IshException) { }
        Check.That(cancelled.Task.Wait(TimeSpan.FromSeconds(10)), "cancelling the call cancels the handler's token");
    }

    [Test]
    public static async Task McpAsyncHandlerFailureIsTheHandlersFailure()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        server.AddTool(Tool("boom"), async (_, token) =>
        {
            await Task.Yield();
            throw new InvalidOperationException("async handler exploded");
        });
        var response = (await server.HandleRequestAsync(CallTool("boom")))!;
        var text = Raw(response);
        Check.That(text.Contains("async handler exploded", StringComparison.Ordinal), $"failure text: {text}");
    }

    [Test]
    public static void McpAsyncHandlerObservesACancelledCall()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        var started = new TaskCompletionSource();
        var observed = new TaskCompletionSource();
        server.AddTool(Tool("wait"), async (_, token) =>
        {
            started.TrySetResult();
            try { await Task.Delay(Timeout.Infinite, token); }
            catch (OperationCanceledException) { observed.TrySetResult(); throw; }
            return "never";
        });
        using var source = new CancellationTokenSource();
        var call = server.HandleRequestAsync(CallTool("wait"), source.Token);
        Check.That(started.Task.Wait(TimeSpan.FromSeconds(10)), "the handler started");
        source.Cancel();
        Check.That(observed.Task.Wait(TimeSpan.FromSeconds(10)), "the handler observed the cancellation of the call");
        try { call.Wait(TimeSpan.FromSeconds(10)); } catch (AggregateException error) when (error.InnerException is IshException) { }
        Check.That(call.IsCompleted, "a cancelled call ends");
    }

    [Test]
    public static async Task McpAsyncFixedHandlerSetterWorks()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        server.AddResource(new Dictionary<string, object?> { ["uri"] = "mem://a", ["name"] = "a" }, async (_, _) =>
        {
            await Task.Yield();
            return "resource-body";
        });
        var read = (await server.HandleRequestAsync(Raw(new { jsonrpc = "2.0", id = 1, method = "resources/read", @params = new { uri = "mem://a" } })))!;
        Check.That(Raw(read).Contains("resource-body", StringComparison.Ordinal), $"resource: {Raw(read)}");
        Check.Equal("handler is required", Check.Throws<InvalidArgumentException>(() => server.AddTool(Tool("x"), (Func<JsonElement, CancellationToken, ValueTask<object?>>)null!), "null async handler").Message, "Rust's message");
    }

    [Test]
    public static async Task A2AAsyncEndpointHandlerRuns()
    {
        using var client = new IshClient();
        using var router = new A2ARouter(client);
        router.RegisterEndpoint("worker", async (message, token) =>
        {
            await Task.Delay(20, token);
            return new { accepted = true, task = message.GetProperty("payload").GetProperty("task").GetString() };
        });
        var created = router.CreateMessage("a", "worker", "ping", new { task = "async" });
        var reply = await router.SendAsync(created);
        Check.Equal("dispatched", El(reply.Status).GetString(), "status");
        Check.That(Raw(reply).Contains("async", StringComparison.Ordinal), $"reply: {Raw(reply)}");
    }

    [Test]
    public static void AcpAsyncRunnerIsAwaitedWithTheCallsToken()
    {
        using var client = new IshClient();
        CancellationToken seen = default;
        using var acp = new ACPServer(client);
        acp.SetRunner(async (prompt, _, token) =>
        {
            seen = token;
            await Task.Delay(20, token);
            return "async:" + prompt;
        });
        var sessionId = acp.HandleRPC("""{"jsonrpc":"2.0","id":4,"method":"session/create"}""")!.Value.GetProperty("result").GetProperty("sessionId").GetString()!;
        using var source = new CancellationTokenSource();
        var reply = acp.HandleRPC(Raw(new { jsonrpc = "2.0", id = 5, method = "session/prompt", @params = new { sessionId, prompt = "go" } }), source.Token)!.Value;
        Check.That(reply.GetRawText().Contains("async:go", StringComparison.Ordinal), $"reply: {reply}");
        Check.That(seen.CanBeCanceled, "runner token is cancellable");
        Check.Throws<InvalidArgumentException>(() => acp.SetRunner((Func<string, string, CancellationToken, ValueTask<string>>)null!), "runner is required");
    }

    [Test]
    public static void WorkflowAsyncStepHandlersAreAwaited()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var graph = new WorkflowGraphBuilder().Entry("a").AddStep("a", "slow").AddEdge("a", "END").Build();
        var request = new WorkflowGraphRunRequest
        {
            Handle = store.Handle, WorkflowId = "cs-async-graph", Graph = graph,
            InitialState = new Dictionary<string, object?>(),
        };
        CancellationToken seen = default;
        using var source = new CancellationTokenSource();
        var result = client.WorkflowGraphRunHandlers(request, new Dictionary<string, AsyncStepHandler>
        {
            ["slow"] = async (name, input, token) =>
            {
                seen = token;
                await Task.Delay(20, token);
                return new Dictionary<string, object?> { ["done"] = name };
            },
        }, null, source.Token);
        Check.Equal("slow", ((JsonElement)result.State!).GetProperty("done").GetString(), "async step output");
        Check.That(seen.CanBeCanceled, "the step handler gets its request's own token (cancelled by the call's token or Rust's __ish_cancel)");
    }

    [Test]
    public static async Task WorkflowAsyncStepHandlersRunThroughTheAsyncEntryPoint()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var graph = new WorkflowGraphBuilder().Entry("a").AddStep("a", "slow").AddEdge("a", "END").Build();
        var request = new WorkflowGraphRunRequest
        {
            Handle = store.Handle, WorkflowId = "cs-async-graph-2", Graph = graph,
            InitialState = new Dictionary<string, object?>(),
        };
        var result = await client.WorkflowGraphRunHandlersAsync(request, null, async (name, _, token) =>
        {
            await Task.Delay(10, token);
            return new Dictionary<string, object?> { ["ran"] = name };
        });
        Check.Equal("slow", ((JsonElement)result.State!).GetProperty("ran").GetString(), "fallback async handler");
    }

    [Test]
    public static void WorkflowAsyncCallbackStepGetsTheCallsToken()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var request = new WorkflowCallbackStepRunRequest { Handle = store.Handle, WorkflowId = "cs-async-step", StepName = "s", StepKey = "s-1" };
        CancellationToken seen = default;
        using var source = new CancellationTokenSource();
        var result = client.WorkflowCallbackStepRunHandler(request, async (input, token) =>
        {
            seen = token;
            await Task.Yield();
            return new { ok = true };
        }, source.Token);
        Check.That(result is not null, "result");
        Check.That(seen.CanBeCanceled, "the step's token follows the call (cancellable)");
    }
}
