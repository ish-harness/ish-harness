using System.Collections.Concurrent;
using System.Text.Json;
using System.Text.RegularExpressions;

namespace Ish.Harness.Tests;

/// <summary>SDK features owned by Rust since ABI 1.116: the host persistence object, delegation limits, cancellation
/// of host model and tool callbacks, MCP tools as agent tools and persistence.resolve.</summary>
public static class Phase2Tests
{
    private static readonly JsonElement EchoParameters = Check.Json("""{"type":"object","properties":{"text":{"type":"string"}}}""");

    private static AgentTool Echo(Func<JsonElement, CancellationToken, ValueTask<object?>> execute, bool? readOnly = null) =>
        new() { Name = "echo", Description = "Echo text", Parameters = EchoParameters, ExecuteAsync = execute, ReadOnly = readOnly };

    /// <summary>Records every hook call; hooks complete asynchronously.</summary>
    private sealed class Recorder(object? history = null) : IHostPersistence
    {
        public readonly ConcurrentQueue<HostPersistenceCall> Calls = new();

        // A blocking run serves its hooks synchronously: a hook answers with a completed task.
        private ValueTask<object?> Record(HostPersistenceCall call, object? result = null)
        {
            Calls.Enqueue(call);
            return ValueTask.FromResult(result);
        }

        public ValueTask<object?> StartTraceAsync(HostPersistenceCall call) => Record(call);
        public ValueTask<object?> GetSessionHistoryAsync(HostPersistenceCall call) => Record(call, history);
        public ValueTask<object?> LogSpanAsync(HostPersistenceCall call) => Record(call);
        public ValueTask<object?> EndTraceAsync(HostPersistenceCall call) => Record(call);
        public ValueTask<object?> SaveSessionMessageAsync(HostPersistenceCall call) => Record(call);
    }

    private static AgentRunRequest PersistedRequest(IHostPersistence persistence) => new()
    {
        AgentName = "keeper", SystemPrompt = "s", UserPrompt = "p", TraceId = "tr_host", SessionId = "sess-1",
        History = Check.Json("""[{"role":"user","content":"caller turn"}]"""),
        Tools = [Echo((_, _) => ValueTask.FromResult<object?>("echoed"))],
        HostPersistence = persistence,
    };

    // ---- host persistence (row 19) ----

    [Test]
    public static void HostPersistenceHooksRunInRustsOrderWithRustsSpanIds()
    {
        using var client = new IshClient();
        var recorder = new Recorder(history: new[] { new { role = "user", content = "earlier" }, new { role = "assistant", content = "before" } });
        var (result, modelRequests) = PortSupport.RunMockModel(client, PersistedRequest(recorder), step => step == 0
            ? PortSupport.MockToolCall("echo", new { text = "x" })
            : PortSupport.MockFinal("done"));
        Check.Equal("done", result.GetProperty("content").GetString(), "content");
        var calls = recorder.Calls.ToArray();
        var hooks = calls.Select(call => call.Hook).ToArray();
        Check.That(hooks.SequenceEqual(["start_trace", "get_session_history", "log_span", "log_span", "log_span", "end_trace",
            "save_session_message", "save_session_message", "save_session_message", "save_session_message", "save_session_message"]),
            "hook order: " + string.Join(",", hooks));
        Check.That(calls[0].TraceId == "tr_host" && calls[0].AgentName == "keeper" && calls[0].InputPrompt == "p" && calls[0].StartTime > 1.0e9,
            "start_trace fields");
        Check.Equal("sess-1", calls[1].SessionId, "get_session_history session");
        var spanId = new Regex(@"^sp_(model|tool)_tr_host_\d+_[0-9a-f]{6}$");
        foreach (var span in calls[2..5])
            Check.That(span.SpanId is { } id && spanId.IsMatch(id) && span.TraceId == "tr_host", "span id: " + span.SpanId);
        Check.That(calls[2..5].Select(span => span.EntityType).SequenceEqual(["model", "tool", "model"]), "span entity types");
        Check.That(calls[5].OutputResponse == "done" && calls[5].DurationMs >= 0 && calls[5].Status is null, "end_trace of a completed run");
        Check.That(calls[6..].All(call => call.SessionId == "sess-1" && call.Role is not null), "save_session_message fields");
        // The model saw the persisted session before the caller's history.
        var first = modelRequests[0].ToString();
        Check.That(first.IndexOf("earlier", StringComparison.Ordinal) is >= 0 and var at && at < first.IndexOf("caller turn", StringComparison.Ordinal),
            "get_session_history was not used: " + first);
    }

