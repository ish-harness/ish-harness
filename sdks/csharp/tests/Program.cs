using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;

if (args.Length > 0 && args[0] == "--mcp-timeout-test-server")
{
    var delayMillis = args.Length > 1 ? int.Parse(args[1]) : 0;
    string? line;
    while ((line = Console.ReadLine()) is not null)
    {
        using var requestDocument = JsonDocument.Parse(line);
        if (!requestDocument.RootElement.TryGetProperty("id", out var id)) continue;
        if (delayMillis > 0) await Task.Delay(delayMillis);
        var method = requestDocument.RootElement.GetProperty("method").GetString();
        object result = method switch
        {
            "server/discover" => new { supportedVersions = new[] { "2026-07-28" } },
            "tools/list" => new { tools = new[] { new { name = "echo", description = "Echo input" } } },
            "tools/call" => new { content = new[] { new { type = "text", text = "shared transport works" } } },
            _ => new { },
        };
        Console.WriteLine(JsonSerializer.Serialize(new { jsonrpc = "2.0", id, result }));
        Console.Out.Flush();
    }
    return;
}

static void Check(bool condition, string message)
{
    if (!condition) throw new InvalidOperationException(message);
}

var conditionJson = JsonSerializer.Serialize(WorkflowCondition.All(
    WorkflowCondition.Gte("score", 1), WorkflowCondition.Not(WorkflowCondition.Exists("error"))));
Check(conditionJson == "{\"all\":[{\"op\":\"gte\",\"path\":\"score\",\"value\":1},{\"not\":{\"op\":\"exists\",\"path\":\"error\"}}]}",
    "C# workflow condition helpers emitted an unexpected wire shape.");

var library = Environment.GetEnvironmentVariable("ISH_NATIVE_LIBRARY")
    ?? Environment.GetEnvironmentVariable("ISH_CORE_LIBRARY")
    ?? Path.GetFullPath(Path.Combine(
        "target",
        "release",
        OperatingSystem.IsWindows() ? "ish_core.dll"
            : OperatingSystem.IsMacOS() ? "libish_core.dylib"
            : "libish_core.so"));
using var client = new IshClient(library);
var asyncJobFormatRequest = AsyncDelegationFleet.FormatRequest("describe", new() { ["job_id"] = "test" });
Check(!asyncJobFormatRequest.ContainsKey("now") && (string)asyncJobFormatRequest["action"]! == "describe",
    "C# async job formatter should let Rust supply the current time.");
var omittedSandboxTimeoutJson = JsonSerializer.Serialize(
    new { timeout_ms = Sandbox.TimeoutMilliseconds(null) }, IshClient.JsonDefaults.Options);
using (var omittedSandboxTimeout = JsonDocument.Parse(omittedSandboxTimeoutJson))
    Check(!omittedSandboxTimeout.RootElement.TryGetProperty("timeout_ms", out _),
        "C# no-timeout sandbox request should omit timeout_ms for Rust to default.");
Check(Sandbox.TimeoutMilliseconds(TimeSpan.FromMilliseconds(1250)) == 1250,
    "C# sandbox request did not preserve an explicit timeout.");
var negativeAgentOptions = new AgentRunRequest
{
    Model = new AgentModel { Provider = "unsupported-provider", Name = "test", Timeout = -1 },
    UserPrompt = "negative options",
    VirtualizeThreshold = -1,
    ContextOffload = new ContextOffloadOptions { MaxBytes = -1, OffloadDirectory = "artifacts", PreviewChars = -1 },
    TombstoneThreshold = -1,
    ContextCompaction = JsonSerializer.SerializeToElement(true),
    CompactionTurnThreshold = -1,
    ArtifactBarrier = JsonSerializer.SerializeToElement(true),
    ExpectedArtifacts = ["required.txt"],
    MaxArtifactRetries = -1,
};
try
{
    _ = client.Run(negativeAgentOptions);
    throw new InvalidOperationException("Unsupported model provider unexpectedly ran.");
}
catch (IshException error)
{
    Check(error.Message == "Unsupported model provider 'unsupported-provider'",
        $"C# negative options did not reach Rust normalization: {error.Message}");
}
using (var context = new ContextStore(client))
{
    var originalRevision = context.SetWithRevision("portable", "original", 0);
    Action hostValue = () => { };
    try
    {
        _ = context.SetWithRevision("portable", hostValue, 0);
        throw new InvalidOperationException("A nonportable value bypassed Rust's context revision check.");
    }
    catch (NotSupportedException) { }
    Check(context.Get("portable")?.GetProperty("value").GetString() == "original"
        && context.SetWithRevision("portable", "updated", originalRevision) == originalRevision + 1,
        "A rejected context replacement changed the original Rust entry.");

    context.Set("host", hostValue);
    try
    {
        _ = context.SetWithRevision("host", "stale", 1);
        throw new InvalidOperationException("A stale revision replaced a host context value.");
    }
    catch (IshException) { }
    Check(ReferenceEquals(context.GetHostValue("host"), hostValue),
        "A rejected Rust context write removed the host value.");
    context.Set("host", "portable");
    Check(context.GetHostValue("host") is JsonElement value && value.GetString() == "portable",
        "A successful Rust context write did not replace the host value.");
}
var mcpProtocol = new McpProtocol(client);
var initializeId = JsonSerializer.SerializeToElement(7);
var initializeParams = JsonSerializer.SerializeToElement(new { });
var nativeInitialize = client.Call("mcp.client.request", new { id = initializeId, method = "initialize", @params = initializeParams });
var sdkInitialize = mcpProtocol.ClientRequest(initializeId, "initialize", initializeParams);
Check(JsonElement.DeepEquals(nativeInitialize, sdkInitialize),
    "C# did not use Rust's omitted MCP initialization metadata.");
var explicitInitialize = mcpProtocol.ClientRequest(initializeId, "initialize", initializeParams,
    protocolVersion: "2025-11-25", clientName: "sdk-test", clientVersion: "1.2.3").GetProperty("params");
Check(explicitInitialize.GetProperty("protocolVersion").GetString() == "2025-11-25"
    && explicitInitialize.GetProperty("clientInfo").GetProperty("name").GetString() == "sdk-test"
    && explicitInitialize.GetProperty("clientInfo").GetProperty("version").GetString() == "1.2.3",
    "C# did not send explicit MCP initialization metadata.");

