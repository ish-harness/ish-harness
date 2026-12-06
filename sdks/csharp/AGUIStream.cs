using System.Text.Json;

namespace Ish.Harness;

/// <summary>Shared Rust AG-UI stream with FIFO delivery.</summary>
public sealed class AGUIStream : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;

    public AGUIStream(IshClient client)
    {
        _client = client;
        _handle = client.Call("agui.stream.create", new { }).GetProperty("handle").GetString()!;
    }

    public double Emit(string eventType, JsonElement data, double? timestamp = null) =>
        _client.Call("agui.stream.emit", new { handle = _handle, event_type = eventType, data, timestamp })
            .GetProperty("timestamp").GetDouble();

    /// <summary>Read the next event, optionally waiting for an emit or close.</summary>
    public JsonElement Receive(long timeoutMs = 0) =>
        _client.Call("agui.stream.receive", new { handle = _handle, timeout_ms = timeoutMs });

    /// <summary>Finish the stream. Queued events remain available to receive.</summary>
    public void Close() => _client.Call("agui.stream.close", new { handle = _handle });

    /// <summary>Release the stream handle and discard any unread events.</summary>
    public void Dispose() => _client.Call("handle.close", new { handle = _handle });
}
