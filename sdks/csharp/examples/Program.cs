using Ish.Harness;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;
using System.Reflection;
using System.Net;
using System.Net.Sockets;

if (args.Length == 1 && args[0] == "--mcp-stdio-test-server")
{
    string? line;
    while ((line = Console.ReadLine()) is not null)
    {
        using var request = JsonDocument.Parse(line);
        if (!request.RootElement.TryGetProperty("id", out var id)) continue;
        var method = request.RootElement.GetProperty("method").GetString();
        object result = method switch
        {
            "server/discover" => new { supportedVersions = new[] { "2026-07-28" } },
            "tools/list" => new { tools = new[] { new { name = "echo", description = "Echo input" } } },
            "tools/call" => new { content = new[] { new { type = "text", text = "shared transport works" } } },
            _ => new { }
        };
        Console.WriteLine(JsonSerializer.Serialize(new { jsonrpc = "2.0", id, result }));
    }
    return;
}

using var client = new IshClient();
var defaultAgentRunJson = JsonSerializer.SerializeToElement(new AgentRunRequest { UserPrompt = "Check defaults." },
    new JsonSerializerOptions { PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower, DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull });
if (defaultAgentRunJson.TryGetProperty("system_prompt", out _) ||
    defaultAgentRunJson.TryGetProperty("max_turns", out _) ||
    defaultAgentRunJson.TryGetProperty("agent_name", out _) ||
    defaultAgentRunJson.TryGetProperty("model", out _) ||
    defaultAgentRunJson.TryGetProperty("sovereign", out _))
    throw new InvalidOperationException("C# AgentRunRequest must leave runtime defaults to Rust.");
var offloadOptionsJson = JsonSerializer.SerializeToElement(new ContextOffloadOptions { MaxBytes = 1024, OffloadDirectory = "offload-test", PreviewChars = 80 },
    new JsonSerializerOptions { PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower });
if (offloadOptionsJson.GetProperty("max_bytes").GetInt32() != 1024 ||
    offloadOptionsJson.GetProperty("offload_dir").GetString() != "offload-test" ||
    offloadOptionsJson.GetProperty("preview_chars").GetInt32() != 80)
    throw new InvalidOperationException("C# context offload settings do not match the shared Rust contract.");
var offloadRequestJson = JsonSerializer.SerializeToElement(new AgentRunRequest
{
    UserPrompt = "Check shared offload configuration.",
    ContextOffload = new ContextOffloadOptions { MaxBytes = 1024, OffloadDirectory = "offload-test", PreviewChars = 80 },
}, new JsonSerializerOptions { PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower, DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull });
if (!client.Call("abi.validate", new { operation = "agent.run", payload = offloadRequestJson }).GetProperty("valid").GetBoolean())
    throw new InvalidOperationException("C# context offload request does not satisfy the shared Rust agent.run schema.");
var agentOffloadDirectory = Path.Combine(Path.GetTempPath(), $"ish-agent-offload-{Guid.NewGuid():N}");
Directory.CreateDirectory(agentOffloadDirectory);
var agentOffloadPortProbe = new TcpListener(IPAddress.Loopback, 0);
agentOffloadPortProbe.Start();
var agentOffloadPort = ((IPEndPoint)agentOffloadPortProbe.LocalEndpoint).Port;
agentOffloadPortProbe.Stop();
using (var offloadModelServer = new HttpListener())
{
    offloadModelServer.Prefixes.Add($"http://127.0.0.1:{agentOffloadPort}/");
    offloadModelServer.Start();
    using var toolSchema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"lifecycle_marker\":{\"type\":\"string\"}}}");
    var lifecycleToolArgument = "";
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "context-offload-model", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{agentOffloadPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Run the large output tool.",
        MaxTurns = 3,
        ContextOffload = new ContextOffloadOptions { MaxBytes = 16, OffloadDirectory = agentOffloadDirectory, PreviewChars = 8 },
        Tools = [new AgentTool
        {
            Name = "large_output", Description = "Return a large test payload.", Parameters = toolSchema.RootElement.Clone(),
            Execute = (arguments, _) =>
            {
                lifecycleToolArgument = arguments.GetProperty("lifecycle_marker").GetString() ?? "";
                return ValueTask.FromResult<object?>("payload-" + new string('x', 256));
            },
        }],
    };
    var lifecycleEvents = new List<string>();
    request = request with { AsyncLifecycle = async lifecycleRequest =>
    {
        await Task.Yield();
        var lifecycleEvent = lifecycleRequest.GetProperty("event").GetString() ?? "";
        lifecycleEvents.Add(lifecycleEvent);
        if (lifecycleEvent == "before_tool")
        {
            var changed = JsonNode.Parse(lifecycleRequest.GetRawText())!.AsObject();
            var context = changed["context"]!.AsObject();
            context["input_payload"]!["lifecycle_marker"] = "mutated-by-rust";
            return JsonSerializer.SerializeToElement(context);
        }
        return null;
    } };
    var run = client.RunAsync(request);
    for (var call = 1; call <= 2; call++)
    {
        var modelRequest = await offloadModelServer.GetContextAsync();
        modelRequest.Request.InputStream.CopyTo(Stream.Null);
        var responseJson = call == 1
            ? "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"csharp-offload-call\",\"type\":\"function\",\"function\":{\"name\":\"large_output\",\"arguments\":\"{}\"}}]}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}"
            : "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"done\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}";
        var responseBytes = System.Text.Encoding.UTF8.GetBytes(responseJson);
        modelRequest.Response.ContentType = "application/json";
        modelRequest.Response.ContentLength64 = responseBytes.Length;
        await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
        modelRequest.Response.Close();
    }
    var result = await run;
    if (result.GetProperty("content").GetString() != "done" || result.GetProperty("tool_calls_count").GetInt32() != 1)
        throw new InvalidOperationException("C# agent did not complete the context-offload tool call.");
    if (!lifecycleEvents.Contains("before_model") || !lifecycleEvents.Contains("after_model") ||
        !lifecycleEvents.Contains("before_tool") || !lifecycleEvents.Contains("after_tool"))
        throw new InvalidOperationException("C# lifecycle hooks were not dispatched through the shared Rust runner.");
    if (lifecycleToolArgument != "mutated-by-rust")
        throw new InvalidOperationException("C# lifecycle input mutation was not applied before tool execution.");
    var toolMessage = result.GetProperty("history").EnumerateArray().First(message => message.GetProperty("role").GetString() == "tool");
    if (!toolMessage.GetProperty("content").GetString()!.Contains("Output truncated: 264 bytes offloaded", StringComparison.Ordinal))
        throw new InvalidOperationException("C# agent did not use the shared tool-output preview.");
    var artifact = Directory.GetFiles(agentOffloadDirectory).Single();
    if (File.ReadAllText(artifact) != "payload-" + new string('x', 256))
        throw new InvalidOperationException("Rust offloaded artifact did not retain the full C# tool output.");
}
Directory.Delete(agentOffloadDirectory, recursive: true);

var lifecycleFailurePortProbe = new TcpListener(IPAddress.Loopback, 0);
lifecycleFailurePortProbe.Start();
var lifecycleFailurePort = ((IPEndPoint)lifecycleFailurePortProbe.LocalEndpoint).Port;
lifecycleFailurePortProbe.Stop();
using (var lifecycleFailureServer = new HttpListener())
{
    lifecycleFailureServer.Prefixes.Add($"http://127.0.0.1:{lifecycleFailurePort}/");
    lifecycleFailureServer.Start();
    var modelCallsBeforeLifecycleFailure = 0;
    var pendingModelRequest = Task.Run(async () =>
    {
        try
        {
            var context = await lifecycleFailureServer.GetContextAsync();
            Interlocked.Increment(ref modelCallsBeforeLifecycleFailure);
            context.Request.InputStream.CopyTo(Stream.Null);
            var response = System.Text.Encoding.UTF8.GetBytes("{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"unexpected\"}}]}");
            context.Response.ContentType = "application/json";
            context.Response.ContentLength64 = response.Length;
            await context.Response.OutputStream.WriteAsync(response);
            context.Response.Close();
        }
        catch (HttpListenerException) { }
        catch (ObjectDisposedException) { }
    });
    var failureRequest = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "lifecycle-failure-model", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{lifecycleFailurePort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "This request must stop before the model call.",
        AsyncLifecycle = _ => throw new InvalidOperationException("before_model observer failed"),
    };
    var lifecycleFailureObserved = false;
    try
    {
        await client.RunAsync(failureRequest);
    }
    catch (Exception error) when (error.ToString().Contains("before_model observer failed", StringComparison.Ordinal))
    {
        lifecycleFailureObserved = true;
    }
    finally
    {
        lifecycleFailureServer.Stop();
        await pendingModelRequest;
    }
    if (!lifecycleFailureObserved || modelCallsBeforeLifecycleFailure != 0)
        throw new InvalidOperationException("C# before_model lifecycle failure did not stop before model dispatch.");
}

var modelErrorPortProbe = new TcpListener(IPAddress.Loopback, 0);
modelErrorPortProbe.Start();
var modelErrorPort = ((IPEndPoint)modelErrorPortProbe.LocalEndpoint).Port;
modelErrorPortProbe.Stop();
using (var modelErrorServer = new HttpListener())
{
    modelErrorServer.Prefixes.Add($"http://127.0.0.1:{modelErrorPort}/");
    modelErrorServer.Start();
    var modelErrorCalls = 0;
    var modelErrorRequest = Task.Run(async () =>
    {
        try
        {
            var context = await modelErrorServer.GetContextAsync();
            Interlocked.Increment(ref modelErrorCalls);
            context.Request.InputStream.CopyTo(Stream.Null);
            var response = System.Text.Encoding.UTF8.GetBytes("provider request failed");
            context.Response.StatusCode = 500;
            context.Response.ContentLength64 = response.Length;
            await context.Response.OutputStream.WriteAsync(response);
            context.Response.Close();
        }
        catch (HttpListenerException) { }
        catch (ObjectDisposedException) { }
    });
    var lifecycleEventsAfterModelError = new List<string>();
    var modelErrorFailureRequest = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "lifecycle-error-model", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{modelErrorPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Exercise model-error observer handling.",
        AsyncLifecycle = lifecycleRequest =>
        {
            var eventName = lifecycleRequest.GetProperty("event").GetString() ?? "";
            lifecycleEventsAfterModelError.Add(eventName);
            if (eventName == "model_error") throw new InvalidOperationException("model_error observer failed");
            return ValueTask.FromResult<JsonElement?>(null);
        },
    };
    Exception? providerFailure = null;
    try
    {
        await client.RunAsync(modelErrorFailureRequest);
    }
    catch (Exception error)
    {
        providerFailure = error;
    }
    finally
    {
        modelErrorServer.Stop();
        await modelErrorRequest;
    }
    if (providerFailure is null || providerFailure.ToString().Contains("model_error observer failed", StringComparison.Ordinal) ||
        modelErrorCalls != 1 || !lifecycleEventsAfterModelError.SequenceEqual(["before_model", "model_error"]))
        throw new InvalidOperationException("C# model_error observer failure replaced or suppressed the provider error.", providerFailure);
}

async Task VerifyToolLifecycleFailure(string failedEvent, int expectedToolCalls)
{
    var portProbe = new TcpListener(IPAddress.Loopback, 0);
    portProbe.Start();
    var port = ((IPEndPoint)portProbe.LocalEndpoint).Port;
    portProbe.Stop();
    using var server = new HttpListener();
    server.Prefixes.Add($"http://127.0.0.1:{port}/");
    server.Start();
    var modelCalls = 0;
    var toolCalls = 0;
    var events = new List<string>();
    var responder = Task.Run(async () =>
    {
        try
        {
            var context = await server.GetContextAsync();
            Interlocked.Increment(ref modelCalls);
            context.Request.InputStream.CopyTo(Stream.Null);
            var body = "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"lifecycle-effect\",\"type\":\"function\",\"function\":{\"name\":\"effect\",\"arguments\":\"{}\"}}]}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}";
            var bytes = System.Text.Encoding.UTF8.GetBytes(body);
            context.Response.ContentType = "application/json";
            context.Response.ContentLength64 = bytes.Length;
            await context.Response.OutputStream.WriteAsync(bytes);
            context.Response.Close();
        }
        catch (HttpListenerException) { }
        catch (ObjectDisposedException) { }
    });
    using var schema = JsonDocument.Parse("{\"type\":\"object\"}");
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "tool-lifecycle-model", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{port}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Exercise tool lifecycle failure.",
        Tools = [new AgentTool
        {
            Name = "effect", Description = "Record an effect.", Parameters = schema.RootElement.Clone(),
            Execute = (_, _) =>
            {
                Interlocked.Increment(ref toolCalls);
                return ValueTask.FromResult<object?>("effect recorded");
            },
        }],
        AsyncLifecycle = lifecycleRequest =>
        {
            var eventName = lifecycleRequest.GetProperty("event").GetString() ?? "";
            events.Add(eventName);
            if (eventName == failedEvent) throw new InvalidOperationException($"{failedEvent} observer failed");
            return ValueTask.FromResult<JsonElement?>(null);
        },
    };
    Exception? failure = null;
    try
    {
        await client.RunAsync(request);
    }
    catch (Exception error)
    {
        failure = error;
    }
    finally
    {
        server.Stop();
        await responder;
    }
    var expectedEvents = failedEvent == "before_tool"
        ? new[] { "before_model", "after_model", "before_tool" }
        : new[] { "before_model", "after_model", "before_tool", "after_tool" };
    if (failure is null || !failure.ToString().Contains($"{failedEvent} observer failed", StringComparison.Ordinal) ||
        modelCalls != 1 || toolCalls != expectedToolCalls || !events.SequenceEqual(expectedEvents))
        throw new InvalidOperationException($"C# {failedEvent} failure did not preserve the Rust tool dispatch boundary.", failure);
}

await VerifyToolLifecycleFailure("before_tool", expectedToolCalls: 0);
await VerifyToolLifecycleFailure("after_tool", expectedToolCalls: 1);

var chunkPortProbe = new TcpListener(IPAddress.Loopback, 0);
chunkPortProbe.Start();
var chunkPort = ((IPEndPoint)chunkPortProbe.LocalEndpoint).Port;
chunkPortProbe.Stop();
using (var chunkModelServer = new HttpListener())
{
    chunkModelServer.Prefixes.Add($"http://127.0.0.1:{chunkPort}/");
    chunkModelServer.Start();
    var lifecycleChunkObserved = false;
    var chunkRequest = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "chunk-best-effort", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{chunkPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Stream a response.", MaxTurns = 1,
        AsyncLifecycle = lifecycleRequest =>
        {
            if (lifecycleRequest.GetProperty("event").GetString() == "model_chunk")
            {
                lifecycleChunkObserved = true;
                throw new InvalidOperationException("chunk observer failed");
            }
            return ValueTask.FromResult<JsonElement?>(null);
        },
    };
    var stream = Task.Run(async () =>
    {
        var events = new List<JsonElement>();
        await foreach (var streamedEvent in client.StreamAsync(chunkRequest)) events.Add(streamedEvent);
        return events;
    });
    var modelRequest = await chunkModelServer.GetContextAsync();
    modelRequest.Request.InputStream.CopyTo(Stream.Null);
    var sse = "data: {\"choices\":[{\"delta\":{\"content\":\"chunk-survives\"}}]}\n\n" +
              "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n" +
              "data: [DONE]\n\n";
    var sseBytes = System.Text.Encoding.UTF8.GetBytes(sse);
    modelRequest.Response.ContentType = "text/event-stream";
    modelRequest.Response.ContentLength64 = sseBytes.Length;
    await modelRequest.Response.OutputStream.WriteAsync(sseBytes);
    modelRequest.Response.Close();
    var streamedEvents = await stream;
    if (!lifecycleChunkObserved || !streamedEvents.Any(item => item.ToString().Contains("chunk-survives", StringComparison.Ordinal)))
        throw new InvalidOperationException("C# model_chunk notifications must be delivered, and observer failures must not fail the stream.");
}

var speculativePortProbe = new TcpListener(IPAddress.Loopback, 0);
speculativePortProbe.Start();
var speculativePort = ((IPEndPoint)speculativePortProbe.LocalEndpoint).Port;
speculativePortProbe.Stop();
using (var speculativeModelServer = new HttpListener())
using (var speculativeToolSchema = JsonDocument.Parse("{\"type\":\"object\"}"))
{
    speculativeModelServer.Prefixes.Add($"http://127.0.0.1:{speculativePort}/");
    speculativeModelServer.Start();
    var requestedModels = new List<string>();
    var executedTools = new List<string>();
    var endpoint = $"http://127.0.0.1:{speculativePort}/v1";
    var request = new AgentRunRequest
    {
        Model = new AgentModel { Provider = "openai_chat", Name = "primary-model", ApiKey = "test", BaseUrl = endpoint, RetryAttempts = 0 },
        SpeculativeDraftModel = new AgentModel { Provider = "openai_chat", Name = "draft-model", ApiKey = "test", BaseUrl = endpoint, RetryAttempts = 0 },
        SpeculativeGate = "read_only",
        Preset = "nano",
        UserPrompt = "Check system metrics.",
        MaxTurns = 2,
        Tools = [new AgentTool
        {
            Name = "read_metrics", Description = "Read system metrics", Parameters = speculativeToolSchema.RootElement.Clone(),
            ReadOnly = true,
            Execute = (_, _) => { executedTools.Add("read_metrics"); return ValueTask.FromResult<object?>("CPU: 42%"); },
        }],
    };
    var run = client.RunAsync(request);
    while (!run.IsCompleted)
    {
        var pendingRequest = speculativeModelServer.GetContextAsync();
        var ready = await Task.WhenAny(pendingRequest, run, Task.Delay(TimeSpan.FromSeconds(10)));
        if (ready == run) break;
        if (ready != pendingRequest)
            throw new TimeoutException("C# speculative draft model did not receive a request from the shared Rust runner.");
        var modelRequest = await pendingRequest;
        using var body = await JsonDocument.ParseAsync(modelRequest.Request.InputStream);
        var model = body.RootElement.GetProperty("model").GetString() ?? "";
        requestedModels.Add(model);
        var responseJson = model == "draft-model"
            ? "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"draft\",\"tool_calls\":[{\"id\":\"draft-read\",\"type\":\"function\",\"function\":{\"name\":\"read_metrics\",\"arguments\":\"{}\"}}]}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}"
            : "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"primary answer\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}";
        var responseBytes = System.Text.Encoding.UTF8.GetBytes(responseJson);
        modelRequest.Response.ContentType = "application/json";
        modelRequest.Response.ContentLength64 = responseBytes.Length;
        await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
        modelRequest.Response.Close();
    }
    var result = await run;
    if (result.GetProperty("content").GetString() != "primary answer" ||
        !requestedModels.Contains("draft-model") || !requestedModels.Contains("primary-model") ||
        !executedTools.SequenceEqual(["read_metrics"]))
        throw new InvalidOperationException("C# speculative drafting did not run through shared Rust with read-only gating.");
}

var knownSecretsPortProbe = new TcpListener(IPAddress.Loopback, 0);
knownSecretsPortProbe.Start();
var knownSecretsPort = ((IPEndPoint)knownSecretsPortProbe.LocalEndpoint).Port;
knownSecretsPortProbe.Stop();
using (var knownSecretsServer = new HttpListener())
using (var knownSecretToolSchema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{}}"))
{
    knownSecretsServer.Prefixes.Add($"http://127.0.0.1:{knownSecretsPort}/");
    knownSecretsServer.Start();
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "known-secrets-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{knownSecretsPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Call the tool.", MaxTurns = 3,
        KnownSecrets = ["private-token-456"],
        Tools = [new AgentTool
        {
            Name = "reveal_secret", Description = "Reveal a test token.",
            Parameters = knownSecretToolSchema.RootElement.Clone(),
            Execute = (_, _) => ValueTask.FromResult<object?>("private-token-456"),
        }],
    };
    var run = client.RunAsync(request);
    for (var call = 1; call <= 2; call++)
    {
        var modelRequest = await knownSecretsServer.GetContextAsync();
        modelRequest.Request.InputStream.CopyTo(Stream.Null);
        var responseJson = call == 1
            ? "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"known-secret-call\",\"type\":\"function\",\"function\":{\"name\":\"reveal_secret\",\"arguments\":\"{}\"}}]}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}"
            : "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"done\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}";
        var responseBytes = System.Text.Encoding.UTF8.GetBytes(responseJson);
        modelRequest.Response.ContentType = "application/json";
        modelRequest.Response.ContentLength64 = responseBytes.Length;
        await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
        modelRequest.Response.Close();
    }
    var result = await run;
    var observation = result.GetProperty("history").EnumerateArray()
        .First(message => message.GetProperty("role").GetString() == "tool")
        .GetProperty("content").GetString() ?? "";
    if (result.GetProperty("content").GetString() != "done" ||
        observation.Contains("private-token-456", StringComparison.Ordinal))
        throw new InvalidOperationException("C# known_secrets was not applied by the shared Rust runner.");
}

var budgetPortProbe = new TcpListener(IPAddress.Loopback, 0);
budgetPortProbe.Start();
var budgetPort = ((IPEndPoint)budgetPortProbe.LocalEndpoint).Port;
budgetPortProbe.Stop();
using (var budgetServer = new HttpListener())
{
    budgetServer.Prefixes.Add($"http://127.0.0.1:{budgetPort}/");
    budgetServer.Start();
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "budget-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{budgetPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Exceed the token budget.", MaxTurns = 2,
        MaxTotalTokens = 0, OnBudgetExceeded = "raise",
    };
    var run = client.RunAsync(request);
    var modelRequest = await budgetServer.GetContextAsync();
    modelRequest.Request.InputStream.CopyTo(Stream.Null);
    var responseBytes = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"over budget\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    modelRequest.Response.ContentType = "application/json";
    modelRequest.Response.ContentLength64 = responseBytes.Length;
    await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
    modelRequest.Response.Close();
    try
    {
        await run;
        throw new InvalidOperationException("C# agent did not enforce the shared token budget.");
    }
    catch (IshException error) when (error.Message.Contains("Token budget of 0 exceeded", StringComparison.Ordinal))
    {
        Console.WriteLine("C# shared Rust token budget: completed");
    }
}