var observedPayloadLengths = new List<int>();
using (var policy = new DataPlanePolicy(client, policyEngine: request =>
{
    observedPayloadLengths.Add(request.GetProperty("payload_length").GetInt32());
    return true;
}))
{
    Check(policy.Check("agent", "vault", "export", "é🙂")
        && policy.Check("agent", "vault", "export", "")
        && policy.Check("agent", "vault", "export"),
        "C# policy callback did not authorize all payload cases.");
    Check(observedPayloadLengths.SequenceEqual(new[] { 6, 0, 0 }),
        "C# policy callback received incorrect payload byte lengths.");
}
using (var policy = new DataPlanePolicy(client, policyEngine: _ => throw new InvalidOperationException()))
{
    Check(!policy.Check("agent", "vault", "export", "é🙂"),
        "C# custom policy check did not fail closed on callback error.");
}
using (var cycles = new CycleDetector(client))
using (var fasterCycles = new CycleDetector(client, maxRepeatedCalls: 2))
{
    var rustHandle = client.Call("cycle_detector.create").GetProperty("handle").GetString();
    try
    {
        for (var i = 0; i < 4; i++)
        {
            var rustDefault = client.Call("cycle_detector.before_tool",
                new { handle = rustHandle, tool_name = "lookup", payload = "same" });
            var actual = cycles.BeforeTool("lookup", "same");
            Check(actual.GetProperty("cycle").GetBoolean() == rustDefault.GetProperty("cycle").GetBoolean()
                && actual.GetProperty("message").GetString() == rustDefault.GetProperty("message").GetString(),
                "C# cycle detector defaults differed from the omitted Rust options.");
            if (i < 2)
            {
                var faster = fasterCycles.BeforeTool("lookup", "same", "warn");
                Check(faster.GetProperty("cycle").GetBoolean() == (i == 1),
                    "C# cycle detector did not apply the explicit repeat threshold.");
                Check(faster.GetProperty("message").GetString()!.StartsWith("Warning:", StringComparison.Ordinal),
                    "C# cycle detector did not apply the explicit warning action.");
            }
        }
    }
    finally { client.Call("handle.close", new { handle = rustHandle }); }
}
var testHost = Environment.ProcessPath ?? throw new InvalidOperationException("Could not locate the .NET host executable.");
var testAssembly = System.Reflection.Assembly.GetExecutingAssembly().Location;
var timeoutTestCommand = Path.GetFileNameWithoutExtension(testHost).Equals("dotnet", StringComparison.OrdinalIgnoreCase)
    ? new[] { testHost, testAssembly, "--mcp-timeout-test-server", "100" }
    : new[] { testHost, "--mcp-timeout-test-server", "100" };
using (var defaultTimeout = McpTransportClient.Stdio(client, timeoutTestCommand))
{
    Check(defaultTimeout.ListTools().Single().GetProperty("name").GetString() == "echo",
        "C# MCP transport did not use Rust's omitted 30-second default.");
}
try
{
    using var explicitTimeout = McpTransportClient.Stdio(client, timeoutTestCommand, timeoutSeconds: 0.01);
    _ = explicitTimeout.ListTools();
    throw new InvalidOperationException("C# MCP transport ignored the explicit Rust timeout override.");
}
catch (IshException error)
{
    // The delayed peer exceeds the explicit timeout after Rust applies it.
    Check(error.Message.Contains("timed out", StringComparison.OrdinalIgnoreCase),
        $"C# explicit MCP timeout failed for an unexpected reason: {error.Message}");
}
try
{
    using var invalidEventBus = new EventBus(client, diagnosticCapacity: 0);
    throw new InvalidOperationException("invalid diagnostic capacity was accepted");
}
catch (IshException error)
{
    Check(error.Message.Contains("diagnostic_capacity must be at least 1", StringComparison.Ordinal),
        $"C# did not surface Rust's diagnostic capacity validation: {error.Message}");
}
using (var eventBus = new EventBus(client, diagnosticCapacity: 2))
{
    var callbackCount = 0;
    Func<EventBusEvent, ValueTask> sharedHandler = _ =>
    {
        callbackCount++;
        return ValueTask.CompletedTask;
    };
    using var firstRegistration = eventBus.Subscribe("callbacks.*", sharedHandler);
    using var secondRegistration = eventBus.Subscribe("callbacks.ok", sharedHandler);
    eventBus.Publish("callbacks.ok", JsonSerializer.SerializeToElement(new { value = 1 }));
    Check(callbackCount == 1, "Rust callback plan did not deduplicate registrations by callback identity.");

    firstRegistration.Dispose();
    eventBus.Publish("callbacks.ok", JsonSerializer.SerializeToElement(new { value = 2 }));
    Check(callbackCount == 2, "Remaining Rust callback registration was not dispatched.");

    using var failureRegistration = eventBus.Subscribe("callbacks.fail", _ =>
        ValueTask.FromException(new InvalidOperationException("expected callback failure")));
    eventBus.Publish("callbacks.fail", JsonSerializer.SerializeToElement(new { value = 3 }));
    var failure = eventBus.DeliveryFailures.SingleOrDefault();
    Check(failure is not null && failure.Topic == "callbacks.fail" && failure.ErrorType == "CallbackError",
        "Rust callback failure operation did not create the canonical diagnostic.");
}
await using (var fleet = new AsyncDelegationFleet(client))
{
    var blankNameRejected = false;
    try { fleet.RegisterSubagent(" ", (_, _) => Task.FromResult("unused")); }
    catch (IshException error) when (error.Message.Contains("subagent name must not be blank", StringComparison.Ordinal))
    {
        blankNameRejected = true;
    }
    Check(blankNameRejected, "Async delegation name validation did not come from Rust.");
    fleet.RegisterSubagent("callback-result", (prompt, _) => Task.FromResult($"done:{prompt}"));
    var launched = fleet.Launch("callback-result", "centralized transition");
    var marker = "job_id: '";
    var start = launched.IndexOf(marker, StringComparison.Ordinal);
    Check(start >= 0, $"Async delegation launch response omitted job id: {launched}");
    start += marker.Length;
    var end = launched.IndexOf('\'', start);
    var jobId = launched[start..end];
    JsonElement? job = null;
    for (var attempt = 0; attempt < 100; attempt++)
    {
        job = fleet.Get(jobId);
        if (job?.GetProperty("status").GetString() != "running") break;
        await Task.Delay(5);
    }
    Check(job?.GetProperty("status").GetString() == "completed"
        && job?.GetProperty("result").GetString() == "done:centralized transition",
        "Rust callback-result transition did not persist the completed job.");
    Check(fleet.Cancel(jobId).Contains("already finished (status: completed)", StringComparison.Ordinal),
        "Cancellation after completion did not use Rust's current terminal status.");
}
var binaryMcp = new McpServer(client,
    resources: [new McpServerResource("file://binary", "binary",
        (_, _) => ValueTask.FromResult<object?>(new byte[] { 0, 127, 255, 10 }),
        MimeType: "application/octet-stream")]);
