// Shim.Protocols.cs is TEST-HARNESS GLUE, not SDK code (see Shim.cs). Adapters over the generated host classes
// (McpServer, A2ARouter, ACPServer) and the generated McpTransportHandle. They only reshape the runner's arguments and
// results: Rust decides when a host callback is needed and what its result means.

using System.Text.Json;
using Ish.Harness;
using Gen = Ish.Harness;

namespace Ish.Conformance.Glue;

public sealed class AGUIEvent
{
    private readonly IshClient _client;
    public string EventType { get; }
    public JsonElement Data { get; }
    public double Timestamp { get; }

    public AGUIEvent(IshClient client, string eventType, JsonElement data, double? timestamp = null)
    {
        _client = client;
        EventType = eventType;
        Data = data.Clone();
        Timestamp = J.El(client.G.AguiEventValidate(J.Req<AguiEventValidateRequest>(new { event_type = eventType, data = Data, timestamp }))).GetProperty("timestamp").GetDouble();
    }

    public string ToSse() => J.El(_client.G.AguiEventSse(J.Req<AguiEventSseRequest>(new { event_type = EventType, data = Data, timestamp = Timestamp }))).GetProperty("sse").GetString()!;
}

/// <summary>The runner's A2A router over the generated Gen.A2ARouter: Rust routes and records, the generated class runs the
/// endpoint handler Rust names. Only the runner's result shapes are adapted here.</summary>
public sealed class A2ARouter : IDisposable
{
    private readonly Gen.A2ARouter _router;

    public A2ARouter(IshClient client, int? maxMessages = null, long? maxBytes = null) => _router = new Gen.A2ARouter(client.G, maxMessages, maxBytes);

    public void RegisterEndpoint(string name, Func<JsonElement, ValueTask<object?>> handler) =>
        _router.RegisterEndpoint(name, (message, _) => handler(message).AsTask().GetAwaiter().GetResult());

    /// <summary>The endpoint's answer when Rust dispatched the message, otherwise Rust's route answer.</summary>
    public ValueTask<object?> RequestAsync(string sender, string recipient, string action, object? payload)
    {
        var sent = _router.Request(sender, recipient, action, payload);
        if (sent.Status != A2aMessageSendResponseStatus.Dispatched) return ValueTask.FromResult<object?>(J.El(sent));
        var result = J.El(sent.Result);
        return ValueTask.FromResult<object?>(result.ValueKind == JsonValueKind.String ? result.GetString() : result);
    }

    public IReadOnlyList<JsonElement> History(int? limit = null) => _router.History(limit: limit).Select(J.El).ToArray();

    public void Dispose() => _router.Dispose();
}

/// <summary>The runner's ACP server over the generated Gen.ACPServer.</summary>
public sealed class ACPServer : IDisposable
{
    private readonly Gen.ACPServer _server;

    public ACPServer(IshClient client, Func<string, Task<string>> runAgent)
    {
        _server = new Gen.ACPServer(client.G);
        _server.SetRunner((Gen.ACPAgentRunner)((prompt, _, _) => runAgent(prompt).GetAwaiter().GetResult()));
    }

    public Task<JsonElement> HandleMessageAsync(string line) =>
        Task.FromResult(_server.HandleRPC(line) ?? throw new InvalidOperationException("Rust returned no ACP response"));

    public string? SessionStatus(string sessionId) => _server.SessionStatus(sessionId);

    public void Dispose() => _server.Dispose();
}

public sealed record McpServerTool(string Name, Func<JsonElement, CancellationToken, ValueTask<object?>> Handler,
    string? Description = null, JsonElement? InputSchema = null, JsonElement? OutputSchema = null);

/// <summary>The runner's MCP server over the generated Gen.McpServer. Tools only: the runner serves no resources or prompts.</summary>
public sealed class McpServer
{
    private readonly Gen.McpServer _server;

    public McpServer(IshClient client, IEnumerable<McpServerTool>? tools = null, string? name = null, string? version = null)
    {
        _server = new Gen.McpServer(client.G, name, version);
        foreach (var tool in tools ?? [])
        {
            var descriptor = new Dictionary<string, object?> { ["name"] = tool.Name };
            if (tool.Description is not null) descriptor["description"] = tool.Description;
            if (tool.InputSchema is not null) descriptor["inputSchema"] = tool.InputSchema;
            if (tool.OutputSchema is not null) descriptor["outputSchema"] = tool.OutputSchema;
            _server.AddTool(descriptor, (args, token) => tool.Handler(args, token).AsTask().GetAwaiter().GetResult());
        }
    }

