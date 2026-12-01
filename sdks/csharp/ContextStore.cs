using System.Text.Json;
using System.Collections.Generic;
using System.Linq;

namespace Ish.Harness;

/// <summary>Rust-owned context store with progressive document retrieval.</summary>
public sealed class ContextStore : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private readonly string? _storageDirectory;
    private readonly Dictionary<string, (object? Value, string Author, string Description, double Timestamp)> _hostEntries = new(StringComparer.Ordinal);
    private bool _disposed;

    internal string Handle => _handle;
    internal string? StorageDirectory => _storageDirectory;

    public ContextStore(IshClient client, string? storageDirectory = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _storageDirectory = storageDirectory is null ? null : _client.Call("context.storage.create", new { storage_dir = storageDirectory })
            .GetProperty("path").GetString();
        _handle = _client.Call("context.create").GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a context handle.");
    }

    /// <summary>Creates a context store whose JSON entries are persisted by the supplied store.</summary>
    public ContextStore(IshClient client, PersistenceStore persistence, string @namespace,
        string? storageDirectory = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        ArgumentNullException.ThrowIfNull(persistence);
        _storageDirectory = storageDirectory is null ? null : _client.Call("context.storage.create", new { storage_dir = storageDirectory })
            .GetProperty("path").GetString();
        _handle = _client.Call("context.create", new
        {
            persistence_handle = persistence.Handle,
            @namespace
        }).GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a context handle.");
    }

    public void Set(string key, object? value, string author = "system", string description = "", double? timestamp = null)
    {
        _ = SetWithRevision(key, value, null, author, description, timestamp);
    }

    public ulong SetWithRevision(string key, object? value, ulong? expectedRevision, string author = "system", string description = "", double? timestamp = null)
    {
        EnsureOpen();
        JsonElement portableValue;
        try { portableValue = JsonSerializer.SerializeToElement(value, IshClient.JsonDefaults.Options); }
        catch (Exception exception) when (expectedRevision is null && exception is (JsonException or NotSupportedException))
        {
            return SetHostValue(key, value, author, description);
        }
        var revision = _client.Call("context.set", new { handle = _handle, key, value = portableValue, author, description, timestamp, expected_rev = expectedRevision })
            .GetProperty("revision").GetUInt64();
        _hostEntries.Remove(key);
        return revision;
    }

    /// <summary>Stores an arbitrary host-language value without serializing it through Rust.</summary>
    public ulong SetHostValue(string key, object? value, string author = "system", string description = "")
    {
        EnsureOpen();
        _ = _client.Call("context.delete", new { handle = _handle, key });
        _hostEntries[key] = (value, author, description, DateTimeOffset.UtcNow.ToUnixTimeMilliseconds() / 1000d);
        return 1;
    }

    /// <summary>Reads a host value, or a Rust-backed JSON value when the key is portable.</summary>
    public object? GetHostValue(string key)
    {
        EnsureOpen();
        if (_hostEntries.TryGetValue(key, out var hostEntry)) return hostEntry.Value;
        var entry = Get(key);
        return entry is null ? null : entry.Value.GetProperty("value").Clone();
    }

    internal bool TryGetHostValue(string key, out object? value)
    {
        EnsureOpen();
        if (_hostEntries.TryGetValue(key, out var entry)) { value = entry.Value; return true; }
        value = null;
        return false;
    }

    public JsonElement? Get(string key)
    {
        EnsureOpen();
        var entry = _client.Call("context.get", new { handle = _handle, key }).GetProperty("entry");
        return entry.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined ? null : entry.Clone();
    }

    public bool Has(string key)
    {
        EnsureOpen();
        if (_hostEntries.ContainsKey(key)) return true;
        return _client.Call("context.has", new { handle = _handle, key }).GetProperty("exists").GetBoolean();
    }

    public bool Delete(string key) => Delete(key, null);

    public bool Delete(string key, ulong? expectedRevision)
    {
        EnsureOpen();
        if (_hostEntries.Remove(key)) return true;
        return _client.Call("context.delete", new { handle = _handle, key, expected_rev = expectedRevision })
            .GetProperty("deleted").GetBoolean();
    }

    public IReadOnlyList<JsonElement> List()
    {
        EnsureOpen();
        var entries = _client.Call("context.list", new { handle = _handle }).GetProperty("entries")
            .EnumerateArray().Select(item => item.Clone()).ToList();
        var formatted = _client.Call("context.format_host_entries", new { prompt = "", entries = _hostEntries.Select(pair => new { key = pair.Key, text = HostText(pair.Value.Value) }).ToArray() })
            .GetProperty("entries").EnumerateArray().ToDictionary(item => item.GetProperty("key").GetString()!, item => item.GetProperty("preview").GetString()!, StringComparer.Ordinal);
        entries.AddRange(_hostEntries.Select(pair => JsonSerializer.SerializeToElement(new
        {
            key = pair.Key, author = pair.Value.Author, description = pair.Value.Description,
            preview = formatted[pair.Key],
            timestamp = pair.Value.Timestamp, revision = 1,
        }, IshClient.JsonDefaults.Options)));
        return entries;
    }

    public string Prompt()
    {
        EnsureOpen();
        var prompt = _client.Call("context.prompt", new { handle = _handle }).GetProperty("prompt").GetString() ?? "";
        if (_hostEntries.Count == 0) return prompt;
        return _client.Call("context.format_host_entries", new { prompt, entries = _hostEntries.Select(pair => new { key = pair.Key, text = HostText(pair.Value.Value) }).ToArray() })
            .GetProperty("prompt").GetString() ?? "";
    }

    public string InspectDocument(string key) => DocumentCall("context.document.inspect", new Dictionary<string, object?> { ["key"] = key });
    public string SearchDocument(string key, string query, int limit = 6) => DocumentCall("context.document.search", new Dictionary<string, object?> { ["key"] = key, ["query"] = query, ["limit"] = limit });
    public string CompareDocument(string key, IEnumerable<(string Label, string Query)> queries, int limitEach = 1) =>
        DocumentCall("context.document.compare", new Dictionary<string, object?>
        {
            ["key"] = key,
            ["queries"] = queries.Select(query => new { label = query.Label, query = query.Query }).ToArray(),
            ["limit_each"] = limitEach
        });
    public string ReadDocument(string key, int startLine = 1, int? endLine = null, string? path = null, bool full = false) =>
        DocumentCall("context.document.read", new Dictionary<string, object?> { ["key"] = key, ["start_line"] = startLine, ["end_line"] = endLine, ["path"] = path, ["full"] = full });

    public JsonElement DocumentStats(string key)
    {
        EnsureOpen();
        return _client.Call("context.document.stats", new { handle = _handle, key });
    }

    public JsonElement? ReadLines(string key, int? startLine = null, int? endLine = null)
    {
        EnsureOpen();
        var payload = new Dictionary<string, object?> { ["handle"] = _handle, ["key"] = key };
        if (startLine is not null) payload["start_line"] = startLine.Value;
        if (endLine is not null) payload["end_line"] = endLine.Value;
        var slice = _client.Call("context.read_lines", payload).GetProperty("slice");
        return slice.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined ? null : slice.Clone();
    }

    public JsonElement? ReadBytes(string key, int? offset = null, int? limit = null)
    {
        EnsureOpen();
        var payload = new Dictionary<string, object?> { ["handle"] = _handle, ["key"] = key };
        if (offset is not null) payload["offset"] = offset.Value;
        if (limit is not null) payload["limit"] = limit.Value;
        var slice = _client.Call("context.read_bytes", payload).GetProperty("slice");
        return slice.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined ? null : slice.Clone();
    }

    public string ReadFormattedSlice(string key, int startLine = 1, int? endLine = null)
    {
        EnsureOpen();
        return _client.Call("context.read_formatted", new { handle = _handle, key, start_line = startLine, end_line = endLine })
            .GetProperty("output").GetString() ?? "";
    }

    public string SearchFormatted(string key, string query, bool useRegex = false, int maxMatches = 10)
    {
        EnsureOpen();
        return _client.Call("context.search_formatted", new { handle = _handle, key, query, use_regex = useRegex, max_matches = maxMatches })
            .GetProperty("output").GetString() ?? "";
    }

    public string ListFormatted()
    {
        EnsureOpen();
        return _client.Call("context.list_formatted", new { handle = _handle }).GetProperty("output").GetString() ?? "";
    }

    public IReadOnlyList<AgentTool> AgentTools(string agentName = "agent", string? defaultKey = null) =>
        AgentToolsInternal(agentName, defaultKey, false);

    internal IReadOnlyList<AgentTool> AgentToolsInternal(string agentName, string? defaultKey, bool blackboardOnly)
    {
        EnsureOpen();
        var payload = new Dictionary<string, object?> { ["handle"] = _handle, ["agent_name"] = agentName };
        if (defaultKey is not null) payload["default_key"] = defaultKey;
        if (blackboardOnly) payload["blackboard_only"] = true;
        if (_storageDirectory is not null) payload["storage_dir"] = _storageDirectory;
        var descriptors = _client.Call("context.agent_tools", payload).GetProperty("tools");
        return JsonSerializer.Deserialize<AgentTool[]>(descriptors.GetRawText(), IshClient.JsonDefaults.Options)
            ?? throw new IshException("Rust returned an invalid Context tool catalog.");
    }

    public string CheckStoragePath(string filename)
    {
        EnsureOpen();
        return _client.Call("context.check_storage_path", new { storage_dir = RequireStorageDirectory(), filename })
            .GetProperty("path").GetString() ?? "";
    }

    public string WriteFile(string filename, string content)
    {
        EnsureOpen();
        return _client.Call("context.file.write", new { storage_dir = RequireStorageDirectory(), filename, content })
            .GetProperty("path").GetString() ?? "";
    }

    public string ReadFile(string filename)
    {
        EnsureOpen();
        return _client.Call("context.file.read", new { storage_dir = RequireStorageDirectory(), filename })
            .GetProperty("content").GetString() ?? "";
    }

    public IReadOnlyList<string> ListFiles()
    {
        EnsureOpen();
        return _client.Call("skills.list_files", new { skill_dir = RequireStorageDirectory(), subdir = "." })
            .GetProperty("files").EnumerateArray().Select(item => item.GetString() ?? "").ToArray();
    }

    public IReadOnlyList<JsonElement> Grep(string key, string pattern, int contextLines = 2, int maxMatches = 20)
    {
        EnsureOpen();
        return _client.Call("context.grep", new { handle = _handle, key, pattern, context_lines = contextLines, max_matches = maxMatches })
            .GetProperty("matches").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public long Append(string key, string content, string author = "system", long? expectedRevision = null)
    {
        EnsureOpen();
        return _client.Call("context.append", new { handle = _handle, key, content, author, expected_rev = expectedRevision }).GetProperty("revision").GetInt64();
    }

    public long ReplaceLines(string key, int startLine, int endLine, string replacement, string author = "system", long? expectedRevision = null)
    {
        EnsureOpen();
        return _client.Call("context.replace_lines", new { handle = _handle, key, start_line = startLine, end_line = endLine, replacement, author, expected_rev = expectedRevision }).GetProperty("revision").GetInt64();
    }

    public string ListSections(string key) => DocumentCall("context.sections", new Dictionary<string, object?> { ["key"] = key });
    public string Section(string key, string heading = "", int? maxDepth = null, int? index = null) =>
        DocumentCall("context.section", new Dictionary<string, object?> { ["key"] = key, ["heading"] = heading, ["max_depth"] = maxDepth, ["index"] = index });
    public string Project(string key, string path) => DocumentCall("context.project", new Dictionary<string, object?> { ["key"] = key, ["path"] = path });

    public long Patch(string key, string path, object? content, string author = "system", long? expectedRevision = null)
    {
        EnsureOpen();
        return _client.Call("context.patch", new { handle = _handle, key, path, content, author, expected_rev = expectedRevision }).GetProperty("revision").GetInt64();
    }

    public void Clear()
    {
        EnsureOpen();
        _hostEntries.Clear();
        _client.Call("context.clear", new { handle = _handle });
    }

    private string DocumentCall(string operation, Dictionary<string, object?> payload)
    {
        EnsureOpen();
        payload["handle"] = _handle;
        return _client.Call(operation, payload).GetProperty("output").GetString() ?? "";
    }

    public void Dispose()
    {
        if (_disposed) return;
        _hostEntries.Clear();
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }

    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_disposed, this);
    private static string HostPreview(object? value)
    {
        var preview = value?.ToString() ?? "null";
        return preview.Length > 120 ? preview[..120] + "..." : preview;
    }
    private static string HostText(object? value) => value?.ToString() ?? "null";
    private string RequireStorageDirectory() => _storageDirectory
        ?? throw new InvalidOperationException("ContextStore has no storage directory configured.");
}