using (var binaryRequest = JsonDocument.Parse("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"resources/read\",\"params\":{\"uri\":\"file://binary\"}}"))
{
    var response = await binaryMcp.HandleRequestAsync(binaryRequest.RootElement)
        ?? throw new InvalidOperationException("MCP binary resource returned no response.");
    Check(response.GetProperty("result").GetProperty("contents")[0].GetProperty("blob").GetString() == "AH//Cg==",
        "Rust did not encode MCP resource bytes.");
}
var workflowAdapter = new MemoryWorkflowAdapter();
using (var adapterStore = PersistenceStore.FromWorkflowAdapter(client, workflowAdapter))
using (var adapterWorkflow = new DurableWorkflow(client, "csharp-adapter", adapterStore))
using (var adapterInput = JsonDocument.Parse("{\"value\":1}"))
{
    var executions = 0;
    Task<JsonElement> Execute(JsonElement _, CancellationToken __)
    {
        executions++;
        using var output = JsonDocument.Parse("{\"answer\":42}");
        return Task.FromResult(output.RootElement.Clone());
    }
    var options = new HostDurableStepOptions(StepKey: "fixed");
    var first = await adapterWorkflow.RunHostStepAsync("work", adapterInput.RootElement, Execute, options);
    var replay = await adapterWorkflow.RunHostStepAsync("work", adapterInput.RootElement, Execute, options);
    Check(executions == 1 && first.GetProperty("answer").GetInt32() == 42
        && replay.GetProperty("answer").GetInt32() == 42,
        "C# workflow adapter did not replay the Rust-planned result.");
}
using (var workflow = new DurableWorkflow(client, "csharp-callback-runner"))
using (var callbackInput = JsonDocument.Parse("{\"value\":2}"))
{
    var defaultRuns = 0;
    for (var expectedRun = 1; expectedRun <= 2; expectedRun++)
    {
        var output = await workflow.RunHostStepAsync("defaults", callbackInput.RootElement,
            (_, _) => Task.FromResult(JsonSerializer.SerializeToElement(++defaultRuns)));
        Check(output.GetInt32() == expectedRun,
            "C# host steps with omitted options did not execute at consecutive positions.");
    }

    var attempts = 0;
    async Task<JsonElement> RetryOnce(JsonElement _, CancellationToken token)
    {
        token.ThrowIfCancellationRequested();
        attempts++;
        if (attempts == 1) throw new InvalidOperationException("retry me");
        using var output = JsonDocument.Parse("{\"answer\":84}");
        return output.RootElement.Clone();
    }

    var options = new HostDurableStepOptions(StepKey: "retry-once", Retries: 1,
        BackoffSeconds: 0, BackoffFactor: 1);
    var retried = await workflow.RunHostStepAsync("retry", callbackInput.RootElement, RetryOnce, options);
    var replay = await workflow.RunHostStepAsync("retry", callbackInput.RootElement, RetryOnce, options);
    Check(attempts == 2 && retried.GetProperty("answer").GetInt32() == 84
        && replay.GetProperty("answer").GetInt32() == 84,
        "C# Rust callback runner did not retry once and replay without another callback.");

    var approvalOptions = new HostDurableStepOptions(StepKey: "approval", RequiresApproval: true);
    WorkflowStepApprovalRequiredException? approval = null;
    try
    {
        _ = await workflow.RunHostStepAsync("approval", callbackInput.RootElement,
            RetryOnce, approvalOptions);
    }
    catch (WorkflowStepApprovalRequiredException error) { approval = error; }
    Check(approval is not null && !string.IsNullOrWhiteSpace(approval.SnapshotId),
        "C# Rust callback runner did not surface an approval-required step.");
    workflow.Approve(approval!.SnapshotId);
    var approved = await workflow.RunHostStepAsync("approval", callbackInput.RootElement,
        RetryOnce, approvalOptions);
    Check(approved.GetProperty("answer").GetInt32() == 84,
        "C# Rust callback runner did not execute after approval.");
}
using (var positionsStore = new PersistenceStore(client, mode: "Memory"))
{
    var input = JsonSerializer.SerializeToElement(new { text = "same input" });
    var calls = 0;
    Task<JsonElement> Execute(JsonElement _, CancellationToken __)
        => Task.FromResult(JsonSerializer.SerializeToElement(Interlocked.Increment(ref calls)));
    for (var run = 0; run < 2; run++)
    {
        using var positionsWorkflow = new DurableWorkflow(client, "implicit-positions", positionsStore);
        positionsWorkflow.RunStep("hash", "crypto.sha256", input);
        await positionsWorkflow.RunHostStepAsync("hash", input, Execute, new HostDurableStepOptions(Position: 8));
        await positionsWorkflow.RunHostStepAsync("hash", input, Execute);
        var keys = positionsWorkflow.Steps()
            .Select(step => step.GetProperty("step_key").GetString())
            .ToHashSet(StringComparer.Ordinal);
        var expectedKeys = new[] { 0, 1, 8 }
            .Select(position => positionsWorkflow.StepKey("hash", position, input))
            .ToHashSet(StringComparer.Ordinal);
        Check(keys.Count == expectedKeys.Count && keys.SetEquals(expectedKeys),
            "C# operation and host steps did not share consecutive implicit positions.");
    }
    Check(calls == 2, "C# workflow did not replay host steps from a fresh wrapper over the same store.");
    using var concurrent = new DurableWorkflow(client, "concurrent-positions", positionsStore);
    await Task.WhenAll(Enumerable.Range(0, 4)
        .Select(_ => Task.Run(() => concurrent.RunHostStepAsync("hash", input, Execute))));
    Check(calls == 6 && concurrent.Steps().Select(step => step.GetProperty("step_key").GetString()).Order()
        .SequenceEqual(Enumerable.Range(0, 4).Select(position => concurrent.StepKey("hash", position, input))),
        "C# concurrent same-name steps did not get unique positions.");
}
var durableStateDb = Path.Combine(Path.GetTempPath(), $"ish-csharp-context-memory-{Guid.NewGuid():N}.db");
try
{
    using var durableStatePersistence = new PersistenceStore(client, durableStateDb);
    try
    {
        using var invalidContext = new ContextStore(client, durableStatePersistence, " \t ");
        throw new InvalidOperationException("Rust accepted a blank durable context namespace.");
    }
    catch (IshException error)
    {
        Check(error.Message == "persistence_handle and namespace must not be empty",
            $"C# durable context did not surface Rust namespace validation: {error.Message}");
    }
    try
    {
        using var invalidMemory = new MemoryStore(client, durableStatePersistence, " \t ");
        throw new InvalidOperationException("Rust accepted a blank durable memory namespace.");
    }
    catch (IshException error)
    {
        Check(error.Message == "persistence_handle and namespace must not be empty",
            $"C# durable memory did not surface Rust namespace validation: {error.Message}");
    }
    using (var durableContext = new ContextStore(client, durableStatePersistence, "customer-42"))
        durableContext.Set("profile", new { name = "Ada" });
    using (var reopenedContext = new ContextStore(client, durableStatePersistence, "customer-42"))
        Check(reopenedContext.Get("profile")?.GetProperty("value").GetProperty("name").GetString() == "Ada",
            "C# durable ContextStore did not restore its value after reopening.");
    using (var isolatedContext = new ContextStore(client, durableStatePersistence, "customer-43"))
        Check(!isolatedContext.Has("profile"), "C# durable ContextStore leaked values across namespaces.");

    using (var durableMemory = new MemoryStore(client, durableStatePersistence, "customer-42", "user"))
        durableMemory.Store("preference", "prefers concise answers");
    using (var reopenedMemory = new MemoryStore(client, durableStatePersistence, "customer-42", "user"))
    {
        Check(reopenedMemory.Get("preference") == "prefers concise answers",
            "C# durable MemoryStore did not restore its value after reopening.");
        Check(reopenedMemory.Search("concise").Entries.Count == 1,
            "C# durable MemoryStore did not restore searchable entries.");
    }
    using (var isolatedMemory = new MemoryStore(client, durableStatePersistence, "customer-43", "user"))
        Check(isolatedMemory.Get("preference") is null,
            "C# durable MemoryStore leaked values across namespaces.");
}
finally
{
    foreach (var suffix in new[] { "", "-wal", "-shm" })
        if (File.Exists(durableStateDb + suffix)) File.Delete(durableStateDb + suffix);
}
var csharpConnector = new MemoryStorageConnector();
using (var connectorStore = PersistenceStore.FromConnector(client, csharpConnector, "Memory", 32, "Reject"))
{
    connectorStore.StartTrace("csharp-connector-trace", "agent", "hello", 1);
    Check(connectorStore.ListTraces().GetArrayLength() == 1, "Connector-backed persistence did not round-trip a trace.");

    var sideEffects = new TransactionalSideEffectSupport(client, connectorStore.Handle);
    var sideEffectCalls = 0;
    var sideEffectRequest = new TransactionalSideEffectRequest(
        "csharp-transactional-replay", "step-1", "csharp-key-1", "charge",
        new JsonObject { ["amount"] = 3 }, SideEffectCapabilityTier.StableIdempotency);
    var sideEffectResult = await sideEffects.ExecuteAsync(sideEffectRequest,
        (_, _, _, _) =>
        {
            sideEffectCalls++;
            return Task.FromResult<JsonNode?>(new JsonObject { ["receipt"] = "settled" });
        });
    var sideEffectReplay = await sideEffects.ExecuteAsync(sideEffectRequest,
        (_, _, _, _) => throw new InvalidOperationException("Completed side effect was executed twice."));
    Check(sideEffectCalls == 1 && sideEffectResult?["receipt"]?.GetValue<string>() == "settled" &&
        sideEffectReplay?["receipt"]?.GetValue<string>() == "settled",
        "C# transactional side-effect callback did not use Rust-owned completion and replay.");

    var approvalResume = new ApprovalResumeSupport(client, connectorStore.Handle);
    void SaveApproval(string snapshotId, string traceId) => client.Call("persistence.snapshot.save", new
    {
        handle = connectorStore.Handle,
        snapshot_id = snapshotId,
        payload = new
        {
            snapshot_id = snapshotId,
            trace_id = traceId,
            status = "pending_approval",
            step_index = 0,
            history_json = "[{\"role\":\"assistant\",\"content\":\"resume\"}]",
            pending_actions_json = "[{\"id\":\"call-approval\",\"name\":\"write\",\"arguments\":{}}]",
        }
    });
    SaveApproval("csharp-approval-resume", "tr-csharp-approval-resume");
    var resumed = approvalResume.Resume("csharp-approval-resume", context =>
    {
        var toolMessage = context.History[^1]!.AsObject();
        Check(toolMessage["role"]?.GetValue<string>() == "tool" &&
            toolMessage["name"]?.GetValue<string>() == "write" &&
            toolMessage["tool_call_id"]?.GetValue<string>() == "call-approval" &&
            toolMessage["content"]?.GetValue<string>() == "written",
            "C# approval resume did not use Rust-planned action history.");
        return "continued";
    }, _ => "written", verifyEnvironment: false);
    Check(resumed == "continued" && client.Call("persistence.snapshot.get_resume_claim", new
    {
        handle = connectorStore.Handle, snapshot_id = "csharp-approval-resume"
    }).GetProperty("claim").GetProperty("status").GetString() == "completed",
        "C# approval resume did not settle successful continuation through Rust.");

    SaveApproval("csharp-approval-resume-failed", "tr-csharp-approval-resume-failed");
    try
    {
        approvalResume.Resume("csharp-approval-resume-failed", _ => "unreachable",
            _ => throw new InvalidOperationException("action failed"), verifyEnvironment: false);
        throw new InvalidOperationException("Failed C# approval action unexpectedly completed.");
    }
    catch (InvalidOperationException error) when (error.Message == "action failed") { }
    Check(client.Call("persistence.snapshot.get_resume_claim", new
    {
        handle = connectorStore.Handle, snapshot_id = "csharp-approval-resume-failed"
    }).GetProperty("claim").GetProperty("status").GetString() == "uncertain",
        "C# failed approval resume did not settle as uncertain in Rust.");

    SaveApproval("csharp-approval-resume-reapproval", "tr-csharp-approval-resume-reapproval");
    var nextApprovalAction = new JsonObject
    {
        ["id"] = "call-next-approval",
        ["name"] = "write",
        ["arguments"] = new JsonObject { ["path"] = "next.txt" },
    };
    var reapproval = new ApprovalRequiredException("confirm next write", nextApprovalAction,
        "csharp-approval-resume-next", new JsonArray { new JsonObject { ["role"] = "user", ["content"] = "continue" } });
    try
    {
        approvalResume.Resume<string>("csharp-approval-resume-reapproval", _ => throw reapproval,
            _ => "written", verifyEnvironment: false);
        throw new InvalidOperationException("C# follow-on approval was not propagated.");
    }
    catch (ApprovalRequiredException error) when (ReferenceEquals(error, reapproval)) { }
    Check(client.Call("persistence.snapshot.get_resume_claim", new
    {
        handle = connectorStore.Handle, snapshot_id = "csharp-approval-resume-reapproval"
    }).GetProperty("claim").GetProperty("status").GetString() == "completed" &&
        client.Call("persistence.snapshot.get", new
        {
            handle = connectorStore.Handle, snapshot_id = "csharp-approval-resume-next"
        }).GetProperty("payload").GetProperty("status").GetString() == "pending_approval",
        "C# follow-on approval did not settle and persist through Rust.");

    _ = connectorStore.ListTraces(ulong.MaxValue);
    Check(csharpConnector.LastQueryLimit == 10000,
        "C# should pass the exact wide value to Rust, which applies its trace query cap.");
    using var emptyQueryFilters = JsonDocument.Parse("{}");
    _ = csharpConnector.QueryWide("traces", emptyQueryFilters.RootElement, null, false, ulong.MaxValue);
    Check(csharpConnector.LastQueryLimit == ulong.MaxValue,
        "C# wide connector adapter did not preserve the full u64 query limit.");
    using var graphState = JsonDocument.Parse("{\"value\":42}");
    var graph = new DurableWorkflow(client, "csharp-graph-test", connectorStore).Entry("start")
        .AddNode("start", "echo")
        .AddEdge("start", "END");
    Check(graph.Validate().GetProperty("valid").GetBoolean(),
        "Rust did not validate a well-formed workflow graph.");

    var graphResult = graph.Run(graphState.RootElement, (name, input) =>
    {
        Check(name == "echo", "Workflow graph dispatched the wrong handler.");
        return new { value = input.GetProperty("value").GetInt32() };
    });
    Check(graphResult.GetProperty("state").GetProperty("value").GetInt32() == 42,
        "C# DurableWorkflow did not execute through the Rust graph runner.");
    using var invalidMapOptions = JsonDocument.Parse("""{"max_visits":0}""");
    var invalidMap = new DurableWorkflow(client, "csharp-invalid-map-options", connectorStore).Entry("map")
        .AddMapStep("map", "map_item", "items", "mapped", 1, invalidMapOptions.RootElement);
    try
    {
        _ = invalidMap.Validate();
        throw new InvalidOperationException("C# AddMapStep discarded max_visits instead of passing options to Rust.");
    }
    catch (IshException error)
    {
        Check(error.Message.Contains("max_visits", StringComparison.Ordinal),
            "C# AddMapStep did not pass map options to Rust validation.");
    }

    var callbackGraph = new DurableWorkflow(client, "csharp-per-step-callbacks", connectorStore).Entry("start")
        .AddStep("start", _ => new { items = new[] { "a", "b" } })
        .AddMapStep("map", input => input.GetProperty("item").GetString(), "items", "mapped", 2)
        .AddEdge("start", "map").AddEdge("map", "END");
    using var callbackInput = JsonDocument.Parse("{}");
    var callbackResult = callbackGraph.Run(callbackInput.RootElement);
    Check(callbackResult.GetProperty("state").GetProperty("mapped").GetArrayLength() == 2,
        "C# per-step addStep/addMapStep callbacks did not execute.");
    var joinGraph = new DurableWorkflow(client, "csharp-per-step-join", connectorStore).Entry("start")
        .AddStep("start", _ => new { value = 1 })
        .AddStep("left", _ => new { left = true })
        .AddStep("right", _ => new { right = true })
        .AddJoinStep("join", _ => new { joined = true })
        .AddParallel("start", "left", "right")
        .AddEdge("left", "join").AddEdge("right", "join").AddEdge("join", "END");
    var joinResult = joinGraph.Run(callbackInput.RootElement);
    Check(joinResult.GetProperty("state").GetProperty("joined").GetBoolean(),
        "C# per-step AddJoinStep callback did not execute.");

    using var branches = JsonDocument.Parse("""[{"when":{"all":[{"op":"lt","path":"score","value":0.8},{"op":"gte","path":"score","value":0}]},"to":"draft"}]""");
    var calls = new System.Collections.Concurrent.ConcurrentBag<string>();
    var activeMap = 0;
    var maxActiveMap = 0;
    var fanoutGraph = new DurableWorkflow(client, "csharp-graph-fanout-loop", connectorStore).Entry("start")
        .AddNode("start", "noop")
        .AddMapNode("map", "map_item", "items", "mapped", 2)
        .AddNode("fork", "noop")
        .AddNode("branch_a", "branch_a")
        .AddNode("branch_b", "branch_b")
        .AddJoinNode("join", "noop")
        .AddNode("draft", "draft")
        .AddNode("verify", "noop")
        .AddEdge("start", "map").AddEdge("map", "fork")
        .AddParallelEdges("fork", "branch_a", "branch_b")
        .AddEdge("branch_a", "join").AddEdge("branch_b", "join").AddEdge("join", "draft")
        .AddEdge("draft", "verify").AddConditionalEdges("verify", branches.RootElement, "END")
        .SetReducer("ordered", "append").SetReducer("sum", "sum").MaxSteps(24);
    using var graphInput = JsonDocument.Parse("""{"items":["first","second","third"],"score":0}""");
    var graphOutput = fanoutGraph.Run(graphInput.RootElement, (name, input) =>
    {
        calls.Add(name);
        if (name == "map_item")
        {
            var active = Interlocked.Increment(ref activeMap);
            int observed;
            while (active > (observed = Volatile.Read(ref maxActiveMap)) &&
                   Interlocked.CompareExchange(ref maxActiveMap, active, observed) != observed) { }
            try
            {
                Thread.Sleep(input.GetProperty("index").GetInt32() == 0 ? 4 : 2);
                return input.GetProperty("item").Clone();
            }
            finally { Interlocked.Decrement(ref activeMap); }
        }
        if (name == "branch_a") { Thread.Sleep(2); return new { ordered = new[] { "a" }, sum = 1 }; }
        if (name == "branch_b") return new { ordered = new[] { "b" }, sum = 2 };
        if (name == "draft")
        {
            var nextScore = input.GetProperty("score").GetDouble() + 0.4;
            return new { score = nextScore };
        }
        return new { };
    });
    var state = graphOutput.GetProperty("state");
    Check(state.GetProperty("mapped")[0].GetString() == "first" && state.GetProperty("mapped")[1].GetString() == "second" &&
          state.GetProperty("mapped")[2].GetString() == "third",
        "C# map fan-out did not preserve item order.");
    Check(state.GetProperty("ordered")[0].GetString() == "a" && state.GetProperty("ordered")[1].GetString() == "b",
        "C# parallel branch reducer did not preserve declaration order.");
    Check(state.GetProperty("sum").GetDouble() == 3 && Math.Abs(state.GetProperty("score").GetDouble() - 0.8) < 1e-9,
        "C# graph reducers or conditional loop returned incorrect state.");
    Check(calls.Count(name => name == "map_item") == 3 && maxActiveMap is >= 1 and <= 2 && calls.Count(name => name == "branch_a") == 1 &&
          calls.Count(name => name == "branch_b") == 1 && calls.Count(name => name == "draft") == 2,
        "C# graph dispatched an unexpected callback count.");
}
using var sourceDataDocument = JsonDocument.Parse("{\"seed\":\"shared\"}");

