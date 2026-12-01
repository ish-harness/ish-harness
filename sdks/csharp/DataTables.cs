using System.Text.Json;

namespace Ish.Harness;

/// <summary>Process-local object identity store; values remain in the C# host.</summary>
public sealed class HostObjectTable
{
    private readonly object _gate = new();
    private readonly Dictionary<string, object?> _values = new(StringComparer.Ordinal);

    public int Count { get { lock (_gate) return _values.Count; } }

    public string Store(object? value, string? refId = null)
    {
        var id = string.IsNullOrEmpty(refId)
            ? Guid.NewGuid().ToString("N")
            : refId.StartsWith("$REF:", StringComparison.Ordinal) ? refId[5..] : refId;
        lock (_gate) _values[id] = value;
        return "$REF:" + id;
    }

    public object? Get(string reference, object? defaultValue = null)
    {
        lock (_gate) return _values.TryGetValue(Normalize(reference), out var value) ? value : defaultValue;
    }

    public bool Contains(string reference)
    {
        lock (_gate) return _values.ContainsKey(Normalize(reference));
    }

    public bool Delete(string reference)
    {
        lock (_gate) return _values.Remove(Normalize(reference));
    }

    public void Clear()
    {
        lock (_gate) _values.Clear();
    }

    private static string Normalize(string reference) =>
        reference.StartsWith("$REF:", StringComparison.Ordinal) ? reference[5..] : reference;
}

/// <summary>Content-addressed object table backed by Rust.</summary>
public sealed class ObjectTable : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;

    public ObjectTable(IshClient client)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _handle = _client.Call("data.object.create").GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return an object table handle.");
    }

    public string GetHandle()
    {
        EnsureOpen();
        return _handle;
    }

    public int Count
    {
        get
        {
            EnsureOpen();
            return _client.Call("data.object.len", new { handle = _handle }).GetProperty("count").GetInt32();
        }
    }

    public string Store(string text)
    {
        EnsureOpen();
        return _client.Call("data.object.store", new { handle = _handle, text }).GetProperty("reference").GetString() ?? "";
    }

    public string Store(byte[] bytes)
    {
        EnsureOpen();
        return _client.Call("data.object.store", new { handle = _handle, bytes = bytes.Select(value => (int)value).ToArray() })
            .GetProperty("reference").GetString() ?? "";
    }

    public byte[]? Get(string reference)
    {
        EnsureOpen();
        var bytes = _client.Call("data.object.get", new { handle = _handle, reference }).GetProperty("bytes");
        return bytes.ValueKind == JsonValueKind.Null
            ? null
            : bytes.EnumerateArray().Select(value => value.GetByte()).ToArray();
    }

    public string? GetString(string reference)
    {
        EnsureOpen();
        var text = _client.Call("data.object.get_str", new { handle = _handle, reference }).GetProperty("text");
        return text.ValueKind == JsonValueKind.Null ? null : text.GetString();
    }

    public bool Contains(string reference)
    {
        EnsureOpen();
        return _client.Call("data.object.contains", new { handle = _handle, reference }).GetProperty("contains").GetBoolean();
    }

    public void Clear()
    {
        EnsureOpen();
        _client.Call("data.object.clear", new { handle = _handle });
    }

    public bool Delete(string reference)
    {
        EnsureOpen();
        return _client.Call("data.object.delete", new { handle = _handle, reference }).GetProperty("deleted").GetBoolean();
    }

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }

    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_disposed, this);
}

public sealed record BlobData(string Reference, JsonElement Metadata);

/// <summary>Content-addressed blob table with metadata, backed by Rust.</summary>
public sealed class BlobTable : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;

    public BlobTable(IshClient client, string? directory = null, long? cacheCapacityBytes = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _handle = _client.Call("data.blob.create", new { directory, cache_capacity_bytes = cacheCapacityBytes }).GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a blob table handle.");
    }

    /// <summary>Returns the Rust handle for sharing this table with an agent run.</summary>
    public string GetHandle()
    {
        EnsureOpen();
        return _handle;
    }

    public BlobData Store(string text, string? mimeType = null, string? filename = null)
    {
        EnsureOpen();
        var result = _client.Call("data.blob.store", new { handle = _handle, text, mime_type = mimeType, filename });
        return new BlobData(result.GetProperty("reference").GetString() ?? "", result.GetProperty("metadata").Clone());
    }

    public BlobData Store(byte[] bytes, string mimeType = "application/octet-stream", string? filename = null)
    {
        EnsureOpen();
        var result = _client.Call("data.blob.store", new
        {
            handle = _handle,
            bytes = bytes.Select(value => (int)value).ToArray(),
            mime_type = mimeType,
            filename
        });
        return new BlobData(result.GetProperty("reference").GetString() ?? "", result.GetProperty("metadata").Clone());
    }

    public byte[] Get(string reference)
    {
        EnsureOpen();
        return _client.Call("data.blob.get", new { handle = _handle, reference }).GetProperty("bytes")
            .EnumerateArray().Select(value => value.GetByte()).ToArray();
    }

    public JsonElement Metadata(string reference)
    {
        EnsureOpen();
        return _client.Call("data.blob.metadata", new { handle = _handle, reference }).GetProperty("metadata").Clone();
    }

    public bool Contains(string reference)
    {
        EnsureOpen();
        return _client.Call("data.blob.contains", new { handle = _handle, reference }).GetProperty("contains").GetBoolean();
    }

    public string GetPath(string reference)
    {
        EnsureOpen();
        return _client.Call("data.blob.path", new { handle = _handle, reference }).GetProperty("path").GetString() ?? "";
    }

    public byte[] Resolve(string reference) => Get(reference);

    public (long CachedBytes, long CacheCapacityBytes) CacheStats()
    {
        EnsureOpen();
        var result = _client.Call("data.blob.cache_stats", new { handle = _handle });
        return (result.GetProperty("cached_bytes").GetInt64(), result.GetProperty("cache_capacity_bytes").GetInt64());
    }

    public void Clear()
    {
        EnsureOpen();
        _client.Call("data.blob.clear", new { handle = _handle });
    }

    public static bool IsBlobHandle(string? reference) => reference?.StartsWith("$BLOB:", StringComparison.Ordinal) == true;

    public bool Delete(string reference)
    {
        EnsureOpen();
        return _client.Call("data.blob.delete", new { handle = _handle, reference }).GetProperty("deleted").GetBoolean();
    }

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }

    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_disposed, this);
}
