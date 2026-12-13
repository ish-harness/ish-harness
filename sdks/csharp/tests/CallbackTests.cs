using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>Host callbacks driven by Rust through the completion entry point of an agent run: model, tool, lifecycle,
/// policy, stream, cancellation and failure capture. The model is served by the host model callback, so no HTTP server
/// is involved.</summary>
public static class CallbackTests
{
    private static readonly JsonElement EchoParameters = Check.Json("""{"type":"object","properties":{"text":{"type":"string"}}}""");

    private static Tool Echo(Func<JsonElement, object?> execute) =>
        new() { Name = "echo", Description = "Echo text", Parameters = EchoParameters, ExecuteAsync = (arguments, _) => ValueTask.FromResult(execute(arguments)) };

    private static AgentRequest Request(string name, Func<JsonElement, CancellationToken, ValueTask<object?>> model, params Tool[] tools) => new()
    {
        AgentName = name, SystemPrompt = "Use tools.", UserPrompt = "go", Tools = tools.Length == 0 ? null : tools, ModelProvider = JsonModels.JsonAsync(model),
    };

    private static ValueTask<object?> Final(string content) => ValueTask.FromResult<object?>(PortSupport.MockFinal(content));

    private static ValueTask<object?> ToolCall(string text) => ValueTask.FromResult<object?>(PortSupport.MockToolCall("echo", new { text }));

    [Test]
    public static void ModelToolAndLifecycleCallbacksAreDrivenByRust()
    {
        using var client = new IshClient();
        int modelCalls = 0, lifecycleCalls = 0;
        var seen = new List<string>();
        var result = client.Run(Request("cs-host-model", (_, _) => ++modelCalls == 1 ? ToolCall("hello") : Final("42"),
            Echo(arguments =>
            {
                lock (seen) seen.Add($"echo:{arguments.GetProperty("text").GetString()}");
                return "echoed";
            })) with
        {
            Lifecycle = _ =>
            {
                Interlocked.Increment(ref lifecycleCalls);
                return null; // no change
            },
        });
        Check.Equal("42", result.GetProperty("content").GetString(), "content");
        Check.Equal(1, result.GetProperty("tool_calls_count").GetInt32(), "tool_calls_count");
        Check.Equal(2, modelCalls, "model calls");
        Check.That(seen.SequenceEqual(["echo:hello"]), $"tool calls: {string.Join(",", seen)}");
        Check.That(lifecycleCalls > 0, "Rust never called the lifecycle callback");
    }

    [Test]
    public static void StreamDeliversEvents()
    {
        using var client = new IshClient();
        var events = new List<StreamEvent>();
        var result = client.StreamTo(Request("cs-stream", (_, _) => Final("done")), events.Add);
        Check.Equal("done", result.GetProperty("content").GetString(), "content");
        Check.That(events.Count > 0 && events.All(e => e.EventType.Length > 0), $"stream events: {events.Count}");
    }

    [Test]
    public static void PolicyDecisionIsAppliedByRust()
    {
        using var client = new IshClient();
        var asked = 0;
        var seen = new List<string?>();
        var calls = 0;
        var request = Request("cs-policy", (_, _) => ++calls == 1 ? ToolCall("password=hunter2") : Final("ok"), Echo(arguments =>
        {
            lock (seen) seen.Add(arguments.GetProperty("text").GetString());
            return "ok";
        })) with { SanitizeLiteralArguments = true };
        client.RunWithPolicy(request, (policy, _) =>
        {
            Interlocked.Increment(ref asked);
            if (policy.TryGetProperty("action", out var action) && action.GetString() == "sanitize")
                return ValueTask.FromResult<object?>(new { allowed = true, sanitized_payload = policy.GetProperty("payload").GetString()!.Replace("password=hunter2", "password=[REDACTED_PASSWORD]") });
            return ValueTask.FromResult<object?>(new { allowed = true });
        });
        Check.That(asked > 0, "Rust never asked the host policy");
        Check.That(seen.SequenceEqual(["password=[REDACTED_PASSWORD]"]), $"tool did not receive the host-sanitized arguments: {string.Join(",", seen)}");
    }

    [Test]
    public static void ToolFailureIsReportedToTheModelAndModelFailureFailsTheRun()
    {
        using var client = new IshClient();
        var calls = 0;
        JsonElement second = default;
        var result = client.Run(Request("cs-tool-failure", (request, _) =>
        {
            if (++calls == 1) return ToolCall("x");
            second = request;
            return Final("recovered");
        }, Echo(_ => throw new InvalidOperationException("tool exploded"))));
        Check.Equal("recovered", result.GetProperty("content").GetString(), "a tool failure is not fatal");
        Check.That(second.GetRawText().Contains("tool exploded"), "the model did not see the tool failure text");

        var error = Check.Throws<IshException>(() => client.Run(Request("cs-model-failure", (_, _) => throw new InvalidOperationException("model callback boom"))), "model failure");
        Check.That(error.Message.Contains("model callback boom") && error.InnerException is InvalidOperationException, $"callback failure was not captured: {error.Message}");
    }