var request = new AgentRunRequest
{
    PassByReference = true,
    SystemPrompt = "Base instructions",
    InitialSourceData = sourceDataDocument.RootElement.Clone(),
    Tools = [new AgentTool
    {
        Name = "blackboard",
        Description = "User collision should be replaced by the shared context tool.",
        Parameters = JsonDocument.Parse("{\"type\":\"object\"}").RootElement.Clone(),
        Execute = (_, _) => ValueTask.FromResult<object?>("user collision"),
    }]
};
var prepared = client.PrepareAgentRequest(request);
Check(prepared.SystemPrompt == "Base instructions",
    "An empty implicit context block changed the caller's exact system prompt.");
Check(prepared.Tools!.Single(tool => tool.Name == "blackboard").Operation == "context.blackboard.action",
    "Rust request planning did not give the shared context tool precedence over a colliding user tool.");
var names = prepared.Tools!.Select(tool => tool.Name).OrderBy(name => name, StringComparer.Ordinal).ToArray();
var expected = new[]
{
    "blackboard", "grep_context", "list_context", "read_context", "read_context_slice", "write_context"
}.OrderBy(name => name, StringComparer.Ordinal).ToArray();
Check(names.SequenceEqual(expected), $"Implicit Context tool names mismatch: {string.Join(",", names)}");