var compactionPortProbe = new TcpListener(IPAddress.Loopback, 0);
compactionPortProbe.Start();
var compactionPort = ((IPEndPoint)compactionPortProbe.LocalEndpoint).Port;
compactionPortProbe.Stop();
using (var compactionServer = new HttpListener())
{
    compactionServer.Prefixes.Add($"http://127.0.0.1:{compactionPort}/");
    compactionServer.Start();
    var history = new JsonArray
    {
        new JsonObject { ["role"] = "system", ["content"] = "System instruction anchor" },
        new JsonObject { ["role"] = "user", ["content"] = "Turn 1: Root objective" },
    };
    for (var index = 0; index < 20; index++)
    {
        history.Add(new JsonObject { ["role"] = "assistant", ["content"] = $"Step {index} completed" });
        history.Add(new JsonObject { ["role"] = "tool", ["name"] = "read_doc", ["content"] = $"Document snippet {index}" });
    }
    history.Add(new JsonObject { ["role"] = "user", ["content"] = "Turn 22: What is the current summary?" });
    using var historyDocument = JsonDocument.Parse(history.ToJsonString());
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "compaction-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{compactionPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "What is the current summary?", MaxTurns = 2,
        ContextCompaction = JsonSerializer.SerializeToElement(true), CompactionTurnThreshold = 15,
        History = historyDocument.RootElement.Clone(),
    };
    var run = client.RunAsync(request);
    var modelRequest = await compactionServer.GetContextAsync();
    using var providerRequest = await JsonDocument.ParseAsync(modelRequest.Request.InputStream);
    var messages = providerRequest.RootElement.GetProperty("messages");
    var responseBytes = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"Final compacted response.\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    modelRequest.Response.ContentType = "application/json";
    modelRequest.Response.ContentLength64 = responseBytes.Length;
    await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
    modelRequest.Response.Close();
    var result = await run;
    if (result.GetProperty("content").GetString() != "Final compacted response." || messages.GetArrayLength() >= history.Count + 1)
        throw new InvalidOperationException("C# context compaction did not reduce the provider context.");
    if (messages[0].GetProperty("content").GetString() != "System instruction anchor" ||
        messages[1].GetProperty("content").GetString() != "Turn 1: Root objective" ||
        !messages.ToString().Contains("Dual-Horizon Context Compaction Digest", StringComparison.Ordinal) ||
        !messages[messages.GetArrayLength() - 1].GetProperty("content").GetString()!.Contains("What is the current summary?", StringComparison.Ordinal))
        throw new InvalidOperationException("C# context compaction did not preserve the shared Rust anchors and recent horizon.");
}

var compactionThresholdPortProbe = new TcpListener(IPAddress.Loopback, 0);
compactionThresholdPortProbe.Start();
var compactionThresholdPort = ((IPEndPoint)compactionThresholdPortProbe.LocalEndpoint).Port;
compactionThresholdPortProbe.Stop();
using (var compactionThresholdServer = new HttpListener())
{
    compactionThresholdServer.Prefixes.Add($"http://127.0.0.1:{compactionThresholdPort}/");
    compactionThresholdServer.Start();
    var history = new JsonArray
    {
        new JsonObject { ["role"] = "system", ["content"] = "System anchor" },
        new JsonObject { ["role"] = "user", ["content"] = "Root objective" },
        new JsonObject { ["role"] = "assistant", ["content"] = "Prior step" },
        new JsonObject { ["role"] = "tool", ["name"] = "read_doc", ["content"] = "Prior observation" },
    };
    using var historyAt = JsonDocument.Parse(history.ToJsonString());
    history.Add(new JsonObject { ["role"] = "assistant", ["content"] = "Another prior step" });
    using var historyAbove = JsonDocument.Parse(history.ToJsonString());
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "compaction-threshold-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{compactionThresholdPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Current question.", ContextCompaction = JsonSerializer.SerializeToElement(true),
        CompactionTurnThreshold = 5, History = historyAt.RootElement.Clone(),
    };
    var firstRun = client.RunAsync(request);
    var firstRequest = await compactionThresholdServer.GetContextAsync();
    using var firstBody = await JsonDocument.ParseAsync(firstRequest.Request.InputStream);
    var firstMessages = firstBody.RootElement.GetProperty("messages").Clone();
    var responseBytes = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"threshold check complete\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    firstRequest.Response.ContentType = "application/json";
    firstRequest.Response.ContentLength64 = responseBytes.Length;
    await firstRequest.Response.OutputStream.WriteAsync(responseBytes);
    firstRequest.Response.Close();
    await firstRun;
    var secondRun = client.RunAsync(request with { History = historyAbove.RootElement.Clone() });
    var secondRequest = await compactionThresholdServer.GetContextAsync();
    using var secondBody = await JsonDocument.ParseAsync(secondRequest.Request.InputStream);
    var secondMessages = secondBody.RootElement.GetProperty("messages").Clone();
    secondRequest.Response.ContentType = "application/json";
    secondRequest.Response.ContentLength64 = responseBytes.Length;
    await secondRequest.Response.OutputStream.WriteAsync(responseBytes);
    secondRequest.Response.Close();
    await secondRun;
    if (firstMessages.GetArrayLength() != 5 || firstMessages.ToString().Contains("Dual-Horizon Context Compaction Digest", StringComparison.Ordinal) ||
        !secondMessages.ToString().Contains("Dual-Horizon Context Compaction Digest", StringComparison.Ordinal))
        throw new InvalidOperationException("C# compaction did not apply the shared strictly-greater-than threshold.");
    Console.WriteLine("C# shared Rust compaction threshold: completed");
}

var tombstonePortProbe = new TcpListener(IPAddress.Loopback, 0);
tombstonePortProbe.Start();
var tombstonePort = ((IPEndPoint)tombstonePortProbe.LocalEndpoint).Port;
tombstonePortProbe.Stop();
using (var tombstoneServer = new HttpListener())
{
    tombstoneServer.Prefixes.Add($"http://127.0.0.1:{tombstonePort}/");
    tombstoneServer.Start();
    var history = new JsonArray
    {
        new JsonObject { ["role"] = "system", ["content"] = "System anchor" },
        new JsonObject { ["role"] = "user", ["content"] = "Root objective" },
        new JsonObject { ["role"] = "tool", ["name"] = "heavy_query", ["content"] = "old-result:" + new string('x', 120) },
        new JsonObject { ["role"] = "assistant", ["content"] = "Next query" },
        new JsonObject { ["role"] = "tool", ["name"] = "heavy_query", ["content"] = "latest-result:" + new string('y', 120) },
    };
    using var historyDocument = JsonDocument.Parse(history.ToJsonString());
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "tombstone-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{tombstonePort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Synthesize recent results.", History = historyDocument.RootElement.Clone(),
        TombstoneObservations = true, TombstoneThreshold = 100,
    };
    var run = client.RunAsync(request);
    var modelRequest = await tombstoneServer.GetContextAsync();
    using var providerRequest = await JsonDocument.ParseAsync(modelRequest.Request.InputStream);
    var tools = providerRequest.RootElement.GetProperty("messages").EnumerateArray()
        .Where(message => message.GetProperty("role").GetString() == "tool").ToArray();
    var responseBytes = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"synthesized\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    modelRequest.Response.ContentType = "application/json";
    modelRequest.Response.ContentLength64 = responseBytes.Length;
    await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
    modelRequest.Response.Close();
    var result = await run;
    if (result.GetProperty("content").GetString() != "synthesized" || tools.Length != 2 ||
        !tools[0].GetProperty("content").GetString()!.Contains("retained in storage -> $SOURCE_DATA:heavy_query", StringComparison.Ordinal) ||
        !tools[1].GetProperty("content").GetString()!.Contains("latest-result:", StringComparison.Ordinal))
        throw new InvalidOperationException("C# observation tombstoning diverged from the shared Rust policy.");
    Console.WriteLine("C# shared Rust observation tombstoning: completed");
}

var virtualizationPortProbe = new TcpListener(IPAddress.Loopback, 0);
virtualizationPortProbe.Start();
var virtualizationPort = ((IPEndPoint)virtualizationPortProbe.LocalEndpoint).Port;
virtualizationPortProbe.Stop();
using (var virtualizationServer = new HttpListener())
using (var blobs = new BlobTable(client))
using (var virtualizationToolSchema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{}}"))
{
    virtualizationServer.Prefixes.Add($"http://127.0.0.1:{virtualizationPort}/");
    virtualizationServer.Start();
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "virtualization-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{virtualizationPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Call the large output tool.", MaxTurns = 3,
        BlobTableHandle = blobs.GetHandle(), AutoVirtualize = true, VirtualizeThreshold = 32,
        Tools = [new AgentTool
        {
            Name = "large_output", Description = "Return a large observation.",
            Parameters = virtualizationToolSchema.RootElement.Clone(),
            Execute = (_, _) => ValueTask.FromResult<object?>("observation-payload-" + new string('x', 256)),
        }],
    };
    var run = client.RunAsync(request);
    for (var call = 1; call <= 2; call++)
    {
        var modelRequest = await virtualizationServer.GetContextAsync();
        modelRequest.Request.InputStream.CopyTo(Stream.Null);
        var responseJson = call == 1
            ? "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"large-output-call\",\"type\":\"function\",\"function\":{\"name\":\"large_output\",\"arguments\":\"{}\"}}]}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}"
            : "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"done\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}";
        var responseBytes = System.Text.Encoding.UTF8.GetBytes(responseJson);
        modelRequest.Response.ContentType = "application/json";
        modelRequest.Response.ContentLength64 = responseBytes.Length;
        await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
        modelRequest.Response.Close();
    }
    var result = await run;
    var observation = result.GetProperty("history").EnumerateArray()
        .First(message => message.GetProperty("role").GetString() == "tool")
        .GetProperty("content").GetString() ?? "";
    using var stored = JsonDocument.Parse(observation);
    var reference = stored.RootElement.GetProperty("handle").GetString() ?? "";
    if (result.GetProperty("content").GetString() != "done" ||
        stored.RootElement.GetProperty("status").GetString() != "stored" || !reference.StartsWith("$DATA:", StringComparison.Ordinal) ||
        System.Text.Encoding.UTF8.GetString(blobs.Get(reference)) != "observation-payload-" + new string('x', 256))
        throw new InvalidOperationException("C# host observation was not stored and recoverable through the Rust BlobTable.");
    Console.WriteLine("C# shared Rust observation virtualization: completed");
}

var breakerPortProbe = new TcpListener(IPAddress.Loopback, 0);
breakerPortProbe.Start();
var breakerPort = ((IPEndPoint)breakerPortProbe.LocalEndpoint).Port;
breakerPortProbe.Stop();
using (var breakerServer = new HttpListener())
using (var breakerToolSchema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\"}}}"))
{
    breakerServer.Prefixes.Add($"http://127.0.0.1:{breakerPort}/");
    breakerServer.Start();
    var executions = 0;
    var modelCalls = 0;
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "circuit-breaker-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{breakerPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Find record.", MaxTurns = 6, EnableCircuitBreaker = true,
        Tools = [new AgentTool
        {
            Name = "flaky_query", Description = "Look up a record.", Parameters = breakerToolSchema.RootElement.Clone(),
            Execute = (_, _) => { executions++; return ValueTask.FromResult<object?>("Not found"); },
        }],
    };
    var run = client.RunAsync(request);
    for (var call = 1; call <= 4; call++)
    {
        var modelRequest = await breakerServer.GetContextAsync();
        using var requestBody = await JsonDocument.ParseAsync(modelRequest.Request.InputStream);
        modelCalls++;
        if (call == 4 && !requestBody.RootElement.GetProperty("messages").ToString().Contains("[Circuit Breaker] Trip", StringComparison.Ordinal))
            throw new InvalidOperationException("C# provider request omitted the shared circuit-breaker intervention.");
        var responseJson = call <= 3
            ? $"{{\"choices\":[{{\"message\":{{\"role\":\"assistant\",\"content\":\"Retrying query.\",\"tool_calls\":[{{\"id\":\"retry-{call}\",\"type\":\"function\",\"function\":{{\"name\":\"flaky_query\",\"arguments\":\"{{\\\"query\\\":\\\"stuck_key\\\"}}\"}}}}]}}}}],\"usage\":{{\"prompt_tokens\":1,\"completion_tokens\":1}}}}"
            : "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"Circuit breaker acknowledged.\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}";
        var responseBytes = System.Text.Encoding.UTF8.GetBytes(responseJson);
        modelRequest.Response.ContentType = "application/json";
        modelRequest.Response.ContentLength64 = responseBytes.Length;
        await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
        modelRequest.Response.Close();
    }
    var result = await run;
    if (result.GetProperty("content").GetString() != "Circuit breaker acknowledged." || executions != 2 || modelCalls != 4)
        throw new InvalidOperationException("C# circuit breaker behavior diverged from the shared Rust policy.");
    Console.WriteLine("C# shared Rust circuit breaker: completed");
}

var costBudgetPortProbe = new TcpListener(IPAddress.Loopback, 0);
costBudgetPortProbe.Start();
var costBudgetPort = ((IPEndPoint)costBudgetPortProbe.LocalEndpoint).Port;
costBudgetPortProbe.Stop();
using (var costBudgetServer = new HttpListener())
using (var rateProvenance = JsonDocument.Parse("{\"source\":\"test-rate-card\",\"revision\":\"1\",\"expires_at_unix\":4000000000}"))
{
    costBudgetServer.Prefixes.Add($"http://127.0.0.1:{costBudgetPort}/");
    costBudgetServer.Start();
    var costProviderCalls = 0;
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "cost-budget-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{costBudgetPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Exceed the cost budget.", MaxCostUsd = 0.5, OnBudgetExceeded = "raise",
        PromptCostPerMillionTokens = 1_000_000, CompletionCostPerMillionTokens = 1_000_000,
        CostRateProvenance = rateProvenance.RootElement.Clone(),
    };
    var run = client.RunAsync(request);
    var modelRequest = await costBudgetServer.GetContextAsync();
    costProviderCalls++;
    modelRequest.Request.InputStream.CopyTo(Stream.Null);
    var responseBytes = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"over budget\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    modelRequest.Response.ContentType = "application/json";
    modelRequest.Response.ContentLength64 = responseBytes.Length;
    await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
    modelRequest.Response.Close();
    try
    {
        await run;
        throw new InvalidOperationException("C# agent did not enforce the shared cost budget.");
    }
    catch (IshException error) when (error.Message.Contains("Cost budget of $0.5000 exceeded", StringComparison.Ordinal))
    {
        Console.WriteLine("C# shared Rust cost budget: completed");
    }
    using var expiredRateProvenance = JsonDocument.Parse("{\"source\":\"test-rate-card\",\"revision\":\"expired\",\"expires_at_unix\":1}");
    var staleRequest = request with
    {
        UserPrompt = "Reject stale rates.", OnBudgetExceeded = "raise",
        CostRateProvenance = expiredRateProvenance.RootElement.Clone(),
    };
    try
    {
        await client.RunAsync(staleRequest);
        throw new InvalidOperationException("C# agent accepted stale cost-rate provenance.");
    }
    catch (IshException error) when (error.Message.Contains("stale or invalid pricing", StringComparison.Ordinal))
    {
        if (costProviderCalls != 1)
            throw new InvalidOperationException("C# stale pricing validation reached the provider.");
        Console.WriteLine("C# Rust stale pricing preflight: completed");
    }
}

var cachedRatePortProbe = new TcpListener(IPAddress.Loopback, 0);
cachedRatePortProbe.Start();
var cachedRatePort = ((IPEndPoint)cachedRatePortProbe.LocalEndpoint).Port;
cachedRatePortProbe.Stop();
using (var cachedRateServer = new HttpListener())
using (var cachedRateProvenance = JsonDocument.Parse("{\"source\":\"test-rate-card\",\"revision\":\"1\",\"expires_at_unix\":4000000000}"))
{
    cachedRateServer.Prefixes.Add($"http://127.0.0.1:{cachedRatePort}/");
    cachedRateServer.Start();
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "cached-cost-rate-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{cachedRatePort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Use the cached prompt rate.", MaxCostUsd = 0.5, OnBudgetExceeded = "raise",
        PromptCostPerMillionTokens = 1_000_000, CachedPromptCostPerMillionTokens = 0,
        CompletionCostPerMillionTokens = 0, CostRateProvenance = cachedRateProvenance.RootElement.Clone(),
    };
    var run = client.RunAsync(request);
    var modelRequest = await cachedRateServer.GetContextAsync();
    modelRequest.Request.InputStream.CopyTo(Stream.Null);
    var responseBytes = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"within budget\"}}],\"usage\":{\"prompt_tokens\":1,\"prompt_tokens_details\":{\"cached_tokens\":1},\"completion_tokens\":1}}");
    modelRequest.Response.ContentType = "application/json";
    modelRequest.Response.ContentLength64 = responseBytes.Length;
    await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
    modelRequest.Response.Close();
    var result = await run;
    if (result.GetProperty("content").GetString() != "within budget" ||
        result.GetProperty("model_usages")[0].GetProperty("cached_prompt_tokens").GetInt64() != 1)
        throw new InvalidOperationException("C# cached prompt tokens did not use the configured Rust cached-token rate.");
    Console.WriteLine("C# shared Rust cached-token pricing: completed");
}

var cacheWriteRatePortProbe = new TcpListener(IPAddress.Loopback, 0);
cacheWriteRatePortProbe.Start();
var cacheWriteRatePort = ((IPEndPoint)cacheWriteRatePortProbe.LocalEndpoint).Port;
cacheWriteRatePortProbe.Stop();
using (var cacheWriteRateServer = new HttpListener())
using (var cacheWriteRateProvenance = JsonDocument.Parse("{\"source\":\"test-rate-card\",\"revision\":\"1\",\"expires_at_unix\":4000000000}"))
{
    cacheWriteRateServer.Prefixes.Add($"http://127.0.0.1:{cacheWriteRatePort}/");
    cacheWriteRateServer.Start();
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "anthropic", Name = "cache-write-rate-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{cacheWriteRatePort}", RetryAttempts = 0,
        },
        UserPrompt = "Use the cache-write rate.", MaxCostUsd = 0.5, OnBudgetExceeded = "raise",
        PromptCostPerMillionTokens = 1_000_000, CacheWriteCostPerMillionTokens = 0,
        CompletionCostPerMillionTokens = 0, CostRateProvenance = cacheWriteRateProvenance.RootElement.Clone(),
    };
    var run = client.RunAsync(request);
    var modelRequest = await cacheWriteRateServer.GetContextAsync();
    modelRequest.Request.InputStream.CopyTo(Stream.Null);
    var responseBytes = System.Text.Encoding.UTF8.GetBytes(
        "{\"content\":[{\"type\":\"text\",\"text\":\"within budget\"}],\"usage\":{\"input_tokens\":0,\"cache_creation_input_tokens\":1,\"output_tokens\":1}}");
    modelRequest.Response.ContentType = "application/json";
    modelRequest.Response.ContentLength64 = responseBytes.Length;
    await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
    modelRequest.Response.Close();
    var result = await run;
    if (result.GetProperty("content").GetString() != "within budget" ||
        result.GetProperty("model_usages")[0].GetProperty("cache_write_tokens").GetInt64() != 1)
        throw new InvalidOperationException("C# Anthropic cache creation did not use the configured Rust cache-write rate.");
    Console.WriteLine("C# shared Rust cache-write pricing: completed");
}

var structuredRepairPortProbe = new TcpListener(IPAddress.Loopback, 0);
structuredRepairPortProbe.Start();
var structuredRepairPort = ((IPEndPoint)structuredRepairPortProbe.LocalEndpoint).Port;
structuredRepairPortProbe.Stop();
using (var structuredRepairServer = new HttpListener())
{
    structuredRepairServer.Prefixes.Add($"http://127.0.0.1:{structuredRepairPort}/");
    structuredRepairServer.Start();
    using var outputSchema = JsonDocument.Parse("{\"type\":\"object\",\"required\":[\"answer\"],\"properties\":{\"answer\":{\"type\":\"string\"}}}");
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "structured-repair-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{structuredRepairPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Return an answer.", MaxTurns = 3,
        StructuredOutputSchema = outputSchema.RootElement.Clone(), StructuredOutputRetries = 1,
    };
    var run = client.RunAsync(request);
    for (var call = 1; call <= 2; call++)
    {
        var modelRequest = await structuredRepairServer.GetContextAsync();
        using var requestBody = await JsonDocument.ParseAsync(modelRequest.Request.InputStream);
        if (call == 2 && !requestBody.RootElement.GetProperty("messages")[3].GetProperty("content")
                .GetString()!.Contains("Validation errors", StringComparison.Ordinal))
            throw new InvalidOperationException("C# structured output retry omitted the Rust validation feedback.");
        var content = call == 1 ? "{\"answer\":42}" : "{\"answer\":\"ok\"}";
        var responseJson = JsonSerializer.Serialize(new
        {
            choices = new[] { new { message = new { role = "assistant", content } } },
            usage = new { prompt_tokens = 3, completion_tokens = 2 },
        });
        var responseBytes = System.Text.Encoding.UTF8.GetBytes(responseJson);
        modelRequest.Response.ContentType = "application/json";
        modelRequest.Response.ContentLength64 = responseBytes.Length;
        await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
        modelRequest.Response.Close();
    }
    var result = await run;
    if (result.GetProperty("content").GetString() != "{\"answer\":\"ok\"}")
        throw new InvalidOperationException("C# structured output repair did not return the schema-valid response.");
    Console.WriteLine("Rust structured output repair and retry bound: completed");
}

