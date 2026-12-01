using System.Text.Json;

namespace Ish.Harness;

/// <summary>Last-write-wins shared scratchpad backed by Rust.</summary>
public sealed class LwwScratchpad : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;

    public LwwScratchpad(IshClient client, string nodeId = "default")
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _handle = _client.Call("scratchpad.create", new { node_id = nodeId }).GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a scratchpad handle.");
    }

    public void Set(string key, object? value, double? timestamp = null)
    {
        EnsureOpen();
        _client.Call("scratchpad.set", new { handle = _handle, key, value, timestamp });
    }

    public JsonElement? Get(string key)
    {
        EnsureOpen();
        var value = _client.Call("scratchpad.get", new { handle = _handle, key }).GetProperty("value");
        return value.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined ? null : value.Clone();
    }

    public JsonElement Export()
    {
        EnsureOpen();
        return _client.Call("scratchpad.export", new { handle = _handle });
    }

    public int Merge(object entries)
    {
        EnsureOpen();
        return _client.Call("scratchpad.merge", new { handle = _handle, entries }).GetProperty("merged").GetInt32();
    }

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }

    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_disposed, this);
}