    [Test]
    public static void CancellationTokenCancelsTheRunInRust()
    {
        using var client = new IshClient();
        using var cancellation = new CancellationTokenSource();
        var calls = 0;
        var error = Check.Throws<IshException>(() => client.Run(Request("cs-cancel", (_, _) =>
        {
            if (Interlocked.Increment(ref calls) == 2) cancellation.Cancel(); // from inside a callback
            return calls > 50 ? Final("never cancelled") : ToolCall("loop");
        }, Echo(_ => "again")), cancellation.Token), "cancelled run");
        Check.That(calls < 50, $"Rust kept running after cancellation ({calls} model calls)");
        Check.That(error.Message.Contains("cancel", StringComparison.OrdinalIgnoreCase), $"unexpected failure: {error.Message}");

        using var already = new CancellationTokenSource();
        already.Cancel();
        var modelCalls = 0;
        Check.Throws<IshException>(() => client.Run(Request("cs-precancelled", (_, _) =>
        {
            modelCalls++;
            return Final("ran");
        }), already.Token), "pre-cancelled run");
        Check.Equal(0, modelCalls, "model calls after a pre-cancelled token");
    }

    [Test]
    public static void EachRequestGetsItsOwnTokenThatTheCallCancels()
    {
        using var client = new IshClient();
        using var cancellation = new CancellationTokenSource();
        var started = new TaskCompletionSource<CancellationToken>(TaskCreationOptions.RunContinuationsAsynchronously);
        // The async form: a blocking Run refuses a pending async tool (async_handler_in_sync_call).
        var run = client.RunAsync(Request("cs-request-token", (_, _) => ToolCall("wait"), new Tool
        {
            Name = "echo", Parameters = EchoParameters,
            ExecuteAsync = async (_, token) =>
            {
                started.TrySetResult(token);
                await Task.Delay(Timeout.Infinite, token);
                return "never";
            },
        }), cancellation.Token);
        Check.That(started.Task.Wait(TimeSpan.FromSeconds(30)), "the tool never started");
        var toolToken = started.Task.Result;
        Check.That(toolToken != cancellation.Token && !toolToken.IsCancellationRequested, "the tool's token is its request's own");
        cancellation.Cancel();
        Check.Throws<CancelledException>(() => run.GetAwaiter().GetResult(), "cancelled run");
        Check.That(toolToken.IsCancellationRequested, "cancelling the call did not cancel the tool request's token");
    }

    [Test]
    public static void ABlockingRunRefusesAPendingAsyncToolWithoutCancellingAnyToken()
    {
        using var client = new IshClient();
        using var cancellation = new CancellationTokenSource();
        var toolToken = new TaskCompletionSource<CancellationToken>();
        var release = new TaskCompletionSource();
        var error = Check.Throws<AsyncHandlerInSyncCallException>(() => client.Run(Request("cs-refuse-async", (_, _) => ToolCall("wait"), new Tool
        {
            Name = "echo", Parameters = EchoParameters,
            ExecuteAsync = async (_, token) =>
            {
                toolToken.TrySetResult(token);
                await release.Task;
                return "late";
            },
        }), cancellation.Token), "a pending async tool in a blocking run");
        Check.That(error.Message.Length > 0, "Rust's message");
        Check.That(!cancellation.IsCancellationRequested, "the refusal cancelled the caller's token");
        Check.That(toolToken.Task.Wait(TimeSpan.FromSeconds(30)) && !toolToken.Task.Result.IsCancellationRequested, "the refusal cancelled the tool's token");
        cancellation.Cancel();
        Check.That(toolToken.Task.Result.IsCancellationRequested, "the caller's cancellation still reaches the refused tool");
        release.SetResult();
    }

    [Test]
    public static void CallbacksMayCallBackIntoTheClient()
    {
        using var client = new IshClient();
        var calls = 0;
        var result = client.Run(Request("cs-reentrant", (_, _) => ++calls == 1 ? ToolCall("x") : Final("done"),
            Echo(_ => JsonSerializer.Serialize(client.IdGenerate(new IdGenerateRequest()), IshJson.Options))));
        Check.Equal("done", result.GetProperty("content").GetString(), "content");
    }
}