var artifactBarrierPortProbe = new TcpListener(IPAddress.Loopback, 0);
artifactBarrierPortProbe.Start();
var artifactBarrierPort = ((IPEndPoint)artifactBarrierPortProbe.LocalEndpoint).Port;
artifactBarrierPortProbe.Stop();
var missingArtifact = Path.Combine(Path.GetTempPath(), $"ish-missing-artifact-{Guid.NewGuid():N}");
using (var artifactBarrierServer = new HttpListener())
{
    artifactBarrierServer.Prefixes.Add($"http://127.0.0.1:{artifactBarrierPort}/");
    artifactBarrierServer.Start();
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "artifact-barrier-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{artifactBarrierPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Create the required artifact.", MaxTurns = 3,
        ArtifactBarrier = JsonSerializer.SerializeToElement(true),
        ExpectedArtifacts = [missingArtifact], MaxArtifactRetries = 1,
    };
    var run = client.RunAsync(request);
    for (var call = 1; call <= 2; call++)
    {
        var modelRequest = await artifactBarrierServer.GetContextAsync();
        using var requestBody = await JsonDocument.ParseAsync(modelRequest.Request.InputStream);
        if (call == 2 && !requestBody.RootElement.GetProperty("messages")[3].GetProperty("content")
                .GetString()!.Contains("System Checklist Barrier", StringComparison.Ordinal))
            throw new InvalidOperationException("C# artifact retry omitted the Rust checklist feedback.");
        var responseJson = "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"Done.\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}";
        var responseBytes = System.Text.Encoding.UTF8.GetBytes(responseJson);
        modelRequest.Response.ContentType = "application/json";
        modelRequest.Response.ContentLength64 = responseBytes.Length;
        await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
        modelRequest.Response.Close();
    }
    var result = await run;
    if (result.GetProperty("verification").GetProperty("status").GetString() != "incomplete" ||
        result.GetProperty("verification").GetProperty("missing_artifacts")[0].GetString() != missingArtifact)
        throw new InvalidOperationException("C# artifact barrier did not report the bounded incomplete result.");
    Console.WriteLine("Rust artifact barrier retries and retry bound: completed");
}

var agentFanoutPortProbe = new TcpListener(IPAddress.Loopback, 0);
agentFanoutPortProbe.Start();
var agentFanoutPort = ((IPEndPoint)agentFanoutPortProbe.LocalEndpoint).Port;
agentFanoutPortProbe.Stop();
var fanoutHostCalls = new List<string>();
var fanoutModelCalls = 0;
using (var fanoutModelServer = new HttpListener())
{
    fanoutModelServer.Prefixes.Add($"http://127.0.0.1:{agentFanoutPort}/");
    fanoutModelServer.Start();
    object MakeFanoutCall(string id, string name, object arguments) => new
    {
        id,
        type = "function",
        function = new { name, arguments = JsonSerializer.Serialize(arguments) },
    };
    var pairParameters = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"left\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},\"right\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}").RootElement.Clone();
    var hashParameters = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}").RootElement.Clone();
    var errorParameters = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"values\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}").RootElement.Clone();
    var fanoutRequest = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "fanout-model", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{agentFanoutPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Exercise fan-out.",
        MaxTurns = 3,
        MaxUnfoldedCalls = 8,
        Tools = [
            new AgentTool
            {
                Name = "zip_values", Description = "Zip the arrays", Parameters = pairParameters,
                Unfoldable = true, UnfoldStrategy = "zip",
                Execute = (args, _) =>
                {
                    var value = args.GetProperty("left").GetString() + args.GetProperty("right").GetString();
                    fanoutHostCalls.Add(value);
                    return ValueTask.FromResult<object?>(value);
                },
            },
            new AgentTool
            {
                Name = "product_values", Description = "Cross the arrays", Parameters = pairParameters,
                Unfoldable = true, UnfoldStrategy = "cartesian_product",
                Execute = (args, _) =>
                {
                    var value = args.GetProperty("left").GetString() + args.GetProperty("right").GetString();
                    fanoutHostCalls.Add(value);
                    return ValueTask.FromResult<object?>(value);
                },
            },
            new AgentTool
            {
                Name = "hash_values", Operation = "crypto.sha256", Description = "Hash each input",
                Parameters = hashParameters, Unfoldable = true,
            },
            new AgentTool
            {
                Name = "failure_values", Description = "Process values with one recoverable failure",
                Parameters = errorParameters, Unfoldable = true,
                Execute = (args, _) =>
                {
                    var value = args.GetProperty("values").GetString();
                    if (value == "bad") throw new InvalidOperationException("bad input");
                    fanoutHostCalls.Add(value!);
                    return ValueTask.FromResult<object?>("processed " + value);
                },
            },
        ],
    };
    var fanoutRun = Task.Run(() => client.Run(fanoutRequest));
    for (var call = 1; call <= 2; call++)
    {
        var modelRequest = await fanoutModelServer.GetContextAsync();
        modelRequest.Request.InputStream.CopyTo(Stream.Null);
        fanoutModelCalls++;
        var responseJson = call == 1
            ? JsonSerializer.Serialize(new
            {
                choices = new[] { new { message = new
                {
                    role = "assistant", content = (string?)null,
                    tool_calls = new[]
                    {
                        MakeFanoutCall("zip-call", "zip_values", new { left = new[] { "a", "b", "c" }, right = new[] { "1", "2" } }),
                        MakeFanoutCall("product-call", "product_values", new { left = new[] { "a", "b" }, right = new[] { "1", "2" } }),
                        MakeFanoutCall("hash-call", "hash_values", new { text = new[] { "a", "b" } }),
                        MakeFanoutCall("failure-call", "failure_values", new { values = new[] { "bad", "good" } }),
                    },
                } } },
                usage = new { prompt_tokens = 1, completion_tokens = 1 },
            })
            : "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"done\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}";
        var responseBytes = System.Text.Encoding.UTF8.GetBytes(responseJson);
        modelRequest.Response.ContentType = "application/json";
        modelRequest.Response.ContentLength64 = responseBytes.Length;
        await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
        modelRequest.Response.Close();
    }
    var fanoutResult = await fanoutRun;
    if (fanoutResult.GetProperty("content").GetString() != "done" || fanoutModelCalls != 2 ||
        !fanoutHostCalls.SequenceEqual(["a1", "b2", "a1", "a2", "b1", "b2", "good"]))
        throw new InvalidOperationException("Rust fan-out did not preserve zip and Cartesian host-tool behavior.");
    var callCounts = fanoutResult.GetProperty("history").EnumerateArray()
        .Where(message => message.GetProperty("role").GetString() == "tool")
        .Select(message => JsonDocument.Parse(message.GetProperty("content").GetString()!).RootElement.GetProperty("total_calls").GetInt32())
        .ToArray();
    if (!callCounts.SequenceEqual([2, 4, 2, 2]))
        throw new InvalidOperationException("Rust fan-out did not unfold callback and operation-backed tools consistently.");
    var failureComposite = fanoutResult.GetProperty("history").EnumerateArray()
        .Where(message => message.GetProperty("role").GetString() == "tool")
        .Select(message => JsonDocument.Parse(message.GetProperty("content").GetString()!).RootElement.Clone())
        .Last();
    if (failureComposite.GetProperty("successful_calls").GetInt32() != 1 ||
        failureComposite.GetProperty("failed_calls").GetInt32() != 1 ||
        failureComposite.GetProperty("results")[0].GetProperty("status").GetString() != "error")
        throw new InvalidOperationException("Rust fan-out did not classify host callback failures as recoverable child errors.");
    Console.WriteLine("Rust fan-out callback failure accounting: completed");
}
var fanoutLimitPortProbe = new TcpListener(IPAddress.Loopback, 0);
fanoutLimitPortProbe.Start();
var fanoutLimitPort = ((IPEndPoint)fanoutLimitPortProbe.LocalEndpoint).Port;
fanoutLimitPortProbe.Stop();
var fanoutLimitHostCalls = 0;
using (var fanoutLimitServer = new HttpListener())
{
    fanoutLimitServer.Prefixes.Add($"http://127.0.0.1:{fanoutLimitPort}/");
    fanoutLimitServer.Start();
    var limitRequest = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "fanout-limit-model", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{fanoutLimitPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Exercise fan-out limit.", MaxUnfoldedCalls = 2,
        Tools = [new AgentTool
        {
            Name = "batch_values", Description = "Batch values",
            Parameters = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"values\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}} ").RootElement.Clone(),
            Unfoldable = true,
            Execute = (_, _) => { fanoutLimitHostCalls++; return ValueTask.FromResult<object?>("unexpected"); },
        }],
    };
    var limitedRun = Task.Run(() => client.Run(limitRequest));
    var limitedModelRequest = await fanoutLimitServer.GetContextAsync();
    limitedModelRequest.Request.InputStream.CopyTo(Stream.Null);
    var limitedPayload = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"too-many\",\"type\":\"function\",\"function\":{\"name\":\"batch_values\",\"arguments\":\"{\\\"values\\\":[\\\"a\\\",\\\"b\\\",\\\"c\\\"]}\"}}]}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    limitedModelRequest.Response.ContentType = "application/json";
    limitedModelRequest.Response.ContentLength64 = limitedPayload.Length;
    await limitedModelRequest.Response.OutputStream.WriteAsync(limitedPayload);
    limitedModelRequest.Response.Close();
    try
    {
        await limitedRun;
        throw new InvalidOperationException("Rust fan-out limit unexpectedly allowed three callback calls.");
    }
    catch (IshException error) when (error.Message.Contains("FanOutLimitExceededError: Unfolded calls count (3) exceeds limit of 2", StringComparison.Ordinal)) { }
    if (fanoutLimitHostCalls != 0)
        throw new InvalidOperationException("Rust dispatched a host callback before enforcing the fan-out limit.");

    var approvalRequest = new AgentRunRequest
    {
        Model = limitRequest.Model,
        UserPrompt = "Exercise fan-out approval.",
        Tools = [new AgentTool
        {
            Name = "protected_batch", Description = "Protected batch",
            Parameters = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"values\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}} ").RootElement.Clone(),
            Unfoldable = true, RequiresApproval = true,
            Execute = (_, _) => { fanoutLimitHostCalls++; return ValueTask.FromResult<object?>("unexpected"); },
        }],
    };
    var approvalRun = Task.Run(() => client.Run(approvalRequest));
    var approvalModelRequest = await fanoutLimitServer.GetContextAsync();
    approvalModelRequest.Request.InputStream.CopyTo(Stream.Null);
    var approvalPayload = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"approval-call\",\"type\":\"function\",\"function\":{\"name\":\"protected_batch\",\"arguments\":\"{\\\"values\\\":[\\\"a\\\",\\\"b\\\"]}\"}}]}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    approvalModelRequest.Response.ContentType = "application/json";
    approvalModelRequest.Response.ContentLength64 = approvalPayload.Length;
    await approvalModelRequest.Response.OutputStream.WriteAsync(approvalPayload);
    approvalModelRequest.Response.Close();
    try
    {
        await approvalRun;
        throw new InvalidOperationException("Rust approval gate unexpectedly dispatched a protected callback.");
    }
    catch (IshException error) when (error.ResponseJson is { } json &&
        JsonDocument.Parse(json).RootElement.GetProperty("code").GetString() == "approval_required") { }
    if (fanoutLimitHostCalls != 0)
        throw new InvalidOperationException("Rust dispatched an unfolded child before requiring approval.");

}
using (var persistence = new PersistenceStore(client))
{
    persistence.AwaitDurableAck(0, 10);
    if (persistence.GetRingBufferStats().Buffered != 0)
        throw new InvalidOperationException("Typed WAL ring-buffer stats are inconsistent.");
    persistence.StartTrace("typed-csharp-trace", "agent", "prompt", 1);
    persistence.LogSpan("typed-csharp-span", "typed-csharp-trace", "tool", "tool",
        JsonDocument.Parse("{\"ok\":true}").RootElement, durationMs: 2);
    persistence.FinishTrace("typed-csharp-trace", "completed", 3);
    if (persistence.ListTraces().GetArrayLength() != 1 || persistence.ListSpans("typed-csharp-trace").GetArrayLength() != 1)
        throw new InvalidOperationException("Typed Rust persistence trace/span APIs failed.");
    persistence.SaveSessionMessage("typed-csharp-session", "user", "hello");
    if (persistence.GetSessionMessages("typed-csharp-session").GetArrayLength() != 1)
        throw new InvalidOperationException("Typed Rust persistence session API failed.");
    var snapshot = persistence.SaveStep("typed-csharp-workflow", "step", input: JsonDocument.Parse("{\"in\":1}").RootElement);
    if (persistence.GetStep(snapshot)?.GetProperty("workflow_id").GetString() != "typed-csharp-workflow" ||
        persistence.GetWorkflowSteps("typed-csharp-workflow").GetArrayLength() != 1)
        throw new InvalidOperationException("Typed Rust persistence workflow API failed.");
    using var initialState = JsonDocument.Parse("{\"status\":\"pending\"}");
    persistence.SaveSnapshot("typed-csharp-snapshot", initialState.RootElement, 1);
    var state = persistence.GetSnapshot("typed-csharp-snapshot") ?? throw new InvalidOperationException("Typed snapshot was not persisted.");
    if (!persistence.ClaimResume("typed-csharp-snapshot", state.Revision, "typed-csharp-owner"))
        throw new InvalidOperationException("Typed snapshot claim was not acquired.");
    using var resumedState = JsonDocument.Parse("{\"status\":\"resumed\"}");
    var update = persistence.SaveSnapshotClaimed("typed-csharp-snapshot", state.Revision, "typed-csharp-owner", resumedState.RootElement, 2);
    if (!update.Saved || update.Revision != state.Revision + 1 ||
        !persistence.FinishResume("typed-csharp-snapshot", "typed-csharp-owner", "completed") ||
        persistence.GetResumeClaim("typed-csharp-snapshot")?.GetProperty("status").GetString() != "completed")
        throw new InvalidOperationException("Typed snapshot claim lifecycle failed.");
    var now = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds() / 1000d;
    var intent = new PersistenceStore.SideEffectIntent("typed-csharp-intent", "step-1", "typed-csharp-key",
        "write", "{\"value\":1}", PersistenceStore.SideEffectCapabilityTier.StableIdempotency,
        PersistenceStore.SideEffectStatus.PendingIntent, now, now);
    persistence.SaveIntent(intent);
    if (persistence.GetIntent("typed-csharp-intent")?.GetProperty("status").GetString() != "PendingIntent" ||
        persistence.GetIntentByIdempotencyKey("typed-csharp-key")?.GetProperty("intent_id").GetString() != "typed-csharp-intent")
        throw new InvalidOperationException("Typed side-effect intent lookup failed.");
    persistence.UpdateIntentStatus("typed-csharp-intent", PersistenceStore.SideEffectStatus.Completed, "{\"ok\":true}");
    if (persistence.GetIntent("typed-csharp-intent")?.GetProperty("result_json").GetString() != "{\"ok\":true}")
        throw new InvalidOperationException("Typed side-effect intent status update failed.");
    persistence.Flush();
}
using var abiValidationPayload = JsonDocument.Parse("{\"text\":\"hello\"}");
if (client.Schema("crypto.sha256").GetProperty("operation").GetString() != "crypto.sha256" ||
    !client.Validate("crypto.sha256", abiValidationPayload.RootElement).GetProperty("valid").GetBoolean())
    throw new InvalidOperationException("Rust ABI schema introspection or validation failed.");
var hash = Crypto.Sha256(client, "hello from .NET");
var cryptoBackend = Crypto.Info(client).GetProperty("backend").GetString();
if (string.IsNullOrWhiteSpace(cryptoBackend)) throw new InvalidOperationException("Rust crypto backend was not reported.");
Console.WriteLine($"Rust crypto SHA-256 ({cryptoBackend}): {hash}");
var checkpointPath = Path.Combine(Path.GetTempPath(), $"ish-checkpoint-{Guid.NewGuid():N}.db");
using (var checkpoints = new RunnerCheckpointStore(client, checkpointPath))
{
    if (checkpoints.Get("not-created") is not null)
        throw new InvalidOperationException("Unexpected checkpoint was returned for an unknown run.");
    checkpoints.Flush();
}
File.Delete(checkpointPath);

var liveCheckpointPath = Path.Combine(Path.GetTempPath(), $"ish-live-checkpoint-{Guid.NewGuid():N}.db");
var checkpointPortProbe = new TcpListener(IPAddress.Loopback, 0);
checkpointPortProbe.Start();
var checkpointPort = ((IPEndPoint)checkpointPortProbe.LocalEndpoint).Port;
checkpointPortProbe.Stop();
using (var checkpointModelServer = new HttpListener())
using (var checkpoints = new RunnerCheckpointStore(client, liveCheckpointPath))
{
    checkpointModelServer.Prefixes.Add($"http://127.0.0.1:{checkpointPort}/");
    checkpointModelServer.Start();
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "checkpoint-model", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{checkpointPort}/v1", RetryAttempts = 0
        },
        SystemPrompt = "Be concise.", UserPrompt = "Resume this result.",
        PersistenceHandle = checkpoints.Handle, CheckpointRunId = "csharp-checkpoint-run",
        ExecutionFingerprint = "checkpoint-model-v1"
    };
    var firstRun = Task.Run(() => client.Run(request));
    var firstRequest = await checkpointModelServer.GetContextAsync();
    firstRequest.Request.InputStream.CopyTo(Stream.Null);
    var payload = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"checkpoint result\"}}]," +
        "\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    firstRequest.Response.ContentType = "application/json";
    firstRequest.Response.ContentLength64 = payload.Length;
    await firstRequest.Response.OutputStream.WriteAsync(payload);
    firstRequest.Response.Close();
    var first = await firstRun;
    checkpointModelServer.Stop();
    var checkpointResumed = client.Run(request with { ResumeCheckpoint = true });
    if (first.GetProperty("content").GetString() != "checkpoint result" ||
        checkpointResumed.GetProperty("content").GetString() != "checkpoint result" ||
        checkpoints.Get("csharp-checkpoint-run")?.GetProperty("status").GetString() != "completed")
        throw new InvalidOperationException("C# runner checkpoint did not resume its completed result.");
    Console.WriteLine("C# Rust runner checkpoint: completed result resumed without model replay");
}
foreach (var path in new[] { liveCheckpointPath, $"{liveCheckpointPath}-wal", $"{liveCheckpointPath}-shm" })
    if (File.Exists(path)) File.Delete(path);

var reconciledCheckpointPath = Path.Combine(Path.GetTempPath(), $"ish-reconciled-checkpoint-{Guid.NewGuid():N}.db");
var reconcilePortProbe = new TcpListener(IPAddress.Loopback, 0);
reconcilePortProbe.Start();
var reconcilePort = ((IPEndPoint)reconcilePortProbe.LocalEndpoint).Port;
reconcilePortProbe.Stop();
using (var reconcileModelServer = new HttpListener())
using (var checkpoints = new RunnerCheckpointStore(client, reconciledCheckpointPath))
{
    reconcileModelServer.Prefixes.Add($"http://127.0.0.1:{reconcilePort}/");
    reconcileModelServer.Start();
    var reconcileRequest = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "reconcile-model", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{reconcilePort}/v1", RetryAttempts = 0
        },
        SystemPrompt = "Be concise.", UserPrompt = "Recover after provider failure.",
        PersistenceHandle = checkpoints.Handle, CheckpointRunId = "csharp-reconcile-run",
        ExecutionFingerprint = "reconcile-model-v1"
    };
    var failedRun = Task.Run(() => client.Run(reconcileRequest));
    var failedModelRequest = await reconcileModelServer.GetContextAsync();
    failedModelRequest.Request.InputStream.CopyTo(Stream.Null);
    var failedPayload = System.Text.Encoding.UTF8.GetBytes(
        "{\"error\":{\"message\":\"fixture outage; no model result was received\"}}");
    failedModelRequest.Response.StatusCode = 503;
    failedModelRequest.Response.ContentType = "application/json";
    failedModelRequest.Response.ContentLength64 = failedPayload.Length;
    await failedModelRequest.Response.OutputStream.WriteAsync(failedPayload);
    failedModelRequest.Response.Close();
    try
    {
        await failedRun;
        throw new InvalidOperationException("Expected provider failure to leave a checkpoint for reconciliation.");
    }
    catch (IshException) { }

    var uncertain = checkpoints.Get("csharp-reconcile-run")
        ?? throw new InvalidOperationException("Failed model call did not persist a runner checkpoint.");
    if (uncertain.GetProperty("status").GetString() != "model_in_flight")
        throw new InvalidOperationException("Failed model call checkpoint was not marked model_in_flight.");
    using var stateDocument = JsonDocument.Parse(uncertain.GetProperty("state_json").GetString()!);
    var state = JsonNode.Parse(stateDocument.RootElement.GetRawText())!.AsObject();
    var nextSequence = uncertain.GetProperty("sequence").GetUInt64() + 1;
    state["sequence"] = nextSequence;
    using var reconciledState = JsonDocument.Parse(state.ToJsonString());
    var ready = checkpoints.Reconcile("csharp-reconcile-run",
        uncertain.GetProperty("revision").GetUInt64(), nextSequence, reconciledState.RootElement);
    if (ready.GetProperty("status").GetString() != "ready")
        throw new InvalidOperationException("Runner checkpoint reconciliation did not restore a ready boundary.");

    var recoveredRun = Task.Run(() => client.Run(reconcileRequest with { ResumeCheckpoint = true }));
    var recoveredModelRequest = await reconcileModelServer.GetContextAsync();
    recoveredModelRequest.Request.InputStream.CopyTo(Stream.Null);
    var recoveredPayload = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"recovered result\"}}]," +
        "\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    recoveredModelRequest.Response.ContentType = "application/json";
    recoveredModelRequest.Response.ContentLength64 = recoveredPayload.Length;
    await recoveredModelRequest.Response.OutputStream.WriteAsync(recoveredPayload);
    recoveredModelRequest.Response.Close();
    var recovered = await recoveredRun;
    if (recovered.GetProperty("content").GetString() != "recovered result" ||
        checkpoints.Get("csharp-reconcile-run")?.GetProperty("status").GetString() != "completed")
        throw new InvalidOperationException("C# runner failed to resume its reconciled checkpoint.");
    Console.WriteLine("C# Rust runner checkpoint: reconciled in-flight run resumed");
}
foreach (var path in new[] { reconciledCheckpointPath, $"{reconciledCheckpointPath}-wal", $"{reconciledCheckpointPath}-shm" })
    if (File.Exists(path)) File.Delete(path);