try
{
    client.PrepareAgentRequest(new AgentRunRequest
    {
        Tools =
        [
            new AgentTool { Name = "duplicate", Parameters = JsonDocument.Parse("{\"type\":\"object\"}").RootElement.Clone() },
            new AgentTool { Name = "duplicate", Parameters = JsonDocument.Parse("{\"type\":\"object\"}").RootElement.Clone() },
        ],
    });
    throw new InvalidOperationException("C# accepted duplicate tools without Rust planner validation.");
}
catch (IshException exception) when (exception.Message == "Duplicate tool name: duplicate")
{
}

var implicitContext = prepared.Context ?? throw new InvalidOperationException("Implicit Context was not retained on the prepared request.");
implicitContext.Set("cross-run", "retained");
var secondPrepared = client.PrepareAgentRequest(request);
Check(ReferenceEquals(implicitContext, secondPrepared.Context), "Repeated preparation replaced the implicit ContextStore.");
var expectedRefreshedPrompt = PromptAssembler.Assemble(
    client, "Base instructions", contextBlock: implicitContext.Prompt());
Check(secondPrepared.SystemPrompt == expectedRefreshedPrompt &&
      secondPrepared.SystemPrompt!.Contains("cross-run", StringComparison.Ordinal),
    "The system prompt did not refresh from the updated Rust-backed implicit ContextStore.");