    [Test]
    public static void OnlyTheDeclaredHooksAreCalledAndAFailingHookFailsTheRun()
    {
        using var client = new IshClient();
        var recorder = new EndTraceOnly();
        Check.That(HostPersistenceHooks.Implemented(recorder).SequenceEqual(["end_trace"]), "implemented hooks");
        PortSupport.RunMockModel(client, PersistedRequest(recorder), _ => PortSupport.MockFinal("ok"));
        Check.That(recorder.Calls.Select(call => call.Hook).SequenceEqual(["end_trace"]), "declared hooks: " + string.Join(",", recorder.Calls.Select(c => c.Hook)));
        var none = Check.Throws<IshException>(() => PortSupport.RunMockModel(client, PersistedRequest(new NoHooks()), _ => PortSupport.MockFinal("never")),
            "a persistence object with no hooks");
        Check.That(none.Message.Contains("declares no hooks", StringComparison.Ordinal), "Rust refuses it: " + none.Message);

        var failing = new FailingHistory();
        var error = Check.Throws<IshException>(() => PortSupport.RunMockModel(client, PersistedRequest(failing), _ => PortSupport.MockFinal("never")),
            "a failing get_session_history");
        Check.That(error.Message.Contains("store offline", StringComparison.Ordinal), "the hook's error fails the run: " + error.Message);

        var both = PersistedRequest(new Recorder()) with { PersistenceHandle = "persistence_1" };
        Check.Throws<IshException>(() => client.Run(both with { ModelCallbackAsync = (_, _) => ValueTask.FromResult<object?>(PortSupport.MockFinal("x")) }),
            "host persistence with persistence_handle");
    }

    private sealed class EndTraceOnly : IHostPersistence
    {
        public readonly ConcurrentQueue<HostPersistenceCall> Calls = new();
        public ValueTask<object?> EndTraceAsync(HostPersistenceCall call)
        {
            Calls.Enqueue(call);
            return ValueTask.FromResult<object?>(null);
        }
    }

    private sealed class NoHooks : IHostPersistence;

    private sealed class FailingHistory : IHostPersistence
    {
        public ValueTask<object?> GetSessionHistoryAsync(HostPersistenceCall call) => throw new InvalidOperationException("store offline");
    }

    [Test]
    public static async Task ACancelledStreamEndsTheHostTraceAsCancelled()
    {
        using var client = new IshClient();
        var recorder = new Recorder();
        var request = PersistedRequest(recorder) with
        {
            MaxTurns = 64,
            ModelCallbackAsync = async (_, _) =>
            {
                await Task.Delay(20);
                return PortSupport.MockToolCall("echo", new { text = "again" });
            },
        };
        await foreach (var _ in client.StreamAsync(request)) break;
        var calls = recorder.Calls.ToArray();
        Check.That(calls.Length > 0, "no hook was called");
        var last = calls[^1];
        Check.That(last.Hook == "end_trace" && last.Status == "cancelled" && last.Error is not null,
            $"last hook {last.Hook} status {last.Status} error {last.Error}");
        Check.That(calls.All(call => call.Hook != "log_span"), "a cancelled run logged spans");
    }

    // ---- delegation limits (row 5) ----

    private static string? NestedRunError(IshClient client, AgentRunRequest parent, AgentRunRequest nested)
    {
        string? nestedError = "handler not called";
        var request = parent with
        {
            SystemPrompt = "x",
            Subagents =
            [
                new AgentSubagent
                {
                    Name = "reviewer",
                    HostExecuteAsync = (_, _) =>
                    {
                        try { nestedError = "nested run succeeded: " + client.Run(nested with { ModelCallbackAsync = (_, _) => ValueTask.FromResult<object?>(PortSupport.MockFinal("child")) }); }
                        catch (IshException error) { nestedError = error.Code + ": " + error.Message; }
                        return ValueTask.FromResult<object?>("nested done");
                    },
                },
            ],
        };
        PortSupport.RunMockModel(client, request, step => step == 0
            ? PortSupport.MockToolCall("task", new { subagent_name = "reviewer", prompt = "go" })
            : PortSupport.MockFinal("done"));
        return nestedError;
    }