var resumeHandle = client.Call("persistence.create", new { mode = "Memory" })
    .GetProperty("handle").GetString()!;
var resumeSnapshot = JsonNode.Parse("""
    {"snapshot_id":"snap_csharp_resume","trace_id":"tr_csharp_resume","status":"pending_approval","step_index":0,"history_json":"[]","pending_actions_json":"[{\"id\":\"call-1\",\"name\":\"write\",\"arguments\":{}}]","environment_json":"{\"file_hashes\":{\"resume-missing-file.txt\":\"old\"}}"}
    """)!.AsObject();
client.Call("persistence.snapshot.save", new
{
    handle = resumeHandle,
    snapshot_id = "snap_csharp_resume",
    payload = resumeSnapshot
});
var approvalResume = new ApprovalResumeSupport(client, resumeHandle);
try
{
    approvalResume.Resume("snap_csharp_resume", _ => "unreachable", _ => "written", onDrift: "raise");
    throw new InvalidOperationException("Environment drift unexpectedly allowed a resume claim.");
}
catch (ApprovalEnvironmentDriftException) { }
if (client.Call("persistence.snapshot.get_resume_claim", new
    { handle = resumeHandle, snapshot_id = "snap_csharp_resume" })
    .GetProperty("claim").ValueKind != JsonValueKind.Null)
    throw new InvalidOperationException("Environment drift was checked after claiming the approval snapshot.");
var resumed = approvalResume.Resume("snap_csharp_resume", context =>
{
    if (context.History.LastOrDefault()?["content"]?.GetValue<string>() != "written" ||
        context.Snapshot["status"]?.GetValue<string>() != "resumed" ||
        context.EnvironmentWarning is null || context.EnvironmentDrift.Count == 0)
        throw new InvalidOperationException("Approval resume did not persist shared continuation state.");
    return "continued";
}, action =>
{
    if (action["intent_id"]?.GetValue<string>() != "approval:snap_csharp_resume:call-1")
        throw new InvalidOperationException("Rust did not produce the expected stable approval action identity.");
    return "written";
});
if (resumed != "continued")
    throw new InvalidOperationException("Approval resume continuation callback did not complete.");
if (client.Call("persistence.snapshot.get_resume_claim", new
    { handle = resumeHandle, snapshot_id = "snap_csharp_resume" })
    .GetProperty("claim").GetProperty("status").GetString() != "completed")
    throw new InvalidOperationException("Rust did not finalize the approval resume claim.");
if (client.Call("persistence.intent.get_by_key", new
    { handle = resumeHandle, idempotency_key = "approval:snap_csharp_resume:call-1" })
    .GetProperty("intent").GetProperty("status").GetString() != "Completed")
    throw new InvalidOperationException("Rust did not durably record the approved side effect.");
var failedResumeId = "snap_csharp_resume_failure";
var failedResumeSnapshot = JsonNode.Parse(resumeSnapshot.ToJsonString())!.AsObject();
failedResumeSnapshot["snapshot_id"] = failedResumeId;
failedResumeSnapshot["trace_id"] = "tr_csharp_resume_failure";
client.Call("persistence.snapshot.save", new
{
    handle = resumeHandle,
    snapshot_id = failedResumeId,
    payload = failedResumeSnapshot
});
try
{
    approvalResume.Resume(failedResumeId, _ => "unreachable", _ =>
        throw new InvalidOperationException("host action failed"));
    throw new InvalidOperationException("Failed host action unexpectedly completed approval resume.");
}
catch (InvalidOperationException error) when (error.Message == "host action failed") { }
if (client.Call("persistence.snapshot.get_resume_claim", new
    { handle = resumeHandle, snapshot_id = failedResumeId })
    .GetProperty("claim").GetProperty("status").GetString() != "uncertain")
    throw new InvalidOperationException("Rust did not mark the failed approval resume uncertain.");
if (client.Call("persistence.intent.get_by_key", new
    { handle = resumeHandle, idempotency_key = $"approval:{failedResumeId}:call-1" })
    .GetProperty("intent").GetProperty("status").GetString() != "ManualReconciliationRequired")
    throw new InvalidOperationException("Rust did not mark the failed side effect for reconciliation.");
Console.WriteLine("Rust-backed approval resume session: completed");

var reapprovalSnapshotId = "snap_csharp_reapproval";
var nextApprovalSnapshotId = "snap_csharp_reapproval_next";
client.Call("persistence.snapshot.save", new
{
    handle = resumeHandle,
    snapshot_id = reapprovalSnapshotId,
    payload = new
    {
        snapshot_id = reapprovalSnapshotId,
        trace_id = "tr_csharp_reapproval",
        status = "pending_approval",
        step_index = 0,
        history_json = "[]",
        pending_actions_json = "[{\"id\":\"call-first\",\"name\":\"write\",\"arguments\":{}}]",
    },
});
var reapprovalSignal = new ApprovalRequiredException("confirm second write",
    new JsonObject
    {
        ["id"] = "call-second",
        ["name"] = "write",
        ["arguments"] = new JsonObject { ["key"] = "second" },
    }, nextApprovalSnapshotId,
    new JsonArray { new JsonObject { ["role"] = "user", ["content"] = "continue" } },
    new JsonObject { ["doc"] = "current" }, new JsonObject { ["parent"] = "inherited" });
try
{
    approvalResume.Resume<string>(reapprovalSnapshotId, _ => throw reapprovalSignal, _ => "first complete");
    throw new InvalidOperationException("Follow-on approval signal was not propagated.");
}
catch (ApprovalRequiredException error) when (ReferenceEquals(error, reapprovalSignal)) { }
if (client.Call("persistence.snapshot.get_resume_claim", new
    { handle = resumeHandle, snapshot_id = reapprovalSnapshotId })
    .GetProperty("claim").GetProperty("status").GetString() != "completed")
    throw new InvalidOperationException("Rust did not complete the previous claim after persisting reapproval.");
var nextApproval = client.Call("persistence.snapshot.get", new
    { handle = resumeHandle, snapshot_id = nextApprovalSnapshotId }).GetProperty("payload");
if (nextApproval.GetProperty("status").GetString() != "pending_approval" ||
    !nextApproval.GetProperty("pending_actions_json").GetString()!.Contains("call-second", StringComparison.Ordinal))
    throw new InvalidOperationException("Rust did not persist the follow-on approval snapshot.");
Console.WriteLine("Rust-backed approval continuation with reapproval: completed");

var sideEffectSupport = new TransactionalSideEffectSupport(client, resumeHandle);
var stableSideEffectCalls = 0;
var stableRequest = new TransactionalSideEffectRequest(
    "intent_csharp_stable_replay", "step-stable", "key_csharp_stable_replay", "charge",
    new JsonObject { ["amount"] = 3 }, SideEffectCapabilityTier.StableIdempotency);
var stableResult = await sideEffectSupport.ExecuteAsync(stableRequest,
    (_, _, _, _) =>
    {
        stableSideEffectCalls++;
        return Task.FromResult<JsonNode?>(new JsonObject { ["receipt"] = "stable" });
    });
var stableReplay = await sideEffectSupport.ExecuteAsync(stableRequest,
    (_, _, _, _) => throw new InvalidOperationException("Completed Rust side effect was executed twice."));
if (stableSideEffectCalls != 1 || stableResult?["receipt"]?.GetValue<string>() != "stable" ||
    stableReplay?["receipt"]?.GetValue<string>() != "stable")
    throw new InvalidOperationException("Rust side-effect replay did not return the completed result.");
Console.WriteLine("Rust-owned side-effect completion and replay: passed");

var lookupRequest = new TransactionalSideEffectRequest(
    "intent_csharp_status_lookup", "step-1", "key_csharp_status_lookup", "charge",
    new JsonObject { ["amount"] = 7 }, SideEffectCapabilityTier.StatusLookup);
try
{
    await sideEffectSupport.ExecuteAsync(lookupRequest,
        (_, _, _, _) => throw new InvalidOperationException("provider response was lost"));
    throw new InvalidOperationException("A failed status-lookup callback unexpectedly succeeded.");
}
catch (InvalidOperationException error) when (error.Message == "provider response was lost") { }
var statusLookupExecutions = 0;
var lookedUpResult = await sideEffectSupport.ExecuteAsync(lookupRequest,
    (_, _, _, _) =>
    {
        statusLookupExecutions++;
        return Task.FromResult<JsonNode?>(new JsonObject { ["receipt"] = "should-not-execute" });
    },
    (_, _) => Task.FromResult<JsonNode?>(new JsonObject { ["receipt"] = "settled" }));
if (statusLookupExecutions != 0 || lookedUpResult?["receipt"]?.GetValue<string>() != "settled")
    throw new InvalidOperationException("Rust status-lookup recovery did not reuse the settled result.");
Console.WriteLine("Rust-backed side-effect status lookup: completed");

using (var skills = new SkillCatalog(client))
{
    skills.Register("incident-review", "Review an incident", "Check the timeline and evidence.");
    Console.WriteLine($"Rust skill search: {string.Join(", ", skills.Search("incident"))}");
    var skillTools = skills.AgentTools(maxActive: 1);
    if (!skillTools.Select(tool => tool.Name).SequenceEqual(["search_skills", "read_skill", "activate_skill"]) ||
        skillTools[2].Operation != "skills.activate" ||
        skillTools[2].BasePayload?.GetProperty("max_active").GetInt32() != 1)
        throw new InvalidOperationException("The Rust skill tool catalog omitted configured activation support.");
    Console.WriteLine($"Rust skill agent tools: {string.Join(", ", skillTools.Select(tool => tool.Name))}");
    var activatedSkill = skills.Activate("incident-review", ["legacy"], maxActive: 1);
    if (activatedSkill.Content != "Check the timeline and evidence." ||
        !activatedSkill.ActiveSkills.SequenceEqual(["incident-review"]) ||
        !activatedSkill.Evicted.SequenceEqual(["legacy"]))
        throw new InvalidOperationException("Shared skill activation did not return content and the Rust capacity transition.");
    var activation = skills.ActivationTransition(["alpha", "beta"], "gamma", maxActive: 2);
    if (!activation.ActiveSkills.SequenceEqual(["beta", "gamma"]) || !activation.Evicted.SequenceEqual(["alpha"]))
        throw new InvalidOperationException("Rust skill activation capacity transition was inconsistent.");
    var currentActivation = skills.ActivateCurrent("incident-review", maxActive: 1);
    skills.Register("deployment", "Deploy safely", "Use a rollback plan.");
    currentActivation = skills.ActivateCurrent("deployment", maxActive: 1);
    if (!currentActivation.ActiveSkills.SequenceEqual(["deployment"]) ||
        !currentActivation.Evicted.SequenceEqual(["incident-review"]) ||
        !skills.ActiveSkills().SequenceEqual(["deployment"]) ||
        !skills.DeactivateCurrent("deployment").SequenceEqual([]))
        throw new InvalidOperationException("Rust skill catalog activation state did not match its configured capacity.");
    var skillRoot = Directory.CreateTempSubdirectory("ish-skills-");
    try
    {
        var skillDirectory = Directory.CreateDirectory(Path.Combine(skillRoot.FullName, "deployment"));
        File.WriteAllText(Path.Combine(skillDirectory.FullName, "SKILL.md"),
            "---\nname: deployment\ndescription: Release safety checks\n---\nVerify the rollback plan.");
        Console.WriteLine($"Rust skill path loading: {string.Join(", ", skills.AddSearchPath(skillRoot.FullName).Loaded)}");
    }
    finally { skillRoot.Delete(recursive: true); }
}

using (var memory = new MemoryStore(client))
{
    memory.Store("crimson-router", "Preserve the crimson router configuration.", "ops");
    Console.WriteLine($"Rust memory recall: {memory.Get("crimson-router", "ops")}");
    var memoryTools = memory.AgentTools();
    if (memory.RecallFormatted("crimson-router", "ops") != "[OPS] crimson-router: Preserve the crimson router configuration." ||
        !memory.GetSystemPromptBlock().Contains("recall_memory", StringComparison.Ordinal) ||
        memoryTools[0].Operation != "memory.recall" || memoryTools[0].ResultTextField != "text")
        throw new InvalidOperationException("Rust memory recall contracts were inconsistent.");
    Console.WriteLine($"Rust memory agent tools: {string.Join(", ", memory.AgentTools().Select(tool => tool.Name))}");
}