var projectionPrepared = client.PrepareAgentRequest(request with
{
    SystemPrompt = "Projected instructions",
    ContextKeys = ["cross-run"]
});
Check(projectionPrepared.SystemPrompt!.Contains("### Shared Context: `cross-run`\nretained", StringComparison.Ordinal) &&
      !projectionPrepared.SystemPrompt.Contains("Shared Context Active", StringComparison.Ordinal),
    "ContextKeys were not projected without the full context block.");
var persisted = implicitContext.Get("cross-run");
Check(persisted is not null && persisted.Value.GetProperty("value").GetString() == "retained",
    "The Rust-backed implicit ContextStore did not retain a value across request reuse.");

var noContextRequest = new AgentRunRequest { PassByReference = false };
Check(client.PrepareAgentRequest(noContextRequest).Context is null,
    "PassByReference=false unexpectedly created an implicit ContextStore.");

var otelConfig = client.Call("otel.resolve_exporter", new
{
    preset = "langfuse",
    langfuse_host = "https://traces.example///",
    api_key = "public",
    secret_key = "secret",
    headers = new Dictionary<string, string> { ["x-custom"] = "kept" }
});
Check(otelConfig.GetProperty("endpoint").GetString() ==
      "https://traces.example/api/public/otel/v1/traces",
    "Rust did not normalize the Langfuse endpoint consistently.");
Check(otelConfig.GetProperty("headers").GetProperty("Authorization").GetString() ==
      "Basic cHVibGljOnNlY3JldA==" &&
      otelConfig.GetProperty("headers").GetProperty("x-custom").GetString() == "kept",
    "Rust did not preserve custom headers and resolve Langfuse credentials consistently.");
var otel = new OTelGenAIInterceptor(
    client,
    new OTelInterceptorOptions(ExportToMemory: true),
    preset: "langfuse",
    apiKey: "public",
    secretKey: "secret");
using var otelRequest = JsonDocument.Parse("{\"event\":\"after_model\",\"context\":{\"trace_id\":\"0123456789abcdef0123456789abcdef\",\"span_id\":\"0123456789abcdef\",\"entity_type\":\"model\",\"entity_name\":\"model-x\"}}");
otel.OnLifecycle(otelRequest.RootElement);
Check(otel.ExportedSpans.Count == 1,
    "The C# telemetry adapter did not build and retain a Rust-backed GenAI span.");

var modelRequests = new List<JsonElement>();
var modelToolCalls = 0;
using var toolSchemaDocument = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"key\":{\"type\":\"string\"}},\"required\":[\"key\"]}");
using var outputSchemaDocument = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"answer\":{\"type\":\"string\"}},\"required\":[\"answer\"]}");
using var hostModelRequest = new AgentRunRequest
{
    Model = new AgentModel { Name = "host-fixture", Temperature = 0.25 },
    SystemPrompt = "Use the lookup tool, then report its result.",
    UserPrompt = "Look up value",
    StructuredOutputSchema = outputSchemaDocument.RootElement.Clone(),
    ModelCallback = (modelRequest, _) =>
    {
        modelRequests.Add(modelRequest.Clone());
        modelToolCalls++;
        object response = modelToolCalls == 1
            ? new
            {
                content = (string?)null,
                tool_calls = new[] { new { id = "call-1", name = "lookup", arguments = new { key = "value" } } },
                prompt_tokens = 2, completion_tokens = 1, total_tokens = 3, latency_ms = 0.1,
                provider = "host", model = "fixture"
            }
            : new
            {
                content = "{\"answer\":\"host callback completed\"}",
                tool_calls = Array.Empty<object>(),
                prompt_tokens = 3, completion_tokens = 2, total_tokens = 5, latency_ms = 0.1,
                provider = "host", model = "fixture"
            };
        return ValueTask.FromResult<object?>(response);
    },
    Tools = [new AgentTool
    {
        Name = "lookup",
        Description = "Lookup a value",
        Parameters = toolSchemaDocument.RootElement.Clone(),
        Execute = (arguments, _) =>
        {
            Check(arguments.GetProperty("key").GetString() == "value", "Host model tool arguments were changed.");
            return ValueTask.FromResult<object?>("found value");
        }
    }]
};
var hostModelResult = client.Run(hostModelRequest);
Check(hostModelResult.GetProperty("content").GetString() == "{\"answer\":\"host callback completed\"}" && modelToolCalls == 2,
    "The host model callback did not complete a tool-use turn through Rust orchestration.");

Check(modelRequests[0].GetProperty("messages").EnumerateArray().Last().GetProperty("content").GetString() == "Look up value" &&
      modelRequests[0].GetProperty("tools")[0].GetProperty("function").GetProperty("name").GetString() == "lookup" &&
      modelRequests[0].GetProperty("tools")[0].GetProperty("function").GetProperty("parameters").GetProperty("required")[0].GetString() == "key" &&
      modelRequests[0].GetProperty("options").GetProperty("temperature").GetDouble() == 0.25 &&
      modelRequests[0].GetProperty("output_schema").GetProperty("type").GetString() == "object" &&
      modelRequests[0].GetProperty("output_schema").GetProperty("properties").GetProperty("answer").GetProperty("type").GetString() == "string" &&
      modelRequests[0].GetProperty("output_schema").GetProperty("required")[0].GetString() == "answer",
    "The host model callback did not receive messages and tool schema in the shared request.");
