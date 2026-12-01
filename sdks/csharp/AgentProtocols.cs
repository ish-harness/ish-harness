using System.Collections.Concurrent;
using System.Text.Json;
using System.Threading.Channels;

namespace Ish.Harness;

/// <summary>AG-UI event validated and encoded by the shared Rust runtime.</summary>
public sealed class AGUIEvent
{
    private readonly IshClient _client;
    public string EventType { get; }
    public JsonElement Data { get; }
    public double Timestamp { get; }
    public AGUIEvent(IshClient client, string eventType, JsonElement data, double? timestamp = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        EventType = eventType; Data = data.Clone();
        var validated = _client.Call("agui.event.validate", new { event_type = EventType, data = Data, timestamp });
        Timestamp = validated.GetProperty("timestamp").GetDouble();
    }
    public string ToSse() => _client.Call("agui.event.sse", new { event_type = EventType, data = Data, timestamp = Timestamp })
        .GetProperty("sse").GetString() ?? "";
}

/// <summary>Channel adapter for AG-UI event delivery; event rules and SSE encoding stay in Rust.</summary>
public sealed class AGUIStream : IAsyncDisposable
{
    private readonly IshClient _client;
    private readonly Channel<AGUIEvent> _channel = Channel.CreateUnbounded<AGUIEvent>();
    private bool _closed;
    public AGUIStream(IshClient client) => _client = client ?? throw new ArgumentNullException(nameof(client));
    public ValueTask EmitAsync(string eventType, JsonElement data, CancellationToken cancellationToken = default)
    {
        ObjectDisposedException.ThrowIf(_closed, this);
        return _channel.Writer.WriteAsync(new AGUIEvent(_client, eventType, data), cancellationToken);
    }
    public IAsyncEnumerable<AGUIEvent> Events(CancellationToken cancellationToken = default) => _channel.Reader.ReadAllAsync(cancellationToken);
    public async IAsyncEnumerable<string> SseStream([System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        await foreach (var item in Events(cancellationToken)) yield return item.ToSse();
    }
    public ValueTask DisposeAsync()
    {
        if (_closed) return ValueTask.CompletedTask;
        _closed = true; _channel.Writer.TryComplete(); return ValueTask.CompletedTask;
    }
}

/// <summary>Rust-backed A2A message history with C# endpoint callbacks.</summary>
public sealed class A2ARouter : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private readonly ConcurrentDictionary<string, Func<JsonElement, ValueTask<object?>>> _endpoints = new();
    private bool _disposed;
    public A2ARouter(IshClient client, int? maxMessages = null, long? maxBytes = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var options = new Dictionary<string, object?>();
        if (maxMessages is not null) options["max_messages"] = maxMessages.Value;
        if (maxBytes is not null) options["max_bytes"] = maxBytes.Value;
        _handle = client.Call("a2a.create", options).GetProperty("handle").GetString()!;
    }
    public void RegisterEndpoint(string name, Func<JsonElement, ValueTask<object?>> handler)
    {
        EnsureOpen();
        ArgumentNullException.ThrowIfNull(handler);
        _client.Call("a2a.endpoint.register", new { handle = _handle, name });
        _endpoints[name] = handler;
    }
    public JsonElement CreateMessage(string sender, string recipient, string action, object? payload, string? correlationId = null)
    {
        EnsureOpen(); return _client.Call("a2a.message.create", new { handle = _handle, sender, recipient, action, payload, correlation_id = correlationId }).GetProperty("message").Clone();
    }
    public async ValueTask<object?> SendAsync(JsonElement message)
    {
        EnsureOpen();
        var recipient = message.GetProperty("recipient").GetString() ?? "";
        var route = _client.Call("a2a.message.route", new { handle = _handle, message });
        var status = route.GetProperty("status").GetString();
        if (status == "unknown_recipient") throw new KeyNotFoundException(route.GetProperty("error").GetString());
        if (status != "dispatched") throw new InvalidOperationException(route.GetProperty("error").GetString());
        if (!_endpoints.TryGetValue(recipient, out var handler)) throw new InvalidOperationException("Rust A2A routing accepted an endpoint without a callback");
        return await handler(message).ConfigureAwait(false);
    }
    public ValueTask<object?> RequestAsync(string sender, string recipient, string action, object? payload) =>
        SendAsync(CreateMessage(sender, recipient, action, payload));
    public IReadOnlyList<JsonElement> History(string? correlationId = null, int? limit = null)
    {
        EnsureOpen();
        var request = new Dictionary<string, object?> { ["handle"] = _handle };
        if (correlationId is not null) request["correlation_id"] = correlationId;
        if (limit is not null) request["limit"] = limit;
        return _client.Call("a2a.history", request).GetProperty("messages").EnumerateArray().Select(item => item.Clone()).ToArray();
    }
    public void Clear() { EnsureOpen(); _client.Call("a2a.clear", new { handle = _handle }); }
    public void Dispose() { if (_disposed) return; _client.Call("handle.close", new { handle = _handle }); _endpoints.Clear(); _disposed = true; }
    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_disposed, this);
}

/// <summary>ACP JSON-RPC session protocol is shared in Rust; agent execution is a C# callback.</summary>
public sealed class ACPServer : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private readonly Func<string, Task<string>> _runAgent;
    private bool _disposed;
    public ACPServer(IshClient client, Func<string, Task<string>> runAgent)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _runAgent = runAgent ?? throw new ArgumentNullException(nameof(runAgent));
        _handle = client.Call("acp.create").GetProperty("handle").GetString()!;
    }
    public async Task<JsonElement> HandleMessageAsync(string line)
    {
        EnsureOpen();
        var dispatch = _client.Call("acp.handle_rpc", new { handle = _handle, request = line });
        if (!dispatch.GetProperty("needs_agent_prompt").GetBoolean()) return dispatch.GetProperty("response").Clone();
        var answer = await _runAgent(dispatch.GetProperty("prompt").GetString() ?? "").ConfigureAwait(false);
        return _client.Call("acp.complete_turn", new { request = line, response = answer, session_id = dispatch.GetProperty("session_id").GetString() });
    }
    public string? SessionStatus(string sessionId)
    {
        EnsureOpen(); var value = _client.Call("acp.session_status", new { handle = _handle, session_id = sessionId }).GetProperty("status");
        return value.ValueKind == JsonValueKind.Null ? null : value.GetString();
    }
    public void Dispose() { if (_disposed) return; _client.Call("handle.close", new { handle = _handle }); _disposed = true; }
    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_disposed, this);
}