    public ValueTask<JsonElement?> HandleRequestAsync(JsonElement request, CancellationToken cancellationToken = default) =>
        ValueTask.FromResult(J.ElOrNull(_server.HandleRequest(request, cancellationToken)));
}

public sealed class McpTransportClient : IDisposable
{
    private readonly RawHandle _h;
    private McpTransportClient(RawHandle handle) => _h = handle;

    public static McpTransportClient Stdio(IshClient client, IReadOnlyList<string> command, double? timeoutSeconds = null) =>
        new(RawHandle.Open(client.G, "McpTransportStartStdio", J.Req<McpTransportStartStdioRequest>(new { command, timeout = timeoutSeconds })));

    public static McpTransportClient Http(IshClient client, string url, IReadOnlyDictionary<string, string>? headers = null, double? timeoutSeconds = null) =>
        new(RawHandle.Open(client.G, "McpTransportStartHttp", J.Req<McpTransportStartHttpRequest>(new { url, headers, timeout = timeoutSeconds })));

    private JsonElement Call(string action, object? parameters = null) =>
        J.El((object)_h.Call("Call", J.Req<McpTransportCallRequest>(new { action, @params = parameters })));

    public IReadOnlyList<JsonElement> ListTools() => Call("list_tools").GetProperty("tools").EnumerateArray().Select(item => item.Clone()).ToArray();
    public string CallTool(string name, object? arguments = null) => Call("call_tool", new { name, arguments }).GetProperty("text").GetString()!;
    public JsonElement Request(string method, object? parameters = null) => Call("request", new { method, @params = parameters }).GetProperty("result").Clone();
    public void Notify(string method, object? parameters = null) => _h.Call("Notify", J.Req<McpTransportNotifyRequest>(new { method, @params = parameters }));
    private bool _closed;
    public void Dispose() { if (_closed) return; _closed = true; _h.Call("Close", new McpTransportCloseRequest()); }
}

/// <summary>The protocol probes every runner takes through its SDK's McpServer, A2ARouter and ACPServer (cases.json
/// mcp_acp_a2a_agui_portable_adapters): first-registration-wins duplicate tool names, the MCP stdio loop, the A2A send
/// response and the ACP turn result.</summary>
public static class ProtocolHostProbes
{
    /// <summary>CRLF framing, a blank line, a malformed line, a notification and a final line without a newline.</summary>
    public const string StdioInput = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\r\n\n{bad\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"dup\",\"arguments\":{}}}";

    public static (object DuplicateTools, object Stdio, object StdioAsync, JsonElement A2aSend) Run(IshClient client)
    {
        var server = new Gen.McpServer(client.G);
        foreach (var description in new[] { "first", "second" })
            server.AddTool(new Dictionary<string, object?> { ["name"] = "dup", ["description"] = description, ["inputSchema"] = new { type = "object" } }, (_, _) => description);
        var listed = J.El(server.HandleRequest(J.Value(new { jsonrpc = "2.0", id = 1, method = "tools/list" })));
        var called = J.El(server.HandleRequest(J.Value(new { jsonrpc = "2.0", id = 2, method = "tools/call", @params = new { name = "dup", arguments = new { } } })));
        using var input = new MemoryStream(System.Text.Encoding.UTF8.GetBytes(StdioInput));
        using var output = new MemoryStream();
        var handled = server.ServeStdio(input, output);
        var responses = System.Text.Encoding.UTF8.GetString(output.ToArray()).Split('\n', StringSplitOptions.RemoveEmptyEntries)
            .Select(line => JsonDocument.Parse(line).RootElement.Clone()).ToArray();
        using var asyncInput = new MemoryStream(System.Text.Encoding.UTF8.GetBytes(StdioInput));
        using var asyncOutput = new MemoryStream();
        var asyncHandled = server.ServeStdioAsync(asyncInput, asyncOutput).GetAwaiter().GetResult();
        var asyncResponses = System.Text.Encoding.UTF8.GetString(asyncOutput.ToArray()).Split('\n', StringSplitOptions.RemoveEmptyEntries)
            .Select(line => JsonDocument.Parse(line).RootElement.Clone()).ToArray();
        using var router = new Gen.A2ARouter(client.G);
        router.RegisterEndpoint("worker", (message, _) => $"received: {message.GetProperty("payload").GetProperty("task").GetString()}");
        var sent = J.El(router.Request("client", "worker", "delegate", new { task = "review" }));
        return (
            new { listed = listed.GetProperty("result").GetProperty("tools").EnumerateArray().Select(tool => tool.GetProperty("description").GetString()).ToArray(),
                  called = called.GetProperty("result").GetProperty("content")[0].GetProperty("text").GetString() },
            new { handled, responses },
            new { handled = asyncHandled, responses = asyncResponses },
            sent);
    }
}