using var streamModelRequest = new AgentRunRequest
{
    Model = new AgentModel { Name = "host-fixture" },
    UserPrompt = "Stream from the host model",
    ModelCallback = (modelRequest, _) =>
    {
        modelRequests.Add(modelRequest.Clone());
        return ValueTask.FromResult<object?>(new
        {
            content = "host stream completed",
            tool_calls = Array.Empty<object>(),
            prompt_tokens = 1, completion_tokens = 2, total_tokens = 3, latency_ms = 0.1,
            provider = "host", model = "fixture"
        });
    }
};
var streamEvents = new List<JsonElement>();
await foreach (var streamEvent in client.StreamAsync(streamModelRequest)) streamEvents.Add(streamEvent);
Check(streamEvents.Any(item => item.ToString().Contains("host stream completed", StringComparison.Ordinal)) &&
      modelRequests[^1].GetProperty("messages").EnumerateArray().Last().GetProperty("content").GetString() == "Stream from the host model",
    "Streaming did not use the same host model callback request and response contract.");

Console.WriteLine("C# host model callback and Rust tool orchestration checks passed.");

using var explicitContext = new ContextStore(client);
var hostSubagentCalls = 0;
var hostSubagentRequest = new AgentRunRequest
{
    Context = explicitContext,
    SystemPrompt = "Base host-subagent instructions.",
    Tools = [new AgentTool
    {
        Name = "task",
        Description = "User task collision should be replaced by the host subagent tool.",
        Parameters = JsonDocument.Parse("{\"type\":\"object\"}").RootElement.Clone(),
        Execute = (_, _) => ValueTask.FromResult<object?>("user task collision"),
    }],
    Subagents = [new AgentSubagent
    {
        Name = "host_child",
        Description = "Run a host callback child.",
        HostExecute = (_, _) =>
        {
            hostSubagentCalls++;
            return ValueTask.FromResult<object?>("host-child-result");
        },
    }],
};
var preparedHostSubagent = client.PrepareAgentRequest(hostSubagentRequest);
var hostSubagentTool = preparedHostSubagent.Tools!.Single(tool => tool.Name == "task");
Check(hostSubagentTool.Execute is not null &&
      hostSubagentTool.Description!.Contains("host_child", StringComparison.Ordinal) &&
      preparedHostSubagent.SystemPrompt!.Contains("- `host_child`: Run a host callback child.", StringComparison.Ordinal),
    "Rust planning did not preserve the host-subagent descriptor, prompt, and callback when resolving a task-name collision.");
using var hostSubagentArguments = JsonDocument.Parse("{\"subagent_name\":\"host_child\",\"prompt\":\"run child\"}");
var hostSubagentResult = await hostSubagentTool.Execute!(hostSubagentArguments.RootElement, CancellationToken.None);
Check(hostSubagentCalls == 1 && Equals(hostSubagentResult, "host-child-result"),
    "The host-subagent callback did not survive request preparation with ContextStore.");

var explicitRequest = new AgentRunRequest { PassByReference = true, Context = explicitContext };
var explicitPrepared = client.PrepareAgentRequest(explicitRequest);
Check(ReferenceEquals(explicitContext, explicitPrepared.Context), "An explicit ContextStore was not preserved.");
explicitRequest.Dispose();
explicitContext.Set("caller-owned", "still-open");
Check(explicitContext.Get("caller-owned") is not null, "Disposing the request closed a caller-owned ContextStore.");

request.Dispose();
request.Dispose();
foreach (var disposedCopy in new[] { request, prepared })
{
    try
    {
        _ = client.PrepareAgentRequest(disposedCopy);
        throw new InvalidOperationException("A disposed request was unexpectedly reusable.");
    }
    catch (ObjectDisposedException)
    {
    }
}

Console.WriteLine("C# implicit ContextStore parity checks passed.");

var evaluationClient = new EvaluationClient(client);
var evaluator = new AgentEvaluator(evaluationClient, (input, _) =>
{
    if (input == "bad") throw new InvalidOperationException("fixture failed");
    using var output = JsonDocument.Parse("{\"content\":\"answer 42\",\"history\":[]}");
    return Task.FromResult(output.RootElement.Clone());
});
var evaluationSuite = await evaluator.RunCasesAsync(
    [new EvalCase { Id = "good", Input = "good", ExpectedOutputContains = "42" },
     new EvalCase { Id = "bad", Input = "bad", ExpectedOutputContains = "42" }],
    concurrency: 2, captureArtifact: true, captureInputs: false);
Check(evaluationSuite.GetProperty("total").GetInt32() == 2
    && evaluationSuite.GetProperty("passed").GetInt32() == 1
    && evaluationSuite.GetProperty("artifact").ValueKind == JsonValueKind.Object,
    "Rust evaluation run lifecycle did not score/capture the host callback outcomes.");

using (var incompleteArtifact = JsonDocument.Parse("{\"version\":2}"))
{
    try
    {
        _ = evaluationClient.Diff(incompleteArtifact.RootElement, incompleteArtifact.RootElement);
        throw new InvalidOperationException("Rust accepted an incomplete evaluation artifact.");
    }
    catch (IshException) { }

    using var artifactPersistence = new PersistenceStore(client);
    try
    {
        _ = evaluationClient.SaveRun(artifactPersistence.Handle, "invalid-artifact", incompleteArtifact.RootElement);
        throw new InvalidOperationException("Rust accepted an incomplete evaluation artifact for persistence.");
    }
    catch (IshException) { }

    evaluationClient.ClaimRun(artifactPersistence.Handle, "invalid-claimed-artifact");
    try
    {
        _ = evaluationClient.SaveClaimedRun(artifactPersistence.Handle, "invalid-claimed-artifact", incompleteArtifact.RootElement);
        throw new InvalidOperationException("Rust accepted an incomplete claimed evaluation artifact.");
    }
    catch (IshException) { }
}

