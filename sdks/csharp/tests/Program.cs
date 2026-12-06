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
    "C# workflow condition DTO builder emitted an unexpected Rust input shape.");

var library = Environment.GetEnvironmentVariable("ISH_NATIVE_LIBRARY")
    ?? Environment.GetEnvironmentVariable("ISH_CORE_LIBRARY")
    ?? Path.GetFullPath(Path.Combine(
        "target",
        "release",
        OperatingSystem.IsWindows() ? "ish_core.dll"
            : OperatingSystem.IsMacOS() ? "libish_core.dylib"
            : "libish_core.so"));
using var client = new IshClient(library);

const string documentIndexSource = "service:\n  name: ledger\n  retries: 4\n";
var documentIndex = new DocumentIndex(client, documentIndexSource);
using (documentIndex)
{
    Check(documentIndex.Inspect().Contains("format=yaml"), "Rust did not detect the document's YAML format.");
    Check(documentIndex.Search("ledger").Contains("ledger"), "Rust document search did not find the fixture.");
    Check(documentIndex.Compare(new[] { ("name", "ledger") }).Contains("name:"), "Rust did not compare the labeled query.");
    Check(documentIndex.Read(path: "service.name") == "path=service.name\n\"ledger\"", "Rust did not resolve the document path.");
    Check(documentIndex.Read(full: true) == documentIndexSource, "Rust did not return the full source verbatim.");
    Check(documentIndex.Stats().GetProperty("search_calls").GetInt64() == 2, "Rust did not retain document search counters.");
}
try
{
    _ = documentIndex.Stats();
    throw new InvalidOperationException("Rust accepted a closed document index handle.");
}
catch (IshException error)
{
    Check(error.Message.Contains("Invalid document index handle", StringComparison.Ordinal), error.Message);
}
try
{
    _ = client.Call("");
    throw new InvalidOperationException("Rust accepted an empty operation name.");
}
catch (IshException error)
{
    Check(error.Message.Contains("Unknown operation ''", StringComparison.Ordinal),
        $"Empty operation validation did not come from Rust: {error.Message}");
}
using (var whitespaceWorkflow = new DurableWorkflow(client, " "))
{
    // Construction forwards the identifier without applying C#-only policy.
}
var invalidPersistence = new TransactionalSideEffectSupport(client, " ");
try
{
    await invalidPersistence.ExecuteAsync(
        new TransactionalSideEffectRequest("intent", "step", "key", "tool", null,
            SideEffectCapabilityTier.Neither),
        (_, _, _, _) => Task.FromResult<JsonNode?>(null));
    throw new InvalidOperationException("Rust accepted a blank persistence handle.");
}
catch (IshException error)
{
    Check(error.Message.Contains("Invalid persistence handle", StringComparison.Ordinal),
        $"Blank persistence handle validation did not come from Rust: {error.Message}");
}
using (var closedMemory = new MemoryStore(client))
{
    closedMemory.Dispose();
    closedMemory.Dispose();
    try
    {
        _ = closedMemory.Get("post-close");
        throw new InvalidOperationException("Rust accepted a closed memory handle.");
    }
    catch (IshException error)
    {
        Check(error.Message.Contains("Invalid memory handle", StringComparison.Ordinal),
            $"C# closed-handle error did not come from Rust: {error.Message}");
    }
}
using (var defaultOptions = JsonDocument.Parse(IshClient.SerializeAgentRequest(new AgentRunRequest
{
    ContextOffload = new ContextOffloadOptions(),
})))
{
    var offload = defaultOptions.RootElement.GetProperty("context_offload");
    Check(!offload.TryGetProperty("max_bytes", out _) && !offload.TryGetProperty("offload_dir", out _)
        && !offload.TryGetProperty("preview_chars", out _),
        "C# context offload defaults should be omitted for Rust to apply.");
}
using (var explicitOptions = JsonDocument.Parse(IshClient.SerializeAgentRequest(new AgentRunRequest
{
    ContextOffload = new ContextOffloadOptions { MaxBytes = 2048 },
})))
{
    var offload = explicitOptions.RootElement.GetProperty("context_offload");
    Check(offload.GetProperty("max_bytes").GetInt32() == 2048
        && !offload.TryGetProperty("offload_dir", out _) && !offload.TryGetProperty("preview_chars", out _),
        "C# context offload should preserve explicit overrides and omit remaining Rust defaults.");
}
using (var implicitSandbox = new Sandbox(client))
using (var explicitSandbox = new Sandbox(client, "."))
    Check(implicitSandbox.ReadFile("README.md") == explicitSandbox.ReadFile("README.md"),
        "C# sandbox root/read defaults should match the explicit Rust defaults.");