    [Test]
    public static void RustRefusesADelegationCycleAndADepthBeyondMaxDepth()
    {
        using var client = new IshClient();
        // A -> B -> A: the grandchild run named like the root is refused.
        string? cycle = "handler not called";
        var parent = new AgentRunRequest { AgentName = "agent_a", SystemPrompt = "x" };
        var child = new AgentRunRequest
        {
            AgentName = "agent_b", SystemPrompt = "x", UserPrompt = "b",
            Subagents = [new AgentSubagent
            {
                Name = "back",
                HostExecuteAsync = (_, _) =>
                {
                    try { cycle = "cycle run succeeded: " + client.Run(new AgentRunRequest { AgentName = "agent_a", SystemPrompt = "x", UserPrompt = "a", ModelCallbackAsync = (_, _) => ValueTask.FromResult<object?>(PortSupport.MockFinal("never")) }); }
                    catch (IshException error) { cycle = error.Code + ": " + error.Message; }
                    return ValueTask.FromResult<object?>("back done");
                },
            }],
        };
        string? childError = "handler not called";
        var request = parent with
        {
            Subagents = [new AgentSubagent
            {
                Name = "to_b",
                HostExecuteAsync = (_, _) =>
                {
                    var step = 0;
                    try
                    {
                        client.Run(child with
                        {
                            ModelCallbackAsync = (_, _) => ValueTask.FromResult<object?>(step++ == 0
                                ? PortSupport.MockToolCall("task", new { subagent_name = "back", prompt = "again" })
                                : PortSupport.MockFinal("b done")),
                        });
                        childError = null;
                    }
                    catch (IshException error) { childError = error.Message; }
                    return ValueTask.FromResult<object?>("b returned");
                },
            }],
        };
        PortSupport.RunMockModel(client, request, step => step == 0
            ? PortSupport.MockToolCall("task", new { subagent_name = "to_b", prompt = "go" })
            : PortSupport.MockFinal("done"));
        Check.That(childError is null, "A -> B must be allowed: " + childError);
        Check.That(cycle is not null && cycle.Contains("subagent_cycle", StringComparison.Ordinal) && cycle.Contains("agent_a", StringComparison.Ordinal),
            "Rust did not refuse A -> B -> A: " + cycle);

        // max_depth 0 on the root: the forwarded depth (1) has reached the limit, so the nested run is refused; 3 allows it.
        var depth = NestedRunError(client, new AgentRunRequest { AgentName = "root", MaxDepth = 0 },
            new AgentRunRequest { AgentName = "child", SystemPrompt = "x", UserPrompt = "nested" });
        Check.That(depth is not null && depth.Contains("subagent_depth_exceeded", StringComparison.Ordinal), "Rust did not enforce max_depth: " + depth);
        var allowed = NestedRunError(client, new AgentRunRequest { AgentName = "root", MaxDepth = 3 },
            new AgentRunRequest { AgentName = "child", SystemPrompt = "x", UserPrompt = "nested" });
        Check.That(allowed is not null && allowed.StartsWith("nested run succeeded", StringComparison.Ordinal), "a nested run within max_depth: " + allowed);
    }

    // ---- cancellation of host model and tool callbacks (rows 15/16) ----

    [Test]
    public static async Task TheHostModelProvidersTokenIsCancelledWithTheRun()
    {
        using var client = new IshClient();
        using var cancellation = new CancellationTokenSource();
        var started = new TaskCompletionSource();
        var observed = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        var run = client.RunAsync(new AgentRunRequest
        {
            SystemPrompt = "x", UserPrompt = "go",
            ModelCallbackAsync = async (_, token) =>
            {
                started.TrySetResult();
                try { await Task.Delay(Timeout.Infinite, token); }
                catch (OperationCanceledException) { observed.TrySetResult(true); throw; }
                return PortSupport.MockFinal("never");
            },
        }, cancellation.Token);
        await started.Task;
        cancellation.Cancel();
        Check.That(await Task.WhenAny(observed.Task, Task.Delay(TimeSpan.FromSeconds(30))) == observed.Task, "the model callback's token never fired");
        Check.That(await Task.WhenAny(run, Task.Delay(TimeSpan.FromSeconds(30))) == run, "the run did not end");
        await Check.ThrowsAsync<IshException>(async () => await run, "cancelled run");
    }

    [Test]
    public static async Task AnInFlightReadOnlyToolIsInterruptedWhenTheRunIsCancelled()
    {
        using var client = new IshClient();
        using var cancellation = new CancellationTokenSource();
        var started = new TaskCompletionSource();
        var interrupted = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        var run = client.RunAsync(new AgentRunRequest
        {
            SystemPrompt = "x", UserPrompt = "go",
            Tools = [Echo(async (_, token) =>
            {
                started.TrySetResult();
                try { await Task.Delay(Timeout.Infinite, token); }
                catch (OperationCanceledException) { interrupted.TrySetResult(true); throw; }
                return "never";
            }, readOnly: true)],
            ModelCallbackAsync = (_, _) => ValueTask.FromResult<object?>(PortSupport.MockToolCall("echo", new { text = "slow" })),
        }, cancellation.Token);
        await started.Task;
        cancellation.Cancel();
        Check.That(await Task.WhenAny(interrupted.Task, Task.Delay(TimeSpan.FromSeconds(30))) == interrupted.Task, "the tool's token never fired");
        Check.That(await Task.WhenAny(run, Task.Delay(TimeSpan.FromSeconds(30))) == run, "the run did not end");
        await Check.ThrowsAsync<IshException>(async () => await run, "cancelled run");
    }

