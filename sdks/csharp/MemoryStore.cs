using System.Text.Json;
using System.Collections.Generic;

namespace Ish.Harness;

public sealed record MemoryEntry(string Scope, string Key, string Content);
public sealed record MemorySearchResult(IReadOnlyList<MemoryEntry> Entries, string PromptBlock);

/// <summary>Scoped memory backed by the shared Rust memory store.</summary>
public sealed class MemoryStore : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;

    public MemoryStore(IshClient client, string? defaultScope = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var options = new Dictionary<string, object?>();
        if (defaultScope is not null) options["default_scope"] = defaultScope;
        _handle = _client.Call("memory.create", options).GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a memory handle.");
    }

    /// <summary>Creates a memory store whose entries persist in the supplied persistence store.</summary>
    public MemoryStore(IshClient client, PersistenceStore persistence, string @namespace,
        string? defaultScope = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        ArgumentNullException.ThrowIfNull(persistence);
        var options = new Dictionary<string, object?>
        {
            ["persistence_handle"] = persistence.Handle,
            ["namespace"] = @namespace
        };
        if (defaultScope is not null) options["default_scope"] = defaultScope;
        _handle = _client.Call("memory.create", options).GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a memory handle.");
    }

    public void Store(string key, string content, string? scope = null)
    {
        EnsureOpen();
        _client.Call("memory.store", new { handle = _handle, key, content, scope });
    }

    public string? Get(string key, string? scope = null)
    {
        EnsureOpen();
        var result = _client.Call("memory.get", new { handle = _handle, key, scope });
        var value = result.GetProperty("value");
        return value.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined ? null : value.GetString();
    }

    public MemorySearchResult Search(string query, string? scope = null)
    {
        EnsureOpen();
        var result = _client.Call("memory.search", new { handle = _handle, query, scope });
        var entries = result.GetProperty("results").EnumerateArray()
            .Select(item => new MemoryEntry(
                item.GetProperty("scope").GetString() ?? "",
                item.GetProperty("key").GetString() ?? "",
                item.GetProperty("content").GetString() ?? ""))
            .ToArray();
        return new MemorySearchResult(entries, result.GetProperty("prompt_block").GetString() ?? "");
    }

    public string RecallFormatted(string query, string? scope = null)
    {
        EnsureOpen();
        return _client.Call("memory.recall", new { handle = _handle, query, scope })
            .GetProperty("text").GetString() ?? "";
    }

    public string GetSystemPromptBlock()
    {
        EnsureOpen();
        return _client.Call("memory.prompt", new { handle = _handle })
            .GetProperty("prompt_block").GetString() ?? "";
    }

    /// <summary>Creates Rust-owned memory search/store tools for an AgentRunRequest.</summary>
    public IReadOnlyList<AgentTool> AgentTools()
    {
        EnsureOpen();
        var descriptors = _client.Call("memory.agent_tools", new { handle = _handle }).GetProperty("tools");
        return JsonSerializer.Deserialize<AgentTool[]>(descriptors.GetRawText(), IshClient.JsonDefaults.Options)
            ?? throw new IshException("Rust returned an invalid memory tool catalog.");
    }

    public void Clear()
    {
        EnsureOpen();
        _client.Call("memory.clear", new { handle = _handle });
    }

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }

    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_disposed, this);

}