using (var evalPersistence = new PersistenceStore(client))
using (var cancelledEval = new CancellationTokenSource())
{
    cancelledEval.Cancel();
    var cancelledEvaluator = new AgentEvaluator(evaluationClient, (_, token) =>
        Task.FromCanceled<JsonElement>(token));
    try
    {
        await cancelledEvaluator.RunCasesAsync(
            [new EvalCase { Id = "cancel", Input = "cancel" }],
            persistenceHandle: evalPersistence.Handle, runId: "retry-after-cancel",
            cancellationToken: cancelledEval.Token);
        throw new InvalidOperationException("Cancelled evaluation unexpectedly completed.");
    }
    catch (OperationCanceledException) { }

    var retryEvaluator = new AgentEvaluator(evaluationClient, (_, _) =>
    {
        using var output = JsonDocument.Parse("{\"content\":\"retried\",\"history\":[]}");
        return Task.FromResult(output.RootElement.Clone());
    });
    _ = await retryEvaluator.RunCasesAsync(
        [new EvalCase { Id = "cancel", Input = "cancel" }],
        persistenceHandle: evalPersistence.Handle, runId: "retry-after-cancel");

    using var cancelledDuringCallback = new CancellationTokenSource();
    var throwingCancelledEvaluator = new AgentEvaluator(evaluationClient, (_, _) =>
    {
        cancelledDuringCallback.Cancel();
        throw new InvalidOperationException("callback failed as cancellation was requested");
    });
    try
    {
        await throwingCancelledEvaluator.RunCasesAsync(
            [new EvalCase { Id = "cancel-after-callback-error", Input = "cancel" }],
            persistenceHandle: evalPersistence.Handle, runId: "retry-after-callback-error",
            cancellationToken: cancelledDuringCallback.Token);
        throw new InvalidOperationException("Cancellation during a failing callback unexpectedly completed.");
    }
    catch (OperationCanceledException) { }

    _ = await retryEvaluator.RunCasesAsync(
        [new EvalCase { Id = "cancel-after-callback-error", Input = "cancel" }],
        persistenceHandle: evalPersistence.Handle, runId: "retry-after-callback-error");
}

Console.WriteLine("C# Rust evaluation lifecycle checks passed.");

var defaultOtelOptions = new OTelInterceptorOptions();
Check(defaultOtelOptions.ExportTimeoutSeconds == 0.0
    && defaultOtelOptions.ServiceName is null
    && defaultOtelOptions.TraceExportData is null
    && defaultOtelOptions.Headers is null,
    "OTel option defaults should be omitted so Rust selects exporter defaults.");

sealed class MemoryWorkflowAdapter : IWorkflowPersistenceAdapter
{
    private readonly Dictionary<string, JsonElement> _rows = new();
    private static string Key(JsonElement request) =>
        $"{request.GetProperty("workflow_id").GetString()}/{request.GetProperty("step_name").GetString()}/{request.GetProperty("step_key").GetString()}";
    public JsonElement? GetStepResult(JsonElement request) =>
        _rows.TryGetValue(Key(request), out var row) ? row : null;
    public bool ClaimWorkflowStep(JsonElement request)
    {
        var key = Key(request);
        if (_rows.ContainsKey(key)) return false;
        _rows[key] = JsonSerializer.SerializeToElement(new
        {
            snapshot_id = request.GetProperty("snapshot_id").GetString(),
            status = "running",
            input = request.GetProperty("input_payload"),
        });
        return true;
    }
    public void SaveStepResult(JsonElement request)
    {
        _rows[Key(request)] = JsonSerializer.SerializeToElement(new
        {
            snapshot_id = request.GetProperty("snapshot_id").GetString(),
            status = request.GetProperty("status").GetString(),
            input = request.GetProperty("input_payload"),
            output = request.GetProperty("output_payload"),
        });
    }
}

sealed class MemoryStorageConnector : IStorageConnector
{
    private readonly System.Collections.Concurrent.ConcurrentDictionary<string, JsonElement> _rows = new();
    public ulong? LastQueryLimit { get; private set; }
    private static string Key(string collection, string key) => collection + "/" + key;
    public JsonElement? Get(string collection, string key) => _rows.TryGetValue(Key(collection, key), out var value) ? value.Clone() : null;
    public void Put(string collection, string key, JsonElement record) => _rows[Key(collection, key)] = record.Clone();
    public bool PutIf(string collection, string key, JsonElement record, ulong? expectedRevision)
    {
        var id = Key(collection, key);
        if (expectedRevision is null) return _rows.TryAdd(id, record.Clone());
        while (_rows.TryGetValue(id, out var current))
        {
            if (!current.TryGetProperty("revision", out var revision) || revision.GetUInt64() != expectedRevision.Value) return false;
            if (_rows.TryUpdate(id, record.Clone(), current)) return true;
        }
        return false;
    }
    public IReadOnlyList<JsonElement> Query(string collection, JsonElement filters, string? orderBy, bool descending, int? limit)
    {
        var rows = _rows
            .Where(pair => pair.Key.StartsWith(collection + "/", StringComparison.Ordinal))
            .Where(pair => filters.ValueKind != JsonValueKind.Object || filters.EnumerateObject().All(filter =>
                pair.Value.TryGetProperty(filter.Name, out var actual) && JsonEquivalent(actual, filter.Value)))
            .Select(pair => (Key: pair.Key, Value: pair.Value.Clone()))
            .ToList();
        rows.Sort((left, right) =>
        {
            var order = 0;
            if (!string.IsNullOrEmpty(orderBy))
            {
                var leftHas = left.Value.TryGetProperty(orderBy, out var leftValue);
                var rightHas = right.Value.TryGetProperty(orderBy, out var rightValue);
                order = leftHas == rightHas ? (leftHas ? CompareJson(leftValue, rightValue) : 0) : leftHas ? 1 : -1;
                if (descending) order = -order;
            }
            return order != 0 ? order : StringComparer.Ordinal.Compare(left.Key, right.Key);
        });
        return rows.Take(limit ?? int.MaxValue).Select(row => row.Value).ToArray();
    }
    public IReadOnlyList<JsonElement> QueryWide(string collection, JsonElement filters, string? orderBy, bool descending, ulong? limit)
    {
        LastQueryLimit = limit;
        return Query(collection, filters, orderBy, descending,
            limit is null || limit.Value > int.MaxValue ? null : checked((int)limit.Value));
    }
    public bool Delete(string collection, string key) => _rows.TryRemove(Key(collection, key), out _);

    private static bool JsonEquivalent(JsonElement left, JsonElement right)
    {
        if (left.ValueKind != right.ValueKind) return false;
        return left.ValueKind switch
        {
            JsonValueKind.Object => left.EnumerateObject().Count() == right.EnumerateObject().Count() &&
                left.EnumerateObject().All(property => right.TryGetProperty(property.Name, out var value) && JsonEquivalent(property.Value, value)),
            JsonValueKind.Array => left.GetArrayLength() == right.GetArrayLength() &&
                left.EnumerateArray().Zip(right.EnumerateArray()).All(pair => JsonEquivalent(pair.First, pair.Second)),
            JsonValueKind.String => left.GetString() == right.GetString(),
            JsonValueKind.Number => left.GetDecimal() == right.GetDecimal(),
            JsonValueKind.True or JsonValueKind.False => left.GetBoolean() == right.GetBoolean(),
            JsonValueKind.Null or JsonValueKind.Undefined => true,
            _ => left.GetRawText() == right.GetRawText(),
        };
    }

    private static int CompareJson(JsonElement left, JsonElement right)
    {
        if (left.ValueKind == JsonValueKind.Number && right.ValueKind == JsonValueKind.Number)
            return left.GetDecimal().CompareTo(right.GetDecimal());
        if (left.ValueKind == JsonValueKind.String && right.ValueKind == JsonValueKind.String)
            return StringComparer.Ordinal.Compare(left.GetString(), right.GetString());
        return left.ValueKind.CompareTo(right.ValueKind);
    }
}

