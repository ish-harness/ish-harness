using System.Text.Json;

namespace Ish.Harness;

/// <summary>Last-write-wins shared scratchpad backed by Rust.</summary>
public sealed class LwwScratchpad : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;

    public LwwScratchpad(IshClient client, string? nodeId = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var request = new Dictionary<string, object?>();
        if (nodeId is not null) request["node_id"] = nodeId;
        _handle = _client.Call("scratchpad.create", request).GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a scratchpad handle.");
    }

    public void Set(string key, object? value, double? timestamp = null)
    {
        _client.Call("scratchpad.set", new { handle = _handle, key, value, timestamp });
    }

    public JsonElement? Get(string key)
    {
        var value = _client.Call("scratchpad.get", new { handle = _handle, key }).GetProperty("value");
        return value.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined ? null : value.Clone();
    }

    public JsonElement Export()
    {
        return _client.Call("scratchpad.export", new { handle = _handle });
    }

    public int Merge(object entries)
    {
        return _client.Call("scratchpad.merge", new { handle = _handle, entries }).GetProperty("merged").GetInt32();
    }

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }
}