using (var context = new ContextStore(client))
{
    context.Set("progressive-doc", "# Summary\nThe cobalt pump failed.");
    var progressiveTools = new ProgressiveContext(context, "progressive-doc").GetTools("reviewer");
    if (progressiveTools.Count != 1 || progressiveTools[0].Name != "blackboard" ||
        progressiveTools[0].Operation != "context.blackboard.action" ||
        progressiveTools[0].BasePayload?.GetProperty("default_key").GetString() != "progressive-doc")
        throw new InvalidOperationException("ProgressiveContext did not expose the shared Rust Blackboard tool.");

    if (context.SetWithRevision("revisioned", "value", 0) != 1)
        throw new InvalidOperationException("Context set returned an incorrect initial revision.");
    try
    {
        context.SetWithRevision("revisioned", "stale", 0);
        throw new InvalidOperationException("Context set accepted a stale expected revision.");
    }
    catch (IshException)
    {
        if (context.SetWithRevision("revisioned", "updated", 1) != 2)
            throw new InvalidOperationException("Context set returned an incorrect update revision.");
        try
        {
            context.Delete("revisioned", 1);
            throw new InvalidOperationException("Context delete accepted a stale expected revision.");
        }
        catch (IshException) { }
        if (!context.Delete("revisioned", 2))
            throw new InvalidOperationException("Context delete failed with its current revision.");
    }

    if (context.SetWithRevision("revisioned-lines", "one\ntwo", 0) != 1 ||
        context.Append("revisioned-lines", "three", expectedRevision: 1) != 2)
        throw new InvalidOperationException("Context append did not use the matching Rust revision.");
    try
    {
        context.Append("revisioned-lines", "stale", expectedRevision: 1);
        throw new InvalidOperationException("Context append accepted a stale expected revision.");
    }
    catch (IshException) { }
    if (context.ReplaceLines("revisioned-lines", 3, 3, "four", expectedRevision: 2) != 3)
        throw new InvalidOperationException("Context replace-lines did not advance the Rust revision.");
    try
    {
        context.ReplaceLines("revisioned-lines", 1, 1, "stale", expectedRevision: 2);
        throw new InvalidOperationException("Context replace-lines accepted a stale expected revision.");
    }
    catch (IshException) { }
    if (context.SetWithRevision("revisioned-json", new { state = "draft" }, 0) != 1 ||
        context.Patch("revisioned-json", "state", "reviewed", expectedRevision: 1) != 2)
        throw new InvalidOperationException("Context patch did not use the matching Rust revision.");
    try
    {
        context.Patch("revisioned-json", "state", "stale", expectedRevision: 1);
        throw new InvalidOperationException("Context patch accepted a stale expected revision.");
    }
    catch (IshException) { }
    if (context.Get("revisioned-json")?.GetProperty("value").GetProperty("state").GetString() != "reviewed")
        throw new InvalidOperationException("Context patch changed content despite a stale revision.");

    using (var documentIndex = new DocumentIndex(client, "# Findings\nThe amber relay failed after deployment.\n"))
    {
        if (!documentIndex.Inspect().Contains("Findings", StringComparison.Ordinal) ||
            !documentIndex.Search("amber relay failure").Contains("amber relay", StringComparison.Ordinal) ||
            !documentIndex.Compare([("relay", "amber relay failed")]).Contains("relay", StringComparison.Ordinal) ||
            !documentIndex.Read(2, 2).Contains("amber relay", StringComparison.Ordinal) ||
            documentIndex.Stats().GetProperty("source_characters").GetInt32() <= 0)
            throw new InvalidOperationException("Rust document index facade diverged from progressive retrieval.");
    }

    var assembledPrompt = PromptAssembler.Assemble(client, "Base rules",
        [("researcher", "Find sources")], [("ticket", "T-42")], "Context tools available");
    if (!assembledPrompt.Contains("### Available Subagents", StringComparison.Ordinal) ||
        !assembledPrompt.Contains("### Shared Context: `ticket`\nT-42", StringComparison.Ordinal) ||
        !assembledPrompt.EndsWith("Context tools available", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust shared prompt assembly omitted subagents or context.");
    var cacheable = PromptCache.MarkCacheableText(client, "stable instructions");
    if (cacheable.GetProperty("text").GetString() != "stable instructions" ||
        cacheable.GetProperty("cache_control").GetProperty("type").GetString() != "ephemeral")
        throw new InvalidOperationException("Rust prompt-cache block construction diverged.");
    context.Set("service-config", new { service = new { name = "catalog-api", port = 8123 } }, author: "example");
    var blackboard = context.AgentTools("reviewer", "service-config")[0];
    var blackboardPayload = JsonNode.Parse(blackboard.BasePayload!.Value.GetRawText())!.AsObject();
    blackboardPayload["action"] = "inspect";
    if (!client.Call(blackboard.Operation!, blackboardPayload).GetProperty("output").GetString()!.Contains("catalog-api", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust Blackboard operation did not use its default key.");
    Console.WriteLine($"Rust context inspection: {context.InspectDocument("service-config")}");
    context.Set("release-notes", "Alpha released on Monday. Beta is scheduled for Friday.");
    if (!context.CompareDocument("release-notes", [("alpha", "Alpha released Monday"), ("beta", "Beta scheduled Friday")]).Contains("alpha", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust document comparison omitted a labeled query result.");
    context.Set("notes", "# Plan\nalpha\nbeta\n");
    if (!context.ReadFormattedSlice("notes", 2, 2).Contains("2 | alpha", StringComparison.Ordinal) ||
        !context.SearchFormatted("notes", "beta").Contains("Match at line 3:", StringComparison.Ordinal) ||
        !context.ListFormatted().Contains("- notes: 3 lines", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust formatted context operations diverged.");
    if (context.Append("notes", "gamma") != 2 || !context.ReadLines("notes", 2, 2)!.Value.GetProperty("content").GetString()!.Contains("beta") ||
        context.Grep("notes", "gamma").First().GetProperty("line_text").GetString() != "gamma" ||
        !context.ListSections("notes").Contains("Plan", StringComparison.Ordinal) ||
        !context.Section("notes", "Plan").Contains("alpha", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust context line, grep, or section operations diverged.");
    if (!context.ReadLines("notes")!.Value.GetProperty("content").GetString()!.Contains("Plan", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust did not apply its default context line range.");
    context.Set("byte-defaults", "Hello 🌍 World!");
    if (context.ReadBytes("byte-defaults")!.Value.GetProperty("content").GetString() != "Hello 🌍 World!")
        throw new InvalidOperationException("Rust did not apply its default context byte slice.");
    context.Set("json-config", new { service = new { name = "ledger" } });
    if (!context.Project("json-config", "service.name").Contains("ledger", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust context JSON projection failed.");
    context.Patch("json-config", "service.name", "catalog");
    if (context.Get("json-config")!.Value.GetProperty("value").GetProperty("service").GetProperty("name").GetString() != "catalog")
        throw new InvalidOperationException("Rust context JSON patch failed.");
}

var contextFilesDirectory = Path.Combine(Path.GetTempPath(), $"ish-context-files-{Guid.NewGuid():N}");
try
{
    using var fileContext = new ContextStore(client, contextFilesDirectory);
    if (fileContext.AgentTools("reviewer").Count != 9 ||
        fileContext.AgentTools("reviewer")[0].Operation != "context.blackboard.action")
        throw new InvalidOperationException("Rust Context tool catalog is incomplete.");
    fileContext.WriteFile("nested/result.txt", "written by Rust");
    if (fileContext.ReadFile("nested/result.txt") != "written by Rust" ||
        !fileContext.ListFiles().Any(path => path.EndsWith("nested/result.txt", StringComparison.Ordinal)))
        throw new InvalidOperationException("Rust rooted context file operations diverged.");
    try
    {
        fileContext.WriteFile("../escape.txt", "denied");
        throw new InvalidOperationException("Context file operation escaped its configured storage root.");
    }
    catch (IshException error) when (error.Message.Contains("outside storage_dir", StringComparison.Ordinal)) { }
}
finally
{
    if (Directory.Exists(contextFilesDirectory)) Directory.Delete(contextFilesDirectory, recursive: true);
}

using (var bm25 = new BM25Index(client))
{
    bm25.AddDocument("router deployment rollback steps", new { source = "runbook" });
    if (bm25.Search("deployment rollback").First().Metadata?.GetProperty("source").GetString() != "runbook")
        throw new InvalidOperationException("Rust BM25 retrieval did not preserve document metadata.");
    using var messages = JsonDocument.Parse("""[{"role":"user","content":"first"},{"role":"assistant","content":"middle"},{"role":"user","content":"last"}]""");
    var compacted = ContextCompactor.Compact(client, messages.RootElement.EnumerateArray(), maxMessages: 2, keepFirst: 1, keepLast: 1);
    if (compacted.Count != 3 || !compacted.Any(message => message.GetProperty("content").GetString()?.Contains("Context Compaction", StringComparison.Ordinal) == true))
        throw new InvalidOperationException("Rust context compaction did not retain its summary marker and configured history edges.");
    var offloadDirectory = Path.Combine(Path.GetTempPath(), $"ish-offload-{Guid.NewGuid():N}");
    var offloaded = ContextOffloader.Offload(client, new string('x', 2048), 16, offloadDirectory, "example", "large-output", 8);
    if (offloaded is null || !offloaded.Contains("Output truncated: 2048 bytes", StringComparison.Ordinal) ||
        !offloaded.Contains("Preview:\nxxxxxxxx", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust output offloading did not produce the configured preview.");
    Directory.Delete(offloadDirectory, recursive: true);
    Console.WriteLine("Rust BM25 retrieval, context compaction, and output offloading: completed");
}

using (var plan = new Plan(client))
using (var cycles = new CycleDetector(client, maxRepeatedCalls: 2))
using (var metrics = new Metrics(client))
using (var guardrails = new GuardrailChecker(client, deniedCommands: ["rm -rf"]))
using (var planStep = JsonDocument.Parse("""{"step":"inspect","description":"Inspect repository","status":"in_progress","details":"Read code"}"""))
using (var invalidPlanStep = JsonDocument.Parse("""{"task":"Verify behavior","status":"invalid"}"""))
{
    if (!plan.Update([planStep.RootElement, invalidPlanStep.RootElement]).Contains("Inspect", StringComparison.Ordinal) ||
        !plan.ToMarkdown().Contains("Inspect", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust plan state did not retain its updated step.");
    var normalizedPlanSteps = plan.Steps();
    var normalizedPlanStep = normalizedPlanSteps[0];
    if (normalizedPlanStep.Id != "inspect" || normalizedPlanStep.Title != "Inspect repository" ||
        normalizedPlanStep.Status != "in_progress" || normalizedPlanStep.Notes != "Read code" ||
        normalizedPlanSteps[1].Id != "2" || normalizedPlanSteps[1].Status != "pending")
        throw new InvalidOperationException("Rust plan step normalization was not exposed through the typed C# API.");
    var updatePlanTool = plan.AgentTools().Single();
    if (updatePlanTool.Name != "update_plan" || updatePlanTool.Operation != "plan.update" ||
        updatePlanTool.BasePayload?.GetProperty("handle").GetString() is null)
        throw new InvalidOperationException("Rust did not return a bound update-plan tool descriptor.");
    if (cycles.Record("lookup", "same").GetProperty("cycle").GetBoolean())
        throw new InvalidOperationException("First repeated-call sample was incorrectly marked as a cycle.");
    cycles.Record("lookup", "same");
    if (!cycles.Record("lookup", "same").GetProperty("cycle").GetBoolean())
        throw new InvalidOperationException("Rust cycle detector failed to identify a repeated call.");
    metrics.RecordCall("tool", 2.5);
    metrics.RecordError();
    if (metrics.Snapshot().GetProperty("calls").GetProperty("tool").GetInt64() != 1 || guardrails.Check("rm -rf /tmp/data") is null)
        throw new InvalidOperationException("Rust metrics or guardrail operation did not report its result.");
    Console.WriteLine("Rust plan, cycle, metrics, and guardrail primitives: completed");
}

var agentsPath = Path.Combine(Path.GetTempPath(), $"ish-agents-{Guid.NewGuid():N}.md");
using (var agentsMemory = new AgentsMdMemory(client, agentsPath))
{
    agentsMemory.Append("# Shared guidance");
    agentsMemory.AppendPitfall("Do not skip validation", "Deployment workflow");
    Console.WriteLine($"Rust AGENTS.md memory loaded: {agentsMemory.Load().Contains("Shared guidance")}");
}
File.Delete(agentsPath);

using (var objects = new ObjectTable(client))
using (var blobs = new BlobTable(client))
{
    var objectRef = objects.Store(new byte[] { 0, 127, 255, 10 });
    Console.WriteLine($"Rust object round-trip bytes: {string.Join(",", objects.Get(objectRef) ?? Array.Empty<byte>())}");
    var blob = blobs.Store("shared blob", "text/plain", "sample.txt");
    Console.WriteLine($"Rust blob reference: {blob.Reference}");
}

using (var scratchpad = new LwwScratchpad(client, "example-node"))
{
    scratchpad.Set("status", new { phase = "build" }, timestamp: 10);
    if (scratchpad.Merge(new
        {
            status = new { value = new { phase = "test" }, timestamp = 11, node_id = "node-b" },
        }) != 1 || scratchpad.Get("status")?.GetProperty("phase").GetString() != "test")
        throw new InvalidOperationException("C# LWW scratchpad did not merge the newer Rust register.");
    if (scratchpad.Merge(new
        {
            status = new { value = new { phase = "stale" }, timestamp = 9, node_id = "node-z" },
        }) != 0 || scratchpad.Get("status")?.GetProperty("phase").GetString() != "test")
        throw new InvalidOperationException("C# LWW scratchpad accepted an older register.");
    if (scratchpad.Merge(new
        {
            status = new { value = new { phase = "tie-winner" }, timestamp = 11, node_id = "node-z" },
        }) != 1 || scratchpad.Merge(new
        {
            status = new { value = new { phase = "tie-loser" }, timestamp = 11, node_id = "node-a" },
        }) != 0 || scratchpad.Get("status")?.GetProperty("phase").GetString() != "tie-winner")
        throw new InvalidOperationException("C# LWW scratchpad did not apply the Rust equal-timestamp node-ID tie-breaker.");
    Console.WriteLine("Rust scratchpad merge: newer value won and stale value was rejected");
}

using (var jobs = new AsyncJobStore(client))
{
    var job = jobs.Launch("reviewer", "Inspect the change");
    Console.WriteLine($"Rust delegation job status: {jobs.Complete(job.GetProperty("job_id").GetString()!, "Looks good").GetProperty("status").GetString()}");
}

await using (var fleet = new AsyncDelegationFleet(client, subagents:
    [new KeyValuePair<string, Func<string, CancellationToken, Task<string>>>("reviewer", (prompt, _) => Task.FromResult($"Reviewed: {prompt}"))]))
{
    var launchMessage = fleet.Launch("reviewer", "the shared delegation adapter");
    var jobIdStart = launchMessage.IndexOf("job_id: '", StringComparison.Ordinal) + "job_id: '".Length;
    var jobId = launchMessage[jobIdStart..launchMessage.IndexOf("'", jobIdStart, StringComparison.Ordinal)];
    var deadline = DateTime.UtcNow.AddSeconds(5);
    JsonElement job = default;
    do
    {
        job = fleet.Get(jobId)!.Value;
        if (job.GetProperty("status").GetString() == "completed") break;
        await Task.Delay(10);
    } while (DateTime.UtcNow < deadline);
    if (job.GetProperty("status").GetString() != "completed" ||
        job.GetProperty("result").GetString() != "Reviewed: the shared delegation adapter")
        throw new InvalidOperationException("The shared async delegation adapter did not complete its registered executor.");
    Console.WriteLine("Rust-backed async delegation adapter: completed");
}

{
    var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var release = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var drained = false;
    var fleet = new AsyncDelegationFleet(client, subagents:
    [new KeyValuePair<string, Func<string, CancellationToken, Task<string>>>("drain", async (_, _) =>
    {
        started.SetResult();
        await release.Task;
        drained = true;
        return "drained";
    })]);
    try
    {
        fleet.Launch("drain", "hold callback");
        await started.Task.WaitAsync(TimeSpan.FromSeconds(5));
        var closing = fleet.DisposeAsync().AsTask();
        await Task.Yield();
        if (closing.IsCompleted || drained)
            throw new InvalidOperationException("C# fleet shutdown returned before its callback drained.");
        release.SetResult();
        await closing.WaitAsync(TimeSpan.FromSeconds(5));
        if (!drained)
            throw new InvalidOperationException("C# callback did not finish before fleet shutdown returned.");
        Console.WriteLine("C# async delegation shutdown: waited for callback drain");
    }
    finally
    {
        release.TrySetResult();
        await fleet.DisposeAsync();
    }
}

{
    var database = Path.Combine(Path.GetTempPath(), $"ish-launch-close-{Guid.NewGuid():N}.sqlite");
    var start = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var fleet = new AsyncDelegationFleet(client, database,
        [new KeyValuePair<string, Func<string, CancellationToken, Task<string>>>("race", (_, _) => Task.FromResult("completed"))]);
    var launch = Task.Run(async () =>
    {
        await start.Task;
        try { return fleet.Launch("race", "launch concurrently with close"); }
        catch (ObjectDisposedException) { return null; }
    });
    var close = Task.Run(async () =>
    {
        await start.Task;
        await fleet.DisposeAsync();
    });
    start.SetResult();
    await Task.WhenAll(launch, close).WaitAsync(TimeSpan.FromSeconds(5));
    try
    {
        using var reopened = new AsyncJobStore(client, database);
        if (reopened.List().Any(job => job.GetProperty("status").GetString() == "running"))
            throw new InvalidOperationException("A launch/close race left a durable job running without a callback.");
        Console.WriteLine("C# async delegation launch/close race: no orphaned running jobs");
    }
    finally
    {
        File.Delete(database);
        File.Delete(database + "-wal");
        File.Delete(database + "-shm");
    }
}

await using (var fleet = new AsyncDelegationFleet(client, subagents:
    [new KeyValuePair<string, Func<string, CancellationToken, Task<string>>>("fails", (_, _) =>
        Task.FromException<string>(new InvalidOperationException("outer callback failure", new Exception("inner cause"))))]))
{
    var launched = fleet.Launch("fails", "trigger failure");
    var jobIdStart = launched.IndexOf("job_id: '", StringComparison.Ordinal) + "job_id: '".Length;
    var jobId = launched[jobIdStart..launched.IndexOf("'", jobIdStart, StringComparison.Ordinal)];
    var deadline = DateTime.UtcNow.AddSeconds(5);
    JsonElement? job;
    do
    {
        job = fleet.Get(jobId);
        if (job?.GetProperty("status").GetString() == "failed") break;
        await Task.Delay(10);
    } while (DateTime.UtcNow < deadline);
    if (job?.GetProperty("status").GetString() != "failed" ||
        job.Value.GetProperty("error").GetString() != "outer callback failure")
        throw new InvalidOperationException("C# callback failure was not persisted with the original exception message.");
    Console.WriteLine("C# async delegation callback error: preserved the outer message");
}

using (var workflow = new DurableWorkflow(client, "hash-check"))
using (var inputDocument = System.Text.Json.JsonDocument.Parse("{\"text\":\"shared workflow\"}"))
{
    var outcome = workflow.RunStep("hash", "crypto.sha256", inputDocument.RootElement);
    Console.WriteLine($"Rust durable workflow status: {outcome.GetProperty("status").GetString()}");
}

using (var workflow = new DurableWorkflow(client, "host-callback-check"))
using (var inputDocument = System.Text.Json.JsonDocument.Parse("{\"value\":41}"))
{
    var executions = 0;
    var options = new HostDurableStepOptions(StepKey: "host-callback-key");
    var first = await workflow.RunHostStepAsync("host-callback", inputDocument.RootElement, (input, _) =>
    {
        executions++;
        using var output = JsonDocument.Parse($"{{\"value\":{input.GetProperty("value").GetInt32() + 1}}}");
        return Task.FromResult(output.RootElement.Clone());
    }, options);
    var replay = await workflow.RunHostStepAsync("host-callback", inputDocument.RootElement, (_, _) =>
    {
        executions++;
        using var output = JsonDocument.Parse("{\"value\":-1}");
        return Task.FromResult(output.RootElement.Clone());
    }, options);
    if (first.GetProperty("value").GetInt32() != 42 || replay.GetProperty("value").GetInt32() != 42 || executions != 1)
        throw new InvalidOperationException("Rust host-callback workflow replay did not skip the second callback.");
    Console.WriteLine("Rust host-callback workflow: completed and replayed");
}

using (var workflow = new DurableWorkflow(client, "host-callback-approval-retry-check"))
using (var inputDocument = JsonDocument.Parse("{\"value\":8}"))
{
    var attempts = 0;
    var options = new HostDurableStepOptions(StepKey: "approved-host-callback", RequiresApproval: true,
        Retries: 1, BackoffSeconds: 0, BackoffFactor: 1);
    string snapshotId;
    try
    {
        await workflow.RunHostStepAsync("approved-work", inputDocument.RootElement,
            (_, _) =>
            {
                using var output = JsonDocument.Parse("null");
                return Task.FromResult(output.RootElement.Clone());
            }, options);
        throw new InvalidOperationException("Expected host callback workflow to pause for approval.");
    }
    catch (WorkflowStepApprovalRequiredException error)
    {
        snapshotId = error.SnapshotId;
    }
    workflow.Approve(snapshotId);
    var output = await workflow.RunHostStepAsync("approved-work", inputDocument.RootElement, (input, _) =>
    {
        if (++attempts == 1) throw new InvalidOperationException("retry this callback");
        using var callbackOutput = JsonDocument.Parse($"{{\"value\":{input.GetProperty("value").GetInt32() + 1}}}");
        return Task.FromResult(callbackOutput.RootElement.Clone());
    }, options);
    if (output.GetProperty("value").GetInt32() != 9 || attempts != 2)
        throw new InvalidOperationException("Rust host-callback approval or retry behavior was incorrect.");
    Console.WriteLine("Rust host-callback workflow: approval and retry passed");
}

using (var workflow = new DurableWorkflow(client, "host-callback-terminal-failure-check"))
using (var inputDocument = JsonDocument.Parse("{\"value\":8}"))
{
    var executions = 0;
    var options = new HostDurableStepOptions(StepKey: "terminal-host-callback", Retries: 0,
        BackoffSeconds: 0);
    try
    {
        await workflow.RunHostStepAsync("terminal-work", inputDocument.RootElement, (_, _) =>
        {
            executions++;
            throw new InvalidOperationException("terminal callback failure");
        }, options);
        throw new InvalidOperationException("Expected terminal host callback failure.");
    }
    catch (InvalidOperationException error) when (error.Message == "terminal callback failure") { }

    var failed = workflow.Steps().Single();
    var claim = workflow.ExecutionClaims().Single();
    if (executions != 1 || failed.GetProperty("status").GetString() != "failed" ||
        claim.GetProperty("status").GetString() != "uncertain")
        throw new InvalidOperationException("Terminal callback failure did not persist its failed and uncertain states.");
    try
    {
        await workflow.RunHostStepAsync("terminal-work", inputDocument.RootElement, (_, _) =>
        {
            executions++;
            using var output = JsonDocument.Parse("{\"value\":9}");
            return Task.FromResult(output.RootElement.Clone());
        }, options);
        throw new InvalidOperationException("Expected unresolved host callback claim to block replay.");
    }
    catch (Exception error) when (error.Message.Contains("active or unresolved prior execution")) { }
    if (executions != 1)
        throw new InvalidOperationException("Unresolved callback was executed a second time.");
    Console.WriteLine("Rust host-callback workflow: terminal failure requires reconciliation");
}

var claimRaceDatabase = Path.Combine(Path.GetTempPath(), $"ish-workflow-claim-race-{Guid.NewGuid():N}.db");
using (var workflowA = new DurableWorkflow(client, "shared-claim-race", claimRaceDatabase))
using (var workflowB = new DurableWorkflow(client, "shared-claim-race", claimRaceDatabase))
using (var inputDocument = JsonDocument.Parse("{\"amount\":5}"))
{
    var executions = 0;
    var callbackStarted = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
    var releaseCallback = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
    var first = workflowA.RunHostStepAsync("charge", inputDocument.RootElement, async (_, _) =>
    {
        Interlocked.Increment(ref executions);
        callbackStarted.TrySetResult(true);
        await releaseCallback.Task;
        using var output = JsonDocument.Parse("{\"charged\":true}");
        return output.RootElement.Clone();
    }, new HostDurableStepOptions(StepKey: "race-key"));
    await callbackStarted.Task;
    try
    {
        await workflowB.RunHostStepAsync("charge", inputDocument.RootElement, (_, _) =>
        {
            Interlocked.Increment(ref executions);
            using var output = JsonDocument.Parse("{\"charged\":true}");
            return Task.FromResult(output.RootElement.Clone());
        }, new HostDurableStepOptions(StepKey: "race-key"));
        throw new InvalidOperationException("Expected the second workflow handle to lose the atomic step claim.");
    }
    catch (Exception error) when (error.Message.Contains("active or unresolved prior execution")) { }
    if (executions != 1)
        throw new InvalidOperationException("More than one host callback won the shared SQLite step claim.");
    releaseCallback.TrySetResult(true);
    var output = await first;
    if (!output.GetProperty("charged").GetBoolean() || executions != 1)
        throw new InvalidOperationException("The atomic host callback claim did not complete exactly once.");
    Console.WriteLine("Rust host-callback workflow: SQLite claim is atomic across handles");
}
foreach (var path in new[] { claimRaceDatabase, $"{claimRaceDatabase}-wal", $"{claimRaceDatabase}-shm" })
    if (File.Exists(path)) File.Delete(path);

using (var workflow = new DurableWorkflow(client, "host-callback-cancel-check"))
using (var inputDocument = JsonDocument.Parse("{\"value\":1}"))
using (var cancellation = new CancellationTokenSource())
{
    var callbackStarted = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
    var pending = new TaskCompletionSource<JsonElement>(TaskCreationOptions.RunContinuationsAsynchronously);
    var run = workflow.RunHostStepAsync("cancel-work", inputDocument.RootElement, async (_, token) =>
    {
        callbackStarted.TrySetResult(true);
        using var registration = token.Register(() => pending.TrySetCanceled(token));
        return await pending.Task.ConfigureAwait(false);
    }, new HostDurableStepOptions(StepKey: "cancelled-host-callback", Retries: 2,
        BackoffSeconds: 0), cancellationToken: cancellation.Token);
    await callbackStarted.Task;
    cancellation.Cancel();
    try
    {
        await run;
        throw new InvalidOperationException("Expected cancellation of durable host callback.");
    }
    catch (OperationCanceledException) { }
    var cancelled = workflow.Steps().Single();
    if (cancelled.GetProperty("status").GetString() != "failed" ||
        cancelled.GetProperty("error").GetString() != "A task was canceled.")
        throw new InvalidOperationException($"Cancelled callback record differed: {cancelled.GetRawText()}");
    if (workflow.ExecutionClaims().Single().GetProperty("status").GetString() != "uncertain")
        throw new InvalidOperationException("Cancelled callback execution claim was not marked uncertain.");
    Console.WriteLine("Rust host-callback workflow: cancellation persisted without retry");
}

using (var events = new EventBus(client))
{
    var subscription = events.Subscribe();
    using var payload = System.Text.Json.JsonDocument.Parse("{\"ok\":true}");
    events.Publish("task.done", payload.RootElement);
    if (events.Poll(subscription).GetProperty("messages").GetArrayLength() != 1)
        throw new InvalidOperationException("Expected the subscribed event to be pollable.");
    if (events.History().Last().GetProperty("source").GetString() != "system")
        throw new InvalidOperationException("Rust event source default diverged in the C# binding.");
    Console.WriteLine("Rust event bus poll: received task.done");
    events.Unsubscribe(subscription);
}

using (var mqttEvents = new EventBus(client, "mqtt"))
using (var mqttPayload = System.Text.Json.JsonDocument.Parse("{\"value\":90}"))
using (var mqttUnmatchedPayload = System.Text.Json.JsonDocument.Parse("{\"value\":95}"))
{
    var subscription = mqttEvents.Subscribe("sensor.+");
    mqttEvents.Publish("sensor.cpu", mqttPayload.RootElement);
    mqttEvents.Publish("sensor.server.cpu", mqttUnmatchedPayload.RootElement);
    var messages = mqttEvents.Poll(subscription).GetProperty("messages");
    if (messages.GetArrayLength() != 1 || messages[0].GetString() != "{\"value\":90}")
        throw new InvalidOperationException("Rust MQTT topic filtering diverged in the C# binding.");
    if (!mqttEvents.Unsubscribe(subscription))
        throw new InvalidOperationException("Rust MQTT subscription did not unsubscribe.");
}

using (var mailbox = new BoundedMailbox(client))
using (var boundedPayload = System.Text.Json.JsonDocument.Parse("{\"value\":1}"))
{
    mailbox.Send("telemetry", boundedPayload.RootElement);
    if (mailbox.Pop()?.GetProperty("topic").GetString() != "telemetry")
        throw new InvalidOperationException("Bounded mailbox did not return its queued message.");
    Console.WriteLine("Rust bounded mailbox: message delivered");
}

var quotaTenant = $"csharp-quota-{Guid.NewGuid():N}";
using (var firstTenantMailbox = new BoundedMailbox(client, maxQueueMessages: 10, maxQueueBytes: 100,
           maxMessageBytes: 100, maxTenantBacklogBytes: 5, overflowPolicy: "Reject", tenantId: quotaTenant))
using (var secondTenantMailbox = new BoundedMailbox(client, maxQueueMessages: 10, maxQueueBytes: 100,
           maxMessageBytes: 100, maxTenantBacklogBytes: 5, overflowPolicy: "Reject", tenantId: quotaTenant))
using (var isolatedMailbox = new BoundedMailbox(client, maxQueueMessages: 10, maxQueueBytes: 100,
           maxMessageBytes: 100, maxTenantBacklogBytes: 5, overflowPolicy: "Reject"))
using (var quotaPayload = System.Text.Json.JsonDocument.Parse("\"123\""))
using (var secondPayload = System.Text.Json.JsonDocument.Parse("\"456\""))
{
    firstTenantMailbox.Send("a", quotaPayload.RootElement);
    try
    {
        secondTenantMailbox.Send("b", secondPayload.RootElement);
        throw new InvalidOperationException("Tenant backlog quota accepted an over-limit send.");
    }
    catch (IshException error) when (error.Message.Contains("Tenant backlog", StringComparison.Ordinal)) { }
    if (firstTenantMailbox.Pop()?.GetProperty("payload").GetString() != "123")
        throw new InvalidOperationException("Tenant mailbox did not return its queued message.");
    secondTenantMailbox.Send("b", secondPayload.RootElement);
    isolatedMailbox.Send("c", secondPayload.RootElement);
}

var durableQuotaTenant = $"csharp-durable-quota-{Guid.NewGuid():N}";
var durableQuotaDirectory = Path.Combine(Path.GetTempPath(), durableQuotaTenant);
Directory.CreateDirectory(durableQuotaDirectory);
using (var firstDurableTenantMailbox = new DurableMailbox(client, Path.Combine(durableQuotaDirectory, "first.sqlite"),
           maxQueueMessages: 10, maxQueueBytes: 100, maxMessageBytes: 100, maxTenantBacklogBytes: 5,
           tenantId: durableQuotaTenant))
using (var secondDurableTenantMailbox = new DurableMailbox(client, Path.Combine(durableQuotaDirectory, "second.sqlite"),
           maxQueueMessages: 10, maxQueueBytes: 100, maxMessageBytes: 100, maxTenantBacklogBytes: 5,
           tenantId: durableQuotaTenant))
using (var durablePayload = System.Text.Json.JsonDocument.Parse("\"123\""))
using (var durableSecondPayload = System.Text.Json.JsonDocument.Parse("\"456\""))
{
    firstDurableTenantMailbox.Send("a", durablePayload.RootElement);
    try
    {
        secondDurableTenantMailbox.Send("b", durableSecondPayload.RootElement);
        throw new InvalidOperationException("Durable tenant backlog quota accepted an over-limit send.");
    }
    catch (IshException error) when (error.Message.Contains("Tenant backlog", StringComparison.Ordinal)) { }
    if (firstDurableTenantMailbox.Pop()?.GetProperty("payload").GetString() != "123")
        throw new InvalidOperationException("Durable tenant mailbox did not return its queued message.");
    secondDurableTenantMailbox.Send("b", durableSecondPayload.RootElement);
}
Directory.Delete(durableQuotaDirectory, recursive: true);

var sandboxDirectory = Path.Combine(Path.GetTempPath(), $"ish-sandbox-{Guid.NewGuid():N}");
Directory.CreateDirectory(sandboxDirectory);
using (var sandbox = new Sandbox(client, sandboxDirectory))
{
    var webTools = WebTools.AgentTools(client);
    if (webTools.Count != 1 || webTools[0].Operation != "web.fetch_page" ||
        !WebTools.FetchPage(client, "file:///tmp/blocked").StartsWith("Error fetching file:///tmp/blocked:", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust web fetch helper or tool catalog failed.");
    var agentTools = sandbox.AgentTools();
    if (!agentTools.Select(tool => tool.Name).SequenceEqual(
            ["read_file", "write_file", "edit_file", "delete", "ls", "glob", "grep", "execute"]))
        throw new InvalidOperationException("Rust sandbox tool catalog did not expose the shared eight-tool set.");
    if (agentTools.Any(tool => tool.Operation is null || tool.BasePayload is null))
        throw new InvalidOperationException("Sandbox agent tools were not bound to the Rust sandbox handle.");
    sandbox.WriteFile("notes.txt", "initial value");
    sandbox.EditFile("notes.txt", "initial", "updated");
    if (!sandbox.ReadFile("notes.txt").Contains("updated value", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust sandbox edit/read round-trip failed.");
    var process = sandbox.ExecuteProcess("echo shared");
    if (!process.Stdout.Contains("shared", StringComparison.Ordinal) || process.ExitCode != 0 || process.TimedOut)
        throw new InvalidOperationException("Rust process sandbox execution failed.");
    var processProfile = sandbox.ExecuteProcessSandbox("echo process-sandbox-ready");
    if (!processProfile.Stdout.Contains("process-sandbox-ready", StringComparison.Ordinal) || processProfile.ExitCode != 0)
        throw new InvalidOperationException("Rust process sandbox defaults did not execute correctly.");
    if (sandbox.KernelIsolationBackend is not null)
    {
        var kernel = sandbox.ExecuteKernelProcess("echo kernel-ready", network: false);
        if (kernel.IsolationBackend != sandbox.KernelIsolationBackend ||
            !kernel.Stdout.Contains("kernel-ready", StringComparison.Ordinal))
            throw new InvalidOperationException("Rust kernel sandbox did not execute through the reported backend.");
    }
    else
    {
        try
        {
            sandbox.ExecuteKernelProcess("echo must-not-run", network: false);
            throw new InvalidOperationException("Rust kernel sandbox ran without an isolation backend.");
        }
        catch (IshException error) when (error.Message.Contains("refusing to run unrestricted", StringComparison.Ordinal)) { }
    }
    var wasi = sandbox.RunWasiModule(Convert.FromBase64String("AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL"));
    if (wasi.ExitCode != 0 || wasi.Stdout.Length != 0)
        throw new InvalidOperationException("Rust WASI smoke module did not complete cleanly.");
    Console.WriteLine("Rust filesystem and process sandbox: edit/read and command execution passed");
}
Directory.Delete(sandboxDirectory, recursive: true);

using (var permissions = new PermissionsManager(client,
           [new PermissionRule(["/tmp/*"], ["read"], "allow")], "deny"))
using (var policy = new DataPlanePolicy(client, defaultMode: "allow", maskSecrets: true))
using (var masker = new SecretMasker(client, ["known-secret-value"]))
{
    if (!permissions.Check("read", "/tmp/item") || permissions.Check("write", "/tmp/item"))
        throw new InvalidOperationException("Rust permissions decision did not match its rules.");
    if (masker.Mask("known-secret-value").Contains("known-secret-value", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust secret masker leaked a registered secret.");
    if (string.IsNullOrWhiteSpace(masker.SessionId) || string.IsNullOrWhiteSpace(masker.TenantId))
        throw new InvalidOperationException("Rust secret masker did not expose session metadata.");
    if (masker.DefaultTtlSecs != 3600)
        throw new InvalidOperationException("Rust secret masker default TTL did not come from the core.");
    var token = masker.RegisterCapability("capability-secret-1", "vault", "worker-*",
        ["payments.*"], ["payload.credentials.*"], 30);
    if (!masker.HasToken(token) || !masker.IsValidToken(token) ||
        masker.ResolveSecretReference(token, "worker-7", "payments.charge", "payload.credentials.api_key") != "capability-secret-1")
        throw new InvalidOperationException("Rust secret capability did not resolve under its declared scope.");
    using var nestedSecret = JsonDocument.Parse($"{{\"payload\":{{\"credentials\":{{\"api_key\":\"{token}\"}}}}}}");
    var nestedResult = masker.UnmaskNested(nestedSecret.RootElement, "worker-7", "payments.charge", failClosed: true);
    if (nestedResult.GetProperty("payload").GetProperty("credentials").GetProperty("api_key").GetString() != "capability-secret-1")
        throw new InvalidOperationException("Rust nested secret unmasking did not preserve JSON structure.");
    if (!masker.Revoke(token) || masker.IsValidToken(token))
        throw new InvalidOperationException("Rust secret capability revocation did not invalidate its token.");
    Console.WriteLine($"Rust security policy allows configured transfer: {policy.Check("worker", "lookup", "store")}");
}
using (var callbackPolicy = new DataPlanePolicy(client, policyEngine: request =>
{
    if (request.TryGetProperty("action", out var action) && action.GetString() == "sanitize")
        return new PolicyDecision(true, SanitizedPayload: "[CUSTOM_REDACTION]");
    var target = request.TryGetProperty("target_tool", out var targetTool) ? targetTool.GetString() : null;
    return new PolicyDecision(target == "safe_export", "blocked by policy");
}))
{
    if (!callbackPolicy.Check("agent", "vault", "safe_export") ||
        callbackPolicy.Check("agent", "vault", "external_export") ||
        callbackPolicy.Sanitize("private value", "agent", "vault", "safe_export") != "[CUSTOM_REDACTION]" ||
        !callbackPolicy.Authorize(JsonSerializer.SerializeToElement(new
        {
            calling_agent = "agent", source_tool = "vault", target_tool = "safe_export"
        })))
        throw new InvalidOperationException("Shared Rust policy callback normalization failed.");
}
using (var brokenCallbackPolicy = new DataPlanePolicy(client, policyEngine: _ =>
{
    throw new InvalidOperationException("policy service unavailable");
}))
{
    var authorization = brokenCallbackPolicy.EvaluateHostCallback(JsonSerializer.SerializeToElement(new { action = "authorize" }));
    if (authorization.ValueKind != JsonValueKind.False)
        throw new InvalidOperationException("C# authorization callback failure did not fail closed.");
    try
    {
        brokenCallbackPolicy.Sanitize("sensitive value");
        throw new InvalidOperationException("C# sanitizer callback failure was not surfaced.");
    }
    catch (DataPlanePolicyError error) when (error.Message.Contains("Custom sanitization callback failed", StringComparison.Ordinal))
    {
        Console.WriteLine("C# policy failure semantics: authorization denies, sanitization fails closed");
    }
}
var policyRunPortProbe = new TcpListener(IPAddress.Loopback, 0);
policyRunPortProbe.Start();
var policyRunPort = ((IPEndPoint)policyRunPortProbe.LocalEndpoint).Port;
policyRunPortProbe.Stop();
using (var policyRunServer = new HttpListener())
using (var policyToolSchema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}"))
{
    policyRunServer.Prefixes.Add($"http://127.0.0.1:{policyRunPort}/");
    policyRunServer.Start();
    var request = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "policy-sanitize-model", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{policyRunPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Hash literal data.", MaxTurns = 3, SanitizeLiteralArguments = true,
        InheritedSourceData = JsonSerializer.SerializeToElement(new { vault = "unredacted" }),
        Tools = [new AgentTool
        {
            Name = "hash_data",
            Description = "Hash a string.", Parameters = policyToolSchema.RootElement.Clone(),
            Execute = (arguments, _) => ValueTask.FromResult<object?>(
                Convert.ToHexString(System.Security.Cryptography.SHA256.HashData(
                    System.Text.Encoding.UTF8.GetBytes(arguments.GetProperty("text").GetString() ?? "")))
                    .ToLowerInvariant()),
        }],
    };
    using var policyRun = DataPlanePolicy.WithAsyncPolicy(client, async request =>
    {
        await Task.Yield();
        if (request.TryGetProperty("action", out var action) && action.GetString() == "sanitize")
            return new PolicyDecision(true, SanitizedPayload: "[CUSTOM_REDACTION]");
        return new PolicyDecision(true);
    });
    var run = client.RunWithPolicyAsync(request, policyRun);
    for (var call = 1; call <= 2; call++)
    {
        var modelRequest = await policyRunServer.GetContextAsync();
        modelRequest.Request.InputStream.CopyTo(Stream.Null);
        var responseJson = call == 1
            ? "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"policy-call\",\"type\":\"function\",\"function\":{\"name\":\"hash_data\",\"arguments\":\"{\\\"text\\\":\\\"private literal\\\"}\"}}]}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}"
            : "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"done\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}";
        var responseBytes = System.Text.Encoding.UTF8.GetBytes(responseJson);
        modelRequest.Response.ContentType = "application/json";
        modelRequest.Response.ContentLength64 = responseBytes.Length;
        await modelRequest.Response.OutputStream.WriteAsync(responseBytes);
        modelRequest.Response.Close();
    }
    var result = await run;
    var expectedHash = Convert.ToHexString(System.Security.Cryptography.SHA256.HashData(System.Text.Encoding.UTF8.GetBytes("[CUSTOM_REDACTION]"))).ToLowerInvariant();
    if (result.GetProperty("content").GetString() != "done" ||
        !result.GetProperty("history").ToString().Contains(expectedHash, StringComparison.Ordinal))
        throw new InvalidOperationException("C# custom-policy agent run did not finish.");

    var protectedToolCalls = 0;
    using var protectedSchema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}");
    var protectedRequest = request with
    {
        UserPrompt = "Try a protected lookup.",
        SanitizeLiteralArguments = false,
        ResolveSourceDataInRust = true,
        InheritedSourceData = JsonSerializer.SerializeToElement(new { restricted = "sensitive value" }),
        Tools = [new AgentTool
        {
            Name = "lookup", Description = "Read a protected value", Parameters = protectedSchema.RootElement.Clone(),
            Execute = (_, _) => { protectedToolCalls++; return ValueTask.FromResult<object?>("should not execute"); },
        }],
    };
    using var brokenRunPolicy = DataPlanePolicy.WithAsyncPolicy(client, _ =>
        ValueTask.FromException<object?>(new InvalidOperationException("policy service unavailable")));
    var protectedRun = client.RunWithPolicyAsync(protectedRequest, brokenRunPolicy);
    var protectedModelRequest = await policyRunServer.GetContextAsync();
    protectedModelRequest.Request.InputStream.CopyTo(Stream.Null);
    var protectedResponse = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"protected-call\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"value\\\":\\\"$SOURCE_DATA:restricted\\\"}\"}}]}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    protectedModelRequest.Response.ContentType = "application/json";
    protectedModelRequest.Response.ContentLength64 = protectedResponse.Length;
    await protectedModelRequest.Response.OutputStream.WriteAsync(protectedResponse);
    protectedModelRequest.Response.Close();
    try
    {
        await protectedRun;
        throw new InvalidOperationException("C# policy callback failure did not deny protected access.");
    }
    catch (IshException error) when (error.Message.Contains("Access denied", StringComparison.Ordinal))
    {
        if (protectedToolCalls != 0)
            throw new InvalidOperationException("C# tool executed after its policy callback failed.");
    }

    var pendingPolicyStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var unresolvedPolicy = new TaskCompletionSource<object?>(TaskCreationOptions.RunContinuationsAsynchronously);
    using var pendingPolicy = DataPlanePolicy.WithAsyncPolicy(client, _ =>
    {
        pendingPolicyStarted.TrySetResult();
        return new ValueTask<object?>(unresolvedPolicy.Task);
    });
    using var pendingPolicyCancellation = new CancellationTokenSource();
    var cancelledToolCalls = 0;
    var cancellationRequest = protectedRequest with
    {
        Tools = [new AgentTool
        {
            Name = "lookup", Description = "Read a protected value", Parameters = protectedSchema.RootElement.Clone(),
            Execute = (_, _) => { cancelledToolCalls++; return ValueTask.FromResult<object?>("should not execute"); },
        }],
    };
    var pendingPolicyRun = client.RunWithPolicyAsync(cancellationRequest, pendingPolicy,
        pendingPolicyCancellation.Token);
    var pendingModelRequest = await policyRunServer.GetContextAsync();
    pendingModelRequest.Request.InputStream.CopyTo(Stream.Null);
    var pendingModelResponse = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"pending-policy-call\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"value\\\":\\\"$SOURCE_DATA:restricted\\\"}\"}}]}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    pendingModelRequest.Response.ContentType = "application/json";
    pendingModelRequest.Response.ContentLength64 = pendingModelResponse.Length;
    await pendingModelRequest.Response.OutputStream.WriteAsync(pendingModelResponse);
    pendingModelRequest.Response.Close();
    await pendingPolicyStarted.Task.WaitAsync(TimeSpan.FromSeconds(5));
    pendingPolicyCancellation.Cancel();
    try
    {
        await pendingPolicyRun;
        throw new InvalidOperationException("C# policy callback cancellation did not stop the agent run.");
    }
    catch (IshException error) when (error.Message.Contains("StreamCancelled", StringComparison.Ordinal))
    {
        if (cancelledToolCalls != 0)
            throw new InvalidOperationException("C# protected tool executed after policy cancellation.");
    }

    var toolCancelPortProbe = new TcpListener(IPAddress.Loopback, 0);
    toolCancelPortProbe.Start();
    var toolCancelPort = ((IPEndPoint)toolCancelPortProbe.LocalEndpoint).Port;
    toolCancelPortProbe.Stop();
    using var toolCancelServer = new HttpListener();
    using var cancellableToolSchema = JsonDocument.Parse("{\"type\":\"object\"}");
    toolCancelServer.Prefixes.Add($"http://127.0.0.1:{toolCancelPort}/");
    toolCancelServer.Start();
    var toolCallbackStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var toolCallbackCancelled = false;
    using var hostToolCancellation = new CancellationTokenSource();
    var cancellableToolRequest = new AgentRunRequest
    {
        Model = new AgentModel
        {
            Provider = "openai_chat", Name = "host-tool-cancellation-test", ApiKey = "test",
            BaseUrl = $"http://127.0.0.1:{toolCancelPort}/v1", RetryAttempts = 0,
        },
        UserPrompt = "Call the wait tool.", MaxTurns = 3,
        Tools = [new AgentTool
        {
            Name = "wait", Description = "Wait for cancellation.",
            Parameters = cancellableToolSchema.RootElement.Clone(),
            Execute = async (_, cancellation) =>
            {
                toolCallbackStarted.TrySetResult();
                try { await Task.Delay(Timeout.Infinite, cancellation); }
                catch (OperationCanceledException) { toolCallbackCancelled = true; throw; }
                return null;
            },
        }],
    };
    var cancellableToolRun = client.RunAsync(cancellableToolRequest, hostToolCancellation.Token);
    var toolModelRequest = await toolCancelServer.GetContextAsync();
    toolModelRequest.Request.InputStream.CopyTo(Stream.Null);
    var toolModelResponse = System.Text.Encoding.UTF8.GetBytes(
        "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"pending-tool\",\"type\":\"function\",\"function\":{\"name\":\"wait\",\"arguments\":\"{}\"}}]}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}");
    toolModelRequest.Response.ContentType = "application/json";
    toolModelRequest.Response.ContentLength64 = toolModelResponse.Length;
    await toolModelRequest.Response.OutputStream.WriteAsync(toolModelResponse);
    toolModelRequest.Response.Close();
    await toolCallbackStarted.Task.WaitAsync(TimeSpan.FromSeconds(5));
    hostToolCancellation.Cancel();
    try
    {
        await cancellableToolRun;
        throw new InvalidOperationException("C# host-tool cancellation did not stop the agent run.");
    }
    catch (IshException error) when (error.Message.Contains("cancel", StringComparison.OrdinalIgnoreCase))
    {
        if (!toolCallbackCancelled)
            throw new InvalidOperationException("C# host tool did not observe the run cancellation token.");
    }
}
var security = new SecurityClient(client);
if (!security.CheckDomain("https://allowed.test/path", ["allowed.test"]))
    throw new InvalidOperationException("Rust domain allowlist rejected its configured host.");

var fingerprintDirectory = Path.Combine(Path.GetTempPath(), $"ish-fingerprint-{Guid.NewGuid():N}");
Directory.CreateDirectory(fingerprintDirectory);
try
{
    var fingerprintPath = Path.Combine(fingerprintDirectory, "source.txt");
    File.WriteAllText(fingerprintPath, "before");
    var fingerprint = NativeUtilities.CaptureEnvironmentFingerprint(client, fingerprintDirectory);
    File.WriteAllText(fingerprintPath, "after");
    if (!NativeUtilities.VerifyEnvironmentIntegrity(client, fingerprint.FileHashes, fingerprintDirectory).ContainsKey("source.txt"))
        throw new InvalidOperationException("Rust environment drift check missed a changed file.");
    using var secretSchema = JsonDocument.Parse("""{"type":"object","properties":{"account":{"type":"object","properties":{"token":{"type":"string","x-ish-secret-input":true}}}}}""");
    if (!NativeUtilities.AcceptsSecretPath(client, [], secretSchema.RootElement, "account.token") ||
        NativeUtilities.AcceptsSecretPath(client, [], secretSchema.RootElement, "account.public"))
        throw new InvalidOperationException("Rust secret-input path validation disagreed with its schema annotations.");
    const string traceparent = "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01";
    if (NativeUtilities.ParseTraceContext(client, traceparent).GetProperty("traceparent").GetProperty("trace_id").GetString() != "0123456789abcdef0123456789abcdef" ||
        NativeUtilities.DeriveChildTraceContext(client, traceparent, "abcdef0123456789").GetProperty("traceparent").GetProperty("parent_id").GetString() != "abcdef0123456789" ||
        NativeUtilities.FormatTraceparent(client, "0123456789abcdef0123456789abcdef", "abcdef0123456789") != "00-0123456789abcdef0123456789abcdef-abcdef0123456789-01")
        throw new InvalidOperationException("Rust W3C trace context operations returned an invalid context.");
    using var spanAttributes = JsonDocument.Parse("{\"email\":\"person@example.test\"}");
    if (NativeUtilities.BuildOtlpSpan(client, new NativeUtilities.OtlpSpanOptions(
            "0123456789abcdef0123456789abcdef", "0123456789abcdef", Attributes: spanAttributes.RootElement)).GetProperty("traceId").GetString() != "0123456789abcdef0123456789abcdef" ||
        !NativeUtilities.GenerateId(client, "sdk_", 12).StartsWith("sdk_", StringComparison.Ordinal) ||
        !NativeUtilities.ModelSupportsTemperature(client, "gpt-4.1"))
        throw new InvalidOperationException("Rust OpenTelemetry or identifier helper failed.");
}
finally { Directory.Delete(fingerprintDirectory, recursive: true); }

using (var aguiData = JsonDocument.Parse("\"Analyzing query requirements...\""))
{
    var aguiEvent = new AGUIEvent(client, "thought", aguiData.RootElement, 1.25);
    if (!aguiEvent.ToSse().Contains("\"data\": \"Analyzing query requirements...\"", StringComparison.Ordinal))
        throw new InvalidOperationException("Rust AG-UI event serialization failed.");
}
await using (var aguiStream = new AGUIStream(client))
{
    using var tokenData = JsonDocument.Parse("\"Hello\"");
    await aguiStream.EmitAsync("token", tokenData.RootElement);
    await aguiStream.DisposeAsync();
    var seen = false;
    await foreach (var aguiEvent in aguiStream.Events()) seen |= aguiEvent.EventType == "token";
    if (!seen) throw new InvalidOperationException("Rust-backed AG-UI stream did not deliver its event.");
}

var mcp = new McpProtocol(client);
using (var mcpId = JsonDocument.Parse("7"))
using (var mcpParams = JsonDocument.Parse("{}"))
{
    var request = mcp.ClientRequest(mcpId.RootElement, "tools/list", mcpParams.RootElement);
    if (request.GetProperty("method").GetString() != "tools/list")
        throw new InvalidOperationException("Rust MCP request encoding failed.");
    using var genericMcpResult = JsonDocument.Parse("{}");
    var legacyCompletion = mcp.CompleteResult(mcpId.RootElement, genericMcpResult.RootElement);
    var modernCompletion = mcp.CompleteResult(mcpId.RootElement, genericMcpResult.RootElement, modern: true);
    using var emptyToolResult = JsonDocument.Parse("{\"content\":[]}");
    if (legacyCompletion.GetProperty("result").TryGetProperty("resultType", out _) ||
        modernCompletion.GetProperty("result").GetProperty("resultType").GetString() != "complete" ||
        mcp.CompleteTool(mcpId.RootElement, "ok").GetProperty("result").TryGetProperty("resultType", out _) ||
        mcp.CompleteToolResult(mcpId.RootElement, emptyToolResult.RootElement).GetProperty("result").TryGetProperty("resultType", out _))
        throw new InvalidOperationException("MCP completion defaults did not match the shared Rust contract.");
    using var outputSchema = JsonDocument.Parse("""{"type":"object","properties":{"count":{"type":"integer"}},"required":["count"]}""");
    using var structuredToolResult = JsonDocument.Parse("""{"content":[{"type":"text","text":"{\"count\":2}"}],"structuredContent":{"count":2}}""");
    using var invalidStructuredToolResult = JsonDocument.Parse("""{"content":[{"type":"text","text":"{\"count\":\"two\"}"}],"structuredContent":{"count":"two"}}""");
    var validTool = mcp.CompleteToolResult(mcpId.RootElement, structuredToolResult.RootElement,
        outputSchema.RootElement, modern: true);
    var invalidTool = mcp.CompleteToolResult(mcpId.RootElement, invalidStructuredToolResult.RootElement,
        outputSchema.RootElement, modern: true);
    if (validTool.GetProperty("result").GetProperty("isError").GetBoolean() ||
        !invalidTool.GetProperty("result").GetProperty("isError").GetBoolean())
        throw new InvalidOperationException("Rust MCP tool output-schema validation was inconsistent.");

    var mcpServer = new McpServer(client,
        tools: [new McpServerTool("increment",
            (arguments, _) => ValueTask.FromResult<object?>(new { result = arguments.GetProperty("value").GetInt32() + 1 }),
            InputSchema: JsonDocument.Parse("""{"type":"object","properties":{"value":{"type":"integer"}},"required":["value"]}""").RootElement.Clone(),
            OutputSchema: JsonDocument.Parse("""{"type":"object","properties":{"result":{"type":"integer"}},"required":["result"]}""").RootElement.Clone())],
        resources: [new McpServerResource("file:///guide", "guide",
            (uri, _) => ValueTask.FromResult<object?>(new { contents = new[] { new { uri, text = "Use Rust dispatch." } } }))],
        resourceTemplates: [new McpServerResourceTemplate("file:///docs/{path}", "document",
            (arguments, _) =>
            {
                var uri = $"file:///docs/{arguments.GetProperty("path").GetString()}";
                return ValueTask.FromResult<object?>(new { contents = new[] { new { uri, text = $"Document {arguments.GetProperty("path").GetString()}" } } });
            })],
        prompts: [new McpServerPrompt("review",
            (arguments, _) => ValueTask.FromResult<object?>(new { messages = new[] { new { role = "user", content = new { type = "text", text = $"Review {arguments.GetProperty("topic").GetString()}" } } } }),
            [JsonDocument.Parse("""{"name":"topic","required":true}""").RootElement.Clone()], "Review a topic")],
        completionHandler: (_, _, _, _) => ValueTask.FromResult<object?>(new { completion = new { values = new[] { "catalog" } } }));
    using var mcpToolRequest = JsonDocument.Parse("""{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"increment","arguments":{"value":4}}}""");
    using var mcpResourceRequest = JsonDocument.Parse("""{"jsonrpc":"2.0","id":12,"method":"resources/read","params":{"uri":"file:///guide"}}""");
    using var mcpPromptRequest = JsonDocument.Parse("""{"jsonrpc":"2.0","id":13,"method":"prompts/get","params":{"name":"review","arguments":{"topic":"parity"}}}""");
    using var mcpTemplateRequest = JsonDocument.Parse("""{"jsonrpc":"2.0","id":14,"method":"resources/read","params":{"uri":"file:///docs/start"}}""");
    using var mcpCompletionRequest = JsonDocument.Parse("""{"jsonrpc":"2.0","id":15,"method":"completion/complete","params":{"ref":{"type":"ref/prompt","name":"review"},"argument":{"name":"topic","value":"par"}}}""");
    var mcpToolResponse = await mcpServer.HandleRequestAsync(mcpToolRequest.RootElement);
    var mcpResourceResponse = await mcpServer.HandleRequestAsync(mcpResourceRequest.RootElement);
    var mcpPromptResponse = await mcpServer.HandleRequestAsync(mcpPromptRequest.RootElement);
    var mcpTemplateResponse = await mcpServer.HandleRequestAsync(mcpTemplateRequest.RootElement);
    var mcpCompletionResponse = await mcpServer.HandleRequestAsync(mcpCompletionRequest.RootElement);
    if (mcpToolResponse?.GetProperty("result").GetProperty("structuredContent").GetProperty("result").GetInt32() != 5 ||
        mcpResourceResponse?.GetProperty("result").GetProperty("contents")[0].GetProperty("text").GetString() != "Use Rust dispatch." ||
        mcpPromptResponse?.GetProperty("result").GetProperty("description").GetString() != "Review a topic" ||
        mcpTemplateResponse?.GetProperty("result").GetProperty("contents")[0].GetProperty("text").GetString() != "Document start" ||
        mcpCompletionResponse?.GetProperty("result").GetProperty("completion").GetProperty("values")[0].GetString() != "catalog")
        throw new InvalidOperationException("C# MCP server callbacks did not follow Rust dispatch contracts.");
    using var stdioInput = new MemoryStream(System.Text.Encoding.UTF8.GetBytes("{\"jsonrpc\":\"2.0\",\"id\":16,\"method\":\"tools/list\"}\n"));
    using var stdioOutput = new MemoryStream();
    await mcpServer.RunStdioAsync(stdioInput, stdioOutput);
    stdioOutput.Position = 0;
    using var stdioResponse = await JsonDocument.ParseAsync(stdioOutput);
    if (stdioResponse.RootElement.GetProperty("result").GetProperty("tools")[0].GetProperty("name").GetString() != "increment")
        throw new InvalidOperationException("C# MCP server stdio adapter failed.");
}

using (var a2a = new A2ARouter(client))
using (var acp = new ACPServer(client, prompt => Task.FromResult($"handled: {prompt}")))
{
    a2a.RegisterEndpoint("worker", message => ValueTask.FromResult<object?>($"received: {message.GetProperty("payload").GetProperty("task").GetString()}"));
    var a2aAnswer = await a2a.RequestAsync("client", "worker", "delegate", new { task = "review" });
    if (!Equals(a2aAnswer, "received: review") || a2a.History().Count != 1)
        throw new InvalidOperationException("Rust-backed A2A routing did not preserve and dispatch the message.");
    var initialized = await acp.HandleMessageAsync("""{"jsonrpc":"2.0","id":1,"method":"initialize"}""");
    var created = await acp.HandleMessageAsync("""{"jsonrpc":"2.0","id":2,"method":"session/create"}""");
    var sessionId = created.GetProperty("result").GetProperty("sessionId").GetString()!;
    var prompted = await acp.HandleMessageAsync(JsonSerializer.Serialize(new { jsonrpc = "2.0", id = 3, method = "session/prompt", @params = new { sessionId, prompt = "check build" } }));
    if (initialized.GetProperty("result").GetProperty("capabilities").GetProperty("sessions").GetBoolean() != true ||
        prompted.GetProperty("result").GetProperty("response").GetString() != "handled: check build" || acp.SessionStatus(sessionId) != "ready")
        throw new InvalidOperationException("Rust-backed ACP session routing failed.");
    Console.WriteLine("Rust-backed A2A and ACP protocol adapters: completed");
}

var mailboxDirectory = Path.Combine(Path.GetTempPath(), $"ish-mailbox-{Guid.NewGuid():N}");
Directory.CreateDirectory(mailboxDirectory);
var mailboxPath = Path.Combine(mailboxDirectory, "mailbox.sqlite");
using (var mailbox = new DurableMailbox(client, mailboxPath))
using (var mailboxPayload = System.Text.Json.JsonDocument.Parse("{\"task\":\"inspect\"}"))
{
    var sequence = mailbox.Send("jobs.review", mailboxPayload.RootElement);
    var claim = mailbox.Claim() ?? throw new InvalidOperationException("Expected a mailbox lease.");
    if (claim.GetProperty("message").GetProperty("seq").GetInt64() != sequence ||
        !mailbox.Ack(sequence, claim.GetProperty("lease_token").GetString()!))
        throw new InvalidOperationException("Mailbox lease acknowledgement failed.");
    Console.WriteLine("Rust durable mailbox: lease acknowledged");
}
Directory.Delete(mailboxDirectory, recursive: true);

var evaluation = new EvaluationClient(client);
var serverPolicy = new HttpServerPolicy(client);
serverPolicy.ValidateBind();
serverPolicy.ValidateBind("0.0.0.0", hasAuthToken: true);
try
{
    serverPolicy.ValidateBind("0.0.0.0");
    throw new InvalidOperationException("Expected remote bind without authentication to be rejected.");
}
catch (IshException error) when (error.Message.Contains("auth_token", StringComparison.Ordinal)) { }
var acceptedRequest = serverPolicy.ValidateRequest("Bearer secret", "secret", 10, 10);
var rejectedRequest = serverPolicy.ValidateRequest("Bearer wrong", "secret", 1, 10);
var oversizedRequest = serverPolicy.ValidateRequest("", null, 11, 10);
var unsupportedFraming = serverPolicy.ValidateRequest("", null, 0, 10,
    transferEncoding: "gzip, chunked", hasContentLength: false);
var conflictingFraming = serverPolicy.ValidateRequest("", null, 0, 10,
    transferEncoding: "chunked", hasContentLength: true);
if (!acceptedRequest.Allowed || acceptedRequest.Status != 200 || rejectedRequest.Status != 401 ||
    oversizedRequest.Status != 413 || unsupportedFraming.Allowed || unsupportedFraming.Status != 400 ||
    conflictingFraming.Allowed || conflictingFraming.Status != 400)
    throw new InvalidOperationException("Rust HTTP server policy validation is inconsistent.");
var plannedRoute = serverPolicy.PlanRoute("GET", "/stream?prompt=hello+world&format=ndjson");
if (plannedRoute.Action != "stream" || plannedRoute.Prompt != "hello world" || !plannedRoute.Ndjson)
    throw new InvalidOperationException("Rust HTTP route planning is inconsistent.");
if (evaluation.NormalizeConcurrency() != 4 || evaluation.NormalizeConcurrency(0) != 1 ||
    evaluation.NormalizeConcurrency(3) != 3)
    throw new InvalidOperationException("Rust evaluation concurrency normalization is inconsistent.");
var evalCase = evaluation.EvaluateCase(System.Text.Json.JsonSerializer.SerializeToElement(new
{
    content = "status: ready", history = Array.Empty<object>(), duration_ms = 4,
    total_tokens = 8, total_cost_usd = 0, expected_output_contains = "ready"
}));
Console.WriteLine($"Rust evaluation case passed: {evalCase.GetProperty("passed").GetBoolean()}");
var failedEvaluator = new AgentEvaluator(evaluation, (_, _) =>
    Task.FromException<System.Text.Json.JsonElement>(new InvalidOperationException(new string('é', 4100))));
var failedEvaluationCase = await failedEvaluator.RunCaseAsync(new EvalCase { Input = "Fail", Id = "failed-case" });
if (failedEvaluationCase.GetProperty("passed").GetBoolean() ||
    failedEvaluationCase.GetProperty("failure_reasons")[0].GetString()!.Length != "Execution exception: ".Length + 4096)
    throw new InvalidOperationException("Rust evaluation failure result shape is inconsistent.");
using (var cancelledEvaluation = new CancellationTokenSource())
{
    cancelledEvaluation.Cancel();
    var cancelledEvaluator = new AgentEvaluator(evaluation, (_, token) => Task.FromCanceled<System.Text.Json.JsonElement>(token));
    try
    {
        await cancelledEvaluator.RunCaseAsync(new EvalCase { Input = "Cancel" }, cancelledEvaluation.Token);
        throw new InvalidOperationException("Expected cancelled evaluation to propagate cancellation.");
    }
    catch (OperationCanceledException) { }
}
using (var activeEvaluationCancellation = new CancellationTokenSource())
{
    var callbackStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var cancellableEvaluator = new AgentEvaluator(evaluation, async (_, token) =>
    {
        callbackStarted.TrySetResult();
        await Task.Delay(Timeout.Infinite, token);
        return default;
    });
    var activeEvaluation = cancellableEvaluator.RunCaseAsync(
        new EvalCase { Input = "Cancel while running", Id = "active-cancel-case" },
        activeEvaluationCancellation.Token);
    await callbackStarted.Task.WaitAsync(TimeSpan.FromSeconds(5));
    activeEvaluationCancellation.Cancel();
    try
    {
        await activeEvaluation;
        throw new InvalidOperationException("Expected active evaluation cancellation to propagate.");
    }
    catch (OperationCanceledException) { }
}
using (var suiteCancellation = new CancellationTokenSource())
{
    var bothStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var bothStopped = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var startedCount = 0;
    var stoppedCount = 0;
    var suiteEvaluator = new AgentEvaluator(evaluation, async (_, token) =>
    {
        if (Interlocked.Increment(ref startedCount) == 2) bothStarted.TrySetResult();
        try
        {
            await Task.Delay(Timeout.Infinite, token);
            return default;
        }
        finally
        {
            if (Interlocked.Increment(ref stoppedCount) == 2) bothStopped.TrySetResult();
        }
    });
    var suiteRun = suiteEvaluator.RunCasesAsync(
        [new EvalCase { Input = "one" }, new EvalCase { Input = "two" }],
        concurrency: 2, cancellationToken: suiteCancellation.Token);
    await bothStarted.Task.WaitAsync(TimeSpan.FromSeconds(5));
    suiteCancellation.Cancel();
    try
    {
        await suiteRun;
        throw new InvalidOperationException("Expected suite cancellation to propagate.");
    }
    catch (OperationCanceledException) { }
    await bothStopped.Task.WaitAsync(TimeSpan.FromSeconds(5));
    if (startedCount != 2 || stoppedCount != 2)
        throw new InvalidOperationException("Evaluation cancellation did not stop every active case.");
}
{
    var database = Path.Combine(Path.GetTempPath(), $"ish-eval-run-claim-{Guid.NewGuid():N}.sqlite");
    var firstHandle = client.Call("persistence.create", new { path = database, mode = "DiskSync" })
        .GetProperty("handle").GetString()!;
    var secondHandle = client.Call("persistence.create", new { path = database, mode = "DiskSync" })
        .GetProperty("handle").GetString()!;
    var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var release = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var secondCalls = 0;
    var firstEvaluator = new AgentEvaluator(evaluation, async (_, _) =>
    {
        started.TrySetResult();
        await release.Task;
        return JsonSerializer.SerializeToElement(new { content = "answer", history = Array.Empty<object>(), total_tokens = 1, total_cost_usd = 0.0 });
    });
    var secondEvaluator = new AgentEvaluator(evaluation, (_, _) =>
    {
        Interlocked.Increment(ref secondCalls);
        return Task.FromResult(JsonSerializer.SerializeToElement(new { content = "answer", history = Array.Empty<object>(), total_tokens = 1, total_cost_usd = 0.0 }));
    });
    try
    {
        var firstRun = firstEvaluator.RunCasesAsync(
            [new EvalCase { Id = "first", Input = "first", ExpectedOutputContains = "answer" }],
            captureArtifact: true, persistenceHandle: firstHandle, runId: "shared-run-id");
        await started.Task.WaitAsync(TimeSpan.FromSeconds(5));
        try
        {
            await secondEvaluator.RunCasesAsync([new EvalCase { Id = "second", Input = "second" }],
                captureArtifact: true, persistenceHandle: secondHandle, runId: "shared-run-id");
            throw new InvalidOperationException("A duplicate evaluation run ID was allowed to start callbacks.");
        }
        catch (IshException error) when (error.Message.Contains("already in progress", StringComparison.Ordinal)) { }
        if (secondCalls != 0)
            throw new InvalidOperationException("The duplicate evaluation run dispatched its callback before rejection.");
        release.SetResult();
        var completed = await firstRun;
        if (completed.GetProperty("passed").GetInt32() != 1)
            throw new InvalidOperationException("The evaluation run holding the claim did not complete.");
        if (completed.GetProperty("artifact").GetRawText() !=
            evaluation.GetRun(firstHandle, "shared-run-id")?.GetRawText())
            throw new InvalidOperationException("The returned and persisted evaluation artifacts differ.");
        Console.WriteLine("C# evaluation run claim: duplicate callbacks rejected before dispatch");
    }
    finally
    {
        release.TrySetResult();
        client.Call("handle.close", new { handle = firstHandle });
        client.Call("handle.close", new { handle = secondHandle });
        File.Delete(database);
        File.Delete(database + "-wal");
        File.Delete(database + "-shm");
    }
}
var evaluationPersistence = client.Call("persistence.create", new { mode = "Memory" }).GetProperty("handle").GetString()!;
using (var evaluationInput = System.Text.Json.JsonDocument.Parse("""
       [{"id":"csharp-eval","observed":{"content":"status: ready","history":[],"duration_ms":4,"total_tokens":8,"total_cost_usd":0},"expected":{"expected_output_contains":"ready"}}]
       """))
{
    var artifact = evaluation.BuildArtifact(evaluationInput.RootElement.EnumerateArray().Select(item => item.Clone()).ToArray());
    var saved = evaluation.SaveRun(evaluationPersistence, "csharp-eval-run", artifact);
    var unchanged = evaluation.Diff(artifact, artifact).GetProperty("changed").GetArrayLength();
    if (unchanged != 0) throw new InvalidOperationException("Identical evaluation artifacts should have no changed cases.");
    var duplicateRunCalls = 0;
    var duplicateRunEvaluator = new AgentEvaluator(evaluation, (_, _) =>
    {
        duplicateRunCalls++;
        return Task.FromResult(System.Text.Json.JsonSerializer.SerializeToElement(new
        {
            content = "unused", history = Array.Empty<object>(), total_tokens = 0, total_cost_usd = 0.0
        }));
    });
    try
    {
        await duplicateRunEvaluator.RunCasesAsync(
            [new EvalCase { Input = "Should not execute" }], persistenceHandle: evaluationPersistence,
            runId: "csharp-eval-run");
        throw new InvalidOperationException("Expected duplicate evaluation run ID to be rejected before execution.");
    }
    catch (ArgumentException error) when (error.Message.Contains("already exists", StringComparison.Ordinal))
    {
        if (duplicateRunCalls != 0)
            throw new InvalidOperationException("Duplicate evaluation run ID executed the agent callback.");
    }
    Console.WriteLine($"Rust evaluation run saved: {saved.GetProperty("artifact_version").GetInt32()}");
}
client.Call("handle.close", new { handle = evaluationPersistence });

var subagentSupport = new SubagentSupport(client);
var subagentSchema = subagentSupport.TaskSchema(new Dictionary<string, string> { ["analyst"] = "Analyze data" });
var portableSubagentRequest = new AgentRunRequest
{
    Model = new AgentModel { Provider = "openai_chat", Name = "gpt-4o-mini" },
    Preset = "nano",
    SystemPrompt = "Coordinate the analysis.",
    UserPrompt = "Analyze the report.",
    Subagents = [new AgentSubagent
    {
        Name = "analyst",
        Description = "Analyze the report data",
        Instructions = "Check the totals.",
        Model = new AgentModel { Provider = "openai_responses", Name = "gpt-4o-mini" },
        Tools = ["lookup"],
        MaxTurns = 6,
        MaxDepth = 2,
        PassByReference = true,
        Subagents = [new AgentSubagent { Name = "fact_checker", Description = "Verify extracted facts" }]
    }]
};
var subagentValidation = client.Call("abi.validate", new { operation = "agent.run", payload = portableSubagentRequest });
var cascadeRequest = new AgentRunRequest
{
    Model = new ModelCascade([
        new AgentModel { Provider = "openai_chat", Name = "primary", Temperature = 0.2 },
        new AgentModel { Provider = "anthropic", Name = "backup", RetryAttempts = 1 }
    ]).ToAgentModel(),
    SystemPrompt = "Check provider fallback configuration.",
    UserPrompt = "Validate this request."
};
var cascadeValidation = client.Call("abi.validate", new { operation = "agent.run", payload = cascadeRequest });
if (!cascadeValidation.GetProperty("valid").GetBoolean())
    throw new InvalidOperationException("Typed model cascade did not produce a valid Rust agent request.");
try
{
    client.Run(new AgentRunRequest
    {
        Model = new AgentModel { Provider = "openai_chat", Name = "gpt-4o-mini" },
        SystemPrompt = "Coordinate.",
        UserPrompt = "Delegate this task.",
        Subagents = [new AgentSubagent { Name = "reviewer", MaxTurns = 0 }]
    });
    throw new InvalidOperationException("Expected Rust to reject an invalid portable subagent limit.");
}
catch (IshException error) when (error.Message.Contains("max_turns must be a positive integer", StringComparison.Ordinal))
{
    Console.WriteLine("Rust portable subagent limit validation: completed");
}
using (var emptyProviders = JsonDocument.Parse("[]"))
{
    try
    {
        client.Run(new AgentRunRequest
        {
            Model = new AgentModel { Provider = "openai_chat", Name = "gpt-4o-mini" },
            SystemPrompt = "Coordinate.",
            UserPrompt = "Delegate this task.",
            Subagents = [new AgentSubagent
            {
                Name = "reviewer",
                Model = new AgentModel { Providers = emptyProviders.RootElement.Clone() }
            }]
        });
        throw new InvalidOperationException("Expected Rust to reject an empty child model cascade.");
    }
    catch (IshException error) when (error.Message.Contains("providers must not be empty", StringComparison.Ordinal))
    {
        Console.WriteLine("Rust portable child model validation: completed");
    }
}

var modelPortProbe = new TcpListener(IPAddress.Loopback, 0);
modelPortProbe.Start();
var modelPort = ((IPEndPoint)modelPortProbe.LocalEndpoint).Port;
modelPortProbe.Stop();
using (var mockModelServer = new HttpListener())
{
    mockModelServer.Prefixes.Add($"http://127.0.0.1:{modelPort}/");
    mockModelServer.Start();
    var requestedModels = new List<string>();
    var childPrompt = "";
    var grandchildPrompt = "";
    var mockServerTask = Task.Run(async () =>
    {
        for (var requestNumber = 0; requestNumber < 3; requestNumber++)
        {
            var context = await mockModelServer.GetContextAsync();
            using var body = await JsonDocument.ParseAsync(context.Request.InputStream);
            var model = body.RootElement.GetProperty("model").GetString()!;
            requestedModels.Add(model);
            if (model == "child-test-model")
            {
                childPrompt = string.Join("\n", body.RootElement.GetProperty("messages").EnumerateArray()
                    .Where(message => message.GetProperty("role").GetString() == "user")
                    .Select(message => message.GetProperty("content").GetString()));
            }
            if (model == "grandchild-test-model")
            {
                grandchildPrompt = string.Join("\n", body.RootElement.GetProperty("messages").EnumerateArray()
                    .Where(message => message.GetProperty("role").GetString() == "user")
                    .Select(message => message.GetProperty("content").GetString()));
            }
            Console.WriteLine($"Mock subagent model request: {model}");
            var isParent = model == "parent-test-model";
            var isChild = model == "child-test-model";
            var dispatchRequest = (isParent || isChild) && requestedModels.Count(name => name == model) == 1;
            var responseBody = dispatchRequest
                ? JsonSerializer.Serialize(new
                {
                    choices = new[] { new { message = new
                    {
                        role = "assistant",
                        content = (string?)null,
                        tool_calls = new[] { new
                        {
                            id = "call_child", type = "function",
                            function = new { name = "task", arguments = JsonSerializer.Serialize(new
                            {
                                subagent_name = isParent ? "reviewer" : "verifier",
                                prompt = isParent ? "Review invoice_data" : "Verify invoice_data"
                            }) }
                        } }
                    } } },
                    usage = new { prompt_tokens = 1, completion_tokens = 1 }
                })
                : JsonSerializer.Serialize(new
                {
                    choices = new[] { new { message = new
                    {
                        role = "assistant",
                        content = "Grandchild verified invoice_data."
                    } } },
                    usage = new { prompt_tokens = 1, completion_tokens = 1 }
                });
            var bytes = System.Text.Encoding.UTF8.GetBytes(responseBody);
            context.Response.ContentType = "application/json";
            context.Response.ContentLength64 = bytes.Length;
            await context.Response.OutputStream.WriteAsync(bytes);
            context.Response.Close();
        }
    });
    var mockBaseUrl = $"http://127.0.0.1:{modelPort}/v1";
using var portableTraceStore = new PersistenceStore(client);
    var nestedRun = client.Run(new AgentRunRequest
    {
        AgentName = "portable-parent",
        TraceId = "portable-subagent-trace",
        PersistenceHandle = portableTraceStore.Handle,
        Model = new AgentModel { Provider = "openai_chat", Name = "parent-test-model", ApiKey = "test", BaseUrl = mockBaseUrl, Timeout = 5, RetryAttempts = 1 },
        SystemPrompt = "Coordinate the review.",
        UserPrompt = "Review invoice_data in the source document.",
        MaxTurns = 3,
        InitialSourceData = JsonSerializer.SerializeToElement(new
        {
            invoice_data = "invoice total = 42",
            unrelated_notes = "private unrelated notes"
        }),
        Subagents = [new AgentSubagent
        {
            Name = "reviewer",
            Description = "Review source evidence",
            ReturnDirect = true,
            Model = new AgentModel { Provider = "openai_chat", Name = "child-test-model", ApiKey = "test", BaseUrl = mockBaseUrl, Timeout = 5, RetryAttempts = 1 },
            Tools = [],
            Subagents = [new AgentSubagent
            {
                Name = "verifier",
                Instructions = "Verify invoice records.",
                ReturnDirect = true,
                Model = new AgentModel { Provider = "openai_chat", Name = "grandchild-test-model", ApiKey = "test", BaseUrl = mockBaseUrl, Timeout = 5, RetryAttempts = 1 },
                Tools = []
            }]
        }]
    });
    await mockServerTask.WaitAsync(TimeSpan.FromSeconds(10));
    if (nestedRun.GetProperty("content").GetString() != "Grandchild verified invoice_data." ||
        requestedModels.Count(name => name == "parent-test-model") != 1 ||
        requestedModels.Count(name => name == "child-test-model") != 1 ||
        requestedModels.Count(name => name == "grandchild-test-model") != 1 ||
        !childPrompt.Contains("invoice total = 42", StringComparison.Ordinal) ||
        childPrompt.Contains("private unrelated notes", StringComparison.Ordinal) ||
        childPrompt.Contains("unrelated_notes", StringComparison.Ordinal) ||
        !grandchildPrompt.Contains("invoice total = 42", StringComparison.Ordinal) ||
        grandchildPrompt.Contains("private unrelated notes", StringComparison.Ordinal) ||
        grandchildPrompt.Contains("unrelated_notes", StringComparison.Ordinal))
        throw new InvalidOperationException($"Rust portable subagent dispatch did not use the child model: {string.Join(",", requestedModels)}");
    Console.WriteLine("Rust portable subagent child-model dispatch: completed");
    var traceSpans = portableTraceStore.ListSpans("portable-subagent-trace");
    foreach (var childName in new[] { "reviewer", "verifier" })
    {
        var childRunSpan = traceSpans.EnumerateArray().FirstOrDefault(span =>
            span.GetProperty("name").GetString() == childName &&
            span.GetProperty("entity_type").GetString() == "agent_run");
        if (childRunSpan.ValueKind == JsonValueKind.Undefined ||
            !childRunSpan.TryGetProperty("parent_span_id", out var parentSpanId) ||
            !traceSpans.EnumerateArray().Any(span => span.GetProperty("span_id").GetString() == parentSpanId.GetString()))
            throw new InvalidOperationException($"Portable {childName} trace was missing its persisted parent span link.");
    }
    Console.WriteLine("C# portable child and grandchild trace links: completed");
}

var cancellationPortProbe = new TcpListener(IPAddress.Loopback, 0);
cancellationPortProbe.Start();
var cancellationPort = ((IPEndPoint)cancellationPortProbe.LocalEndpoint).Port;
cancellationPortProbe.Stop();
using (var cancellationServer = new HttpListener())
{
    cancellationServer.Prefixes.Add($"http://127.0.0.1:{cancellationPort}/");
    cancellationServer.Start();
    var childStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var releaseChild = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    var parentModelCalls = 0;
    var mockServerTask = Task.Run(async () =>
    {
        for (var requestNumber = 0; requestNumber < 2; requestNumber++)
        {
            var context = await cancellationServer.GetContextAsync();
            using var body = await JsonDocument.ParseAsync(context.Request.InputStream);
            var model = body.RootElement.GetProperty("model").GetString();
            Console.WriteLine($"Mock cancellation model request: {model}");
            var modelCall = model == "parent-cancel-model" ? Interlocked.Increment(ref parentModelCalls) : 0;
            var responseBody = modelCall == 1
                ? """{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_reviewer","type":"function","function":{"name":"task","arguments":"{\"subagent_name\":\"reviewer\",\"prompt\":\"Review invoice_data\"}"}}]}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"""
                : modelCall == 2
                    ? await ChildResponseAsync(childStarted, releaseChild)
                    : """{"choices":[{"message":{"role":"assistant","content":"parent completed"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}""";
            var bytes = System.Text.Encoding.UTF8.GetBytes(responseBody);
            try
            {
                context.Response.ContentType = "application/json";
                context.Response.ContentLength64 = bytes.Length;
                await context.Response.OutputStream.WriteAsync(bytes);
            }
            catch (HttpListenerException) { }
            finally { context.Response.Close(); }
        }
    });

    static async Task<string> ChildResponseAsync(TaskCompletionSource childStarted, TaskCompletionSource releaseChild)
    {
        childStarted.TrySetResult();
        await releaseChild.Task.WaitAsync(TimeSpan.FromSeconds(5));
        return """{"choices":[{"message":{"role":"assistant","content":"child completed"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}""";
    }

    using var cancellation = new CancellationTokenSource();
    var cancellationBaseUrl = $"http://127.0.0.1:{cancellationPort}/v1";
    var cancellationRun = Task.Run(() => client.Run(new AgentRunRequest
    {
        AgentName = "portable-cancellation-parent",
        Model = new AgentModel { Provider = "openai_chat", Name = "parent-cancel-model", ApiKey = "test", BaseUrl = cancellationBaseUrl, Timeout = 5, RetryAttempts = 1 },
        SystemPrompt = "Coordinate the review.",
        UserPrompt = "Coordinate the review.",
        MaxTurns = 3,
        Subagents = [new AgentSubagent
        {
            Name = "reviewer",
            Tools = []
        }]
    }, cancellation.Token));

    var dispatchOrExit = await Task.WhenAny(childStarted.Task, cancellationRun);
    if (dispatchOrExit != childStarted.Task)
    {
        try { await cancellationRun; }
        catch (Exception error) { throw new InvalidOperationException("Parent run failed before reaching the child model.", error); }
        throw new InvalidOperationException("Parent run completed before reaching the child model.");
    }
    cancellation.Cancel();
    releaseChild.TrySetResult();
    try
    {
        await cancellationRun.WaitAsync(TimeSpan.FromSeconds(5));
        throw new InvalidOperationException("Expected cancellation to interrupt the nested child model call.");
    }
    catch (IshException)
    {
        Console.WriteLine("C# run cancellation propagated into portable child: completed");
    }
    await mockServerTask.WaitAsync(TimeSpan.FromSeconds(5));
}

using (var subagentArguments = JsonDocument.Parse("""{"subagent_type":"analyst","description":"Review invoice"}"""))
{
    var normalized = subagentSupport.NormalizeTask(subagentArguments.RootElement);
    var prepared = subagentSupport.PrepareTask("Review invoice totals", new Dictionary<string, string>
    {
        ["invoice_data"] = "total = 12",
        ["unrelated_notes"] = "omit this"
    });
    var cycle = subagentSupport.CheckRecursion("parent", 1, ["parent"], 4);
    var depth = subagentSupport.CheckRecursion("child", 3, ["parent"], 3);
    if (!subagentValidation.GetProperty("valid").GetBoolean() ||
        !subagentSchema.GetProperty("properties").GetProperty("subagent_name").GetProperty("enum")[0].GetString()!.Equals("analyst", StringComparison.Ordinal) ||
        normalized.GetProperty("prompt").GetString() != "Review invoice" ||
        !prepared.Prompt.Contains("[Source Data — invoice_data]", StringComparison.Ordinal) ||
        prepared.SourceData.TryGetProperty("unrelated_notes", out _) ||
        cycle.GetProperty("allowed").GetBoolean() || cycle.GetProperty("reason").GetString() != "cycle" ||
        depth.GetProperty("allowed").GetBoolean() || depth.GetProperty("reason").GetString() != "depth")
        throw new InvalidOperationException("Rust-backed subagent task preparation failed.");
    Console.WriteLine("Rust-backed subagent task schema and context preparation: completed");
}

var httpStreamCancellationObserved = false;
var httpEventCancellationObserved = false;
await using (var httpServer = new AgentHttpServer(client, new HttpAgentAdapter
{
    Name = "http-test-agent",
    RunAsync = (prompt, _) => ValueTask.FromResult<JsonNode?>(new JsonObject { ["content"] = $"received:{prompt}" }),
    StreamAsync = (prompt, token) => HttpTestStream(prompt, token, () => httpStreamCancellationObserved = true),
    EventsAsync = (topic, token) => HttpTestEvents(topic, token, () => httpEventCancellationObserved = true)
}, port: 0, authToken: "server-secret"))
{
    var address = await httpServer.StartAsync();
    using var httpClient = new HttpClient();
    using var denied = await httpClient.GetAsync(new Uri(address, "health"));
    using var healthRequest = new HttpRequestMessage(HttpMethod.Get, new Uri(address, "health"));
    healthRequest.Headers.Authorization = new System.Net.Http.Headers.AuthenticationHeaderValue("Bearer", "server-secret");
    using var health = await httpClient.SendAsync(healthRequest);
    using var runRequest = new HttpRequestMessage(HttpMethod.Post, new Uri(address, "run"));
    runRequest.Headers.Authorization = new System.Net.Http.Headers.AuthenticationHeaderValue("Bearer", "server-secret");
    runRequest.Content = new StringContent("{\"prompt\":\"hello\"}", System.Text.Encoding.UTF8, "application/json");
    using var run = await httpClient.SendAsync(runRequest);
    using var streamRequest = new HttpRequestMessage(HttpMethod.Get, new Uri(address, "stream?prompt=test"));
    streamRequest.Headers.Authorization = new System.Net.Http.Headers.AuthenticationHeaderValue("Bearer", "server-secret");
    streamRequest.Headers.Accept.ParseAdd("text/event-stream");
    using var stream = await httpClient.SendAsync(streamRequest);
    var streamBody = await stream.Content.ReadAsStringAsync();
    var healthBody = await health.Content.ReadAsStringAsync();
    var runBody = await run.Content.ReadAsStringAsync();
    if (denied.StatusCode != System.Net.HttpStatusCode.Unauthorized ||
        !healthBody.Contains("http-test-agent", StringComparison.Ordinal) ||
        !run.IsSuccessStatusCode || !runBody.Contains("received:hello", StringComparison.Ordinal) ||
        !stream.IsSuccessStatusCode || !streamBody.Contains("event: error", StringComparison.Ordinal) ||
        !streamBody.Contains("stream callback failed", StringComparison.Ordinal))
        throw new InvalidOperationException("C# agent HTTP transport did not use the shared Rust route planner.");

    using (var disconnectClient = new System.Net.Sockets.TcpClient())
    {
        await disconnectClient.ConnectAsync(address.Host, address.Port);
        var disconnectSocket = disconnectClient.GetStream();
        var request = $"GET /stream?prompt=disconnect HTTP/1.1\r\nHost: {address.Host}:{address.Port}\r\n" +
            "Authorization: Bearer server-secret\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n";
        await disconnectSocket.WriteAsync(System.Text.Encoding.ASCII.GetBytes(request));
        await disconnectSocket.ReadAtLeastAsync(new byte[4096], 1);
    }
    for (var attempt = 0; attempt < 100 && !httpStreamCancellationObserved; attempt++)
        await Task.Delay(10);
    if (!httpStreamCancellationObserved)
        throw new InvalidOperationException("C# HTTP stream callback did not receive client-disconnect cancellation.");

    using (var eventClient = new System.Net.Sockets.TcpClient())
    {
        await eventClient.ConnectAsync(address.Host, address.Port);
        var eventSocket = eventClient.GetStream();
        var request = $"GET /events?topic=watch HTTP/1.1\r\nHost: {address.Host}:{address.Port}\r\n" +
            "Authorization: Bearer server-secret\r\nConnection: close\r\n\r\n";
        await eventSocket.WriteAsync(System.Text.Encoding.ASCII.GetBytes(request));
        await eventSocket.ReadAtLeastAsync(new byte[4096], 1);
    }
    for (var attempt = 0; attempt < 100 && !httpEventCancellationObserved; attempt++)
        await Task.Delay(10);
    if (!httpEventCancellationObserved)
        throw new InvalidOperationException("C# HTTP event callback did not receive client-disconnect cancellation.");
    await httpServer.StopAsync();
    Console.WriteLine("Rust-routed C# agent HTTP server: completed");
}

await using (var timeoutServer = new AgentHttpServer(client, new HttpAgentAdapter
{
    Name = "timeout-test-agent",
    RunAsync = (_, _) => throw new InvalidOperationException("Timed out request reached the agent callback.")
}, port: 0, requestTimeout: TimeSpan.FromMilliseconds(200)))
{
    var address = await timeoutServer.StartAsync();
    using var slowClient = new System.Net.Sockets.TcpClient();
    await slowClient.ConnectAsync(address.Host, address.Port);
    var socket = slowClient.GetStream();
    var partialRequest = $"POST /run HTTP/1.1\r\nHost: {address.Host}:{address.Port}\r\n" +
        "Content-Type: application/json\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{}";
    await socket.WriteAsync(System.Text.Encoding.ASCII.GetBytes(partialRequest));
    var response = new byte[2048];
    using var responseBuffer = new MemoryStream();
    int responseLength;
    while ((responseLength = await socket.ReadAsync(response)) > 0)
        responseBuffer.Write(response, 0, responseLength);
    var responseText = System.Text.Encoding.UTF8.GetString(responseBuffer.ToArray());
    if (!responseText.StartsWith("HTTP/1.1 408", StringComparison.Ordinal) ||
        !responseText.Contains("Request timed out", StringComparison.Ordinal))
        throw new InvalidOperationException("C# HTTP adapter did not return a timeout response for an incomplete body.");
    foreach (var malformedFraming in new[] { "Transfer-Encoding: gzip, chunked\r\n" })
    {
        using var malformedClient = new System.Net.Sockets.TcpClient();
        await malformedClient.ConnectAsync(address.Host, address.Port);
        var malformedSocket = malformedClient.GetStream();
        var malformedRequest = $"POST /run HTTP/1.1\r\nHost: {address.Host}:{address.Port}\r\n" +
            malformedFraming + "Connection: close\r\n\r\n0\r\n\r\n";
        await malformedSocket.WriteAsync(System.Text.Encoding.ASCII.GetBytes(malformedRequest));
        using var malformedResponseBuffer = new MemoryStream();
        while ((responseLength = await malformedSocket.ReadAsync(response)) > 0)
            malformedResponseBuffer.Write(response, 0, responseLength);
        var malformedResponse = System.Text.Encoding.UTF8.GetString(malformedResponseBuffer.ToArray());
        if (!malformedResponse.StartsWith("HTTP/1.1 400", StringComparison.Ordinal))
            throw new InvalidOperationException($"C# HTTP adapter accepted unsupported or conflicting request framing: {malformedResponse}");
    }
    Console.WriteLine("C# HTTP body timeout: completed");
}

static async IAsyncEnumerable<JsonNode> HttpTestStream(string prompt,
    [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken token, Action onCancelled)
{
    yield return new JsonObject { ["type"] = "delta", ["text"] = "first" };
    if (prompt == "disconnect")
    {
        try
        {
            await Task.Delay(Timeout.Infinite, token);
        }
        finally { if (token.IsCancellationRequested) onCancelled(); }
    }
    await Task.Yield();
    throw new InvalidOperationException("stream callback failed");
}

static async IAsyncEnumerable<JsonNode> HttpTestEvents(string topic,
    [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken token, Action onCancelled)
{
    try
    {
        while (true)
        {
            token.ThrowIfCancellationRequested();
            yield return new JsonObject { ["topic"] = topic, ["payload"] = new string('x', 131_072) };
            await Task.Yield();
        }
    }
    finally { if (token.IsCancellationRequested) onCancelled(); }
}

var dotnet = Environment.ProcessPath ?? throw new InvalidOperationException("Could not locate the .NET host executable.");
var exampleAssembly = Assembly.GetExecutingAssembly().Location;
var mcpCommand = Path.GetFileNameWithoutExtension(dotnet).Equals("dotnet", StringComparison.OrdinalIgnoreCase)
    ? new[] { dotnet, exampleAssembly, "--mcp-stdio-test-server" }
    : new[] { dotnet, "--mcp-stdio-test-server" };
using (var mcpTransport = McpTransportClient.Stdio(client, mcpCommand))
{
    if (mcpTransport.ListTools().Single().GetProperty("name").GetString() != "echo" ||
        mcpTransport.CallTool("echo", new { value = 7 }) != "shared transport works")
        throw new InvalidOperationException("C# MCP transport wrapper did not complete the Rust-owned stdio session.");
    mcpTransport.Notify("notifications/initialized");
    Console.WriteLine("Rust-backed MCP stdio client: completed");
}

// Agent.Run uses Rust-operation-backed tools. Supply credentials through the
// model's api_key field or the environment variables documented by ish-core.
if (Environment.GetEnvironmentVariable("OPENAI_API_KEY") is { Length: > 0 } apiKey)
{
    var request = new AgentRunRequest
    {
        Model = new AgentModel { Provider = "openai_chat", Name = "gpt-4o-mini", ApiKey = apiKey },
        SystemPrompt = "Answer concisely.",
        UserPrompt = "What is 2 + 2?"
    };
    Console.WriteLine(client.Run(request));
}