var defaultMcpProtocol = new McpProtocol(client);
using (var mcpId = JsonDocument.Parse("1"))
{
    var implicitMcp = defaultMcpProtocol.CompleteTool(mcpId.RootElement, "ok");
    var explicitMcp = defaultMcpProtocol.CompleteTool(mcpId.RootElement, "ok", isError: false, modern: false);
    Check(implicitMcp.GetRawText() == explicitMcp.GetRawText(),
        "C# MCP default completion options changed behavior.");
}
var duplicateMcp = new McpServer(client, tools:
[
    new McpServerTool("duplicate", (_, _) => ValueTask.FromResult<object?>("first")),
    new McpServerTool("duplicate", (_, _) => ValueTask.FromResult<object?>("second")),
]);
using (var listRequest = JsonDocument.Parse("{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}"))
{
    var duplicateResponse = await duplicateMcp.HandleRequestAsync(listRequest.RootElement);
    Check(duplicateResponse.HasValue && duplicateResponse.Value.GetProperty("result").GetProperty("tools").GetArrayLength() == 2,
        "C# MCP server filtered duplicate descriptors before Rust dispatch.");
}
var failingMcp = new McpServer(client, tools:
[
    new McpServerTool("fail", (_, _) => throw new InvalidOperationException("callback failed")),
]);
using (var callRequest = JsonDocument.Parse("{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"fail\",\"arguments\":{}}}"))
{
    var callbackError = await failingMcp.HandleRequestAsync(callRequest.RootElement);
    Check(callbackError.HasValue && callbackError.Value.GetProperty("result").GetProperty("isError").GetBoolean(),
        "C# MCP callback failure did not use the Rust error response operation.");
}
Check(NativeUtilities.FormatTraceparent(client, "0123456789abcdef0123456789abcdef", "0123456789abcdef") ==
    NativeUtilities.FormatTraceparent(client, "0123456789abcdef0123456789abcdef", "0123456789abcdef", "01"),
    "C# trace formatting default flags changed behavior.");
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
    var stringEvent = eventBus.Publish("payload.string", JsonSerializer.SerializeToElement("123"));
    Check(stringEvent.GetProperty("payload").ValueKind == JsonValueKind.String
        && stringEvent.GetProperty("payload").GetString() == "\"123\"",
        "C# event wrapper changed the Rust payload projection.");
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
using (var workflow = new DurableWorkflow(client, "csharp-callback-step"))
using (var input = JsonDocument.Parse("{\"value\":1}"))
{
    var executions = 0;
    Task<JsonElement> Execute(JsonElement value, CancellationToken _) =>
        Task.FromResult(JsonSerializer.SerializeToElement(++executions + value.GetProperty("value").GetInt32()));
    var options = new HostDurableStepOptions(StepKey: "fixed-callback-step");
    var first = await workflow.RunHostStepAsync("callback", input.RootElement, Execute, options);
    var replay = await workflow.RunHostStepAsync("callback", input.RootElement, Execute, options);
    Check(executions == 1 && first.GetProperty("output").GetInt32() == 2 &&
          replay.GetProperty("output").GetInt32() == 2,
        "Rust callback-step runner did not replay its persisted output.");

    var callbackWithoutKeyInvoked = false;
    try
    {
        await workflow.RunHostStepAsync("missing-key", input.RootElement,
            (value, _) =>
            {
                callbackWithoutKeyInvoked = true;
                return Task.FromResult(value);
            }, new HostDurableStepOptions());
        throw new InvalidOperationException("Rust accepted a host callback step without a step key.");
    }
    catch (IshException error)
    {
        Check(error.Message.Contains("step_key is required", StringComparison.Ordinal) &&
              !callbackWithoutKeyInvoked,
            $"A missing callback-step key did not fail in Rust before callback dispatch: {error.Message}");
    }

    callbackWithoutKeyInvoked = false;
    try
    {
        await workflow.RunHostStepAsync("position-only", input.RootElement,
            (value, _) =>
            {
                callbackWithoutKeyInvoked = true;
                return Task.FromResult(value);
            }, new HostDurableStepOptions(Position: 0));
        throw new InvalidOperationException("A callback-step position generated a step key in C#.");
    }
    catch (IshException error)
    {
        Check(error.Message.Contains("step_key is required", StringComparison.Ordinal) &&
              !callbackWithoutKeyInvoked,
            $"A position-only callback step did not preserve Rust's missing-key error: {error.Message}");
    }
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
using var sharedContext = new ContextStore(client);

var request = new AgentRunRequest
{
    PassByReference = true,
    Context = sharedContext,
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
    "An empty explicit context block changed the caller's exact system prompt.");
Check(prepared.Tools!.Single(tool => tool.Name == "blackboard").Operation == "context.blackboard.action",
    "Rust request planning did not give the shared context tool precedence over a colliding user tool.");
var names = prepared.Tools!.Select(tool => tool.Name).OrderBy(name => name, StringComparer.Ordinal).ToArray();
var expected = new[]
{
    "blackboard", "grep_context", "list_context", "read_context", "read_context_slice", "write_context"
}.OrderBy(name => name, StringComparer.Ordinal).ToArray();
Check(names.SequenceEqual(expected), $"Explicit Context tool names mismatch: {string.Join(",", names)}");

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

var shared = prepared.Context ?? throw new InvalidOperationException("Explicit Context was not retained on the prepared request.");
shared.Set("cross-run", "retained");
var secondPrepared = client.PrepareAgentRequest(request);
Check(ReferenceEquals(shared, secondPrepared.Context), "Repeated preparation replaced the caller-owned ContextStore.");
var expectedRefreshedPrompt = PromptAssembler.Assemble(
    client, "Base instructions", contextBlock: shared.Prompt());
Check(secondPrepared.SystemPrompt == expectedRefreshedPrompt &&
      secondPrepared.SystemPrompt!.Contains("cross-run", StringComparison.Ordinal),
    "The system prompt did not refresh from the updated Rust-backed ContextStore.");
var projectionPrepared = client.PrepareAgentRequest(request with
{
    SystemPrompt = "Projected instructions",
    ContextKeys = ["cross-run"]
});
Check(projectionPrepared.SystemPrompt!.Contains("### Shared Context: `cross-run`\nretained", StringComparison.Ordinal) &&
      !projectionPrepared.SystemPrompt.Contains("Shared Context Active", StringComparison.Ordinal),
    "ContextKeys were not projected without the full context block.");
var persisted = shared.Get("cross-run");
Check(persisted is not null && persisted.Value.GetProperty("value").GetString() == "retained",
    "The Rust-backed ContextStore did not retain a value across request reuse.");

var noContextRequest = new AgentRunRequest { PassByReference = true };
Check(client.PrepareAgentRequest(noContextRequest).Context is null,
    "PassByReference unexpectedly created a ContextStore without an explicit caller-supplied context.");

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
otel.Dispose();
otel.Dispose();
try
{
    otel.OnLifecycle(otelRequest.RootElement);
    throw new InvalidOperationException("Rust accepted a closed OTel exporter handle.");
}
catch (IshException error)
{
    Check(error.Message.Contains("Invalid OTel exporter handle", StringComparison.Ordinal),
        $"C# OTel closed-handle error did not come from Rust: {error.Message}");
}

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

using (var fleet = new AsyncDelegationFleet(client))
{
    var callbackPrompt = new TaskCompletionSource<string>(TaskCreationOptions.RunContinuationsAsynchronously);
    fleet.RegisterSubagent("fleet_worker", (_, prompt) =>
    {
        callbackPrompt.TrySetResult(prompt);
        return ValueTask.FromResult("fleet callback result");
    });
    var fleetTools = fleet.GetTools();
    Check(fleetTools.Count == 6 && fleetTools.All(tool => tool.Parameters.HasValue),
        "AsyncDelegationFleet did not use the six Rust-provided tool descriptors.");
    var launchTool = fleetTools.Single(tool => tool.Name == "launch_subagent");
    using var fleetArguments = JsonDocument.Parse("{\"subagent_name\":\"fleet_worker\",\"prompt\":\"inspect the workspace\"}");
    var fleetResponse = await launchTool.Execute!(fleetArguments.RootElement, CancellationToken.None);
    Check((fleetResponse as string)?.Contains("launched in background", StringComparison.Ordinal) == true,
        "AsyncDelegationFleet did not return Rust's launch response.");
    Check(await callbackPrompt.Task.WaitAsync(TimeSpan.FromSeconds(2)) == "inspect the workspace",
        "AsyncDelegationFleet did not schedule the host callback with Rust's prompt.");
}

var explicitRequest = new AgentRunRequest { PassByReference = true, Context = explicitContext };
var explicitPrepared = client.PrepareAgentRequest(explicitRequest);
Check(ReferenceEquals(explicitContext, explicitPrepared.Context), "An explicit ContextStore was not preserved.");
explicitRequest.Dispose();
explicitContext.Set("caller-owned", "still-open");
Check(explicitContext.Get("caller-owned") is not null, "Disposing the request closed a caller-owned ContextStore.");

request.Dispose();
request.Dispose();

Console.WriteLine("C# explicit ContextStore ownership checks passed.");

// Evaluation scoring and persistence are exercised through EvaluationClient ABI calls.


var defaultOtelOptions = new OTelInterceptorOptions();
Check(defaultOtelOptions.ExportTimeoutSeconds is null
    && defaultOtelOptions.ServiceName is null
    && defaultOtelOptions.TraceExportData is null
    && defaultOtelOptions.Headers is null
    && defaultOtelOptions.ExportToMemory is null
    && defaultOtelOptions.Disabled is null,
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
    public IReadOnlyList<JsonElement> QueryWide(string collection, JsonElement filters, string? orderBy, bool descending, ulong? limit)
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
        LastQueryLimit = limit;
        var take = limit is null || limit.Value >= (ulong)rows.Count ? rows.Count : checked((int)limit.Value);
        return rows.Take(take).Select(row => row.Value).ToArray();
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