    [Test]
    public static async Task ARunEndsWithoutWaitingForAReadOnlyToolThatIgnoresItsToken()
    {
        using var client = new IshClient();
        using var cancellation = new CancellationTokenSource();
        using var release = new ManualResetEventSlim();
        var started = new TaskCompletionSource();
        var run = client.RunAsync(new AgentRunRequest
        {
            SystemPrompt = "x", UserPrompt = "go",
            Tools = [Echo((_, _) =>
            {
                started.TrySetResult();
                release.Wait(TimeSpan.FromSeconds(60)); // ignores the token on purpose
                return ValueTask.FromResult<object?>("late");
            }, readOnly: true)],
            ModelCallbackAsync = (_, _) => ValueTask.FromResult<object?>(PortSupport.MockToolCall("echo", new { text = "slow" })),
        }, cancellation.Token);
        await started.Task;
        cancellation.Cancel();
        var ended = await Task.WhenAny(run, Task.Delay(TimeSpan.FromSeconds(20))) == run;
        release.Set();
        Check.That(ended, "Rust waited for the in-flight read-only tool");
        await Check.ThrowsAsync<IshException>(async () => await run, "cancelled run");
    }

    [Test]
    public static async Task AStreamClosedEarlyCancelsTheToolsToken()
    {
        using var client = new IshClient();
        var interrupted = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        var request = new AgentRunRequest
        {
            SystemPrompt = "x", UserPrompt = "go",
            Tools = [Echo(async (_, token) =>
            {
                try { await Task.Delay(Timeout.Infinite, token); }
                catch (OperationCanceledException) { interrupted.TrySetResult(true); throw; }
                return "never";
            }, readOnly: true)],
            ModelCallbackAsync = (_, _) => ValueTask.FromResult<object?>(PortSupport.MockToolCall("echo", new { text = "slow" })),
        };
        var enumeration = Task.Run(async () =>
        {
            await foreach (var item in client.StreamAsync(request))
                if (item.ToString().Contains("tool", StringComparison.OrdinalIgnoreCase)) break;
        });
        Check.That(await Task.WhenAny(enumeration, Task.Delay(TimeSpan.FromSeconds(30))) == enumeration, "the stream did not end");
        Check.That(await Task.WhenAny(interrupted.Task, Task.Delay(TimeSpan.FromSeconds(30))) == interrupted.Task, "the tool's token never fired");
    }

    // ---- MCP tools as agent tools, persistence.resolve ----

    [Test]
    public static void PersistenceResolveCreatesReusesAndRefuses()
    {
        using var client = new IshClient();
        var created = client.PersistenceResolve(new PersistenceResolveRequest());
        Check.That(created.Created && !string.IsNullOrEmpty(created.Handle), "a store was created: " + PortSupport.Raw(created));
        var again = client.PersistenceResolve(new PersistenceResolveRequest { Handle = created.Handle });
        Check.That(!again.Created && again.Handle == created.Handle, "an existing handle is returned as-is: " + PortSupport.Raw(again));
        using (var store = client.PersistenceResolveHandle(new PersistenceResolveRequest { Handle = created.Handle }))
            Check.Equal(created.Handle, store.Id, "the handle facade wraps the resolved handle");
        PortSupport.ExpectIshError(() => client.PersistenceResolve(new PersistenceResolveRequest { Path = "postgres://db/x" }), "not implemented",
            "a non-SQLite DSN");
        client.CloseHandle(created.Handle);
    }

    [Test]
    public static void McpTransportAgentToolsRunInRustWithoutAHostCallback()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        using var transport = client.McpTransportStartStdioHandle(new McpTransportStartStdioRequest { Command = PortProtocolTests.StdioPeer(dir.Path, 0) });
        var tools = AgentTool.FromDescriptors(transport.AgentTools().Tools);
        Check.That(tools.Count == 1 && tools[0].Name == "echo" && tools[0].Operation == "mcp.transport.call", "descriptors: " + PortSupport.Raw(tools));
        var table = new AgentToolTable(new AgentRunRequest { Tools = tools });
        Check.That(table.IsEmpty && table.RegisteredTools.Count == 0, "an MCP tool is not a host tool");
        var (result, modelRequests) = PortSupport.RunMockModel(client, new AgentRunRequest { SystemPrompt = "x", Tools = tools }, step => step == 0
            ? PortSupport.MockToolCall("echo", new { text = "hi" })
            : PortSupport.MockFinal("done"));
        Check.Equal("done", result.GetProperty("content").GetString(), "content");
        Check.That(modelRequests[1].ToString().Contains("shared transport works", StringComparison.Ordinal),
            "Rust called the MCP tool itself: " + modelRequests[1]);
        PortSupport.ExpectIshError(() => new McpTransportHandle(client, "mcp_transport_missing").AgentTools(), "Invalid MCP client handle", "an unknown MCP handle");
    }
}
