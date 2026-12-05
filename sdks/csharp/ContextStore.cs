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

    public void Set(string key, object? value, string? author = null, string? description = null, double? timestamp = null)
    {
        _ = SetWithRevision(key, value, null, author, description, timestamp);
    }

    public ulong SetWithRevision(string key, object? value, ulong? expectedRevision, string? author = null, string? description = null, double? timestamp = null)
    {
        var portableValue = JsonSerializer.SerializeToElement(value, IshClient.JsonDefaults.Options);
        var request = new Dictionary<string, object?>
        {
            ["handle"] = _handle,
            ["key"] = key,
            ["value"] = portableValue,
        };
        if (author is not null) request["author"] = author;
        if (description is not null) request["description"] = description;
        if (timestamp.HasValue) request["timestamp"] = timestamp.Value;
        if (expectedRevision.HasValue) request["expected_rev"] = expectedRevision.Value;
        return _client.Call("context.set", request)
            .GetProperty("revision").GetUInt64();
    }

    public JsonElement? Get(string key)
    {
        var entry = _client.Call("context.get", new { handle = _handle, key }).GetProperty("entry");
        return entry.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined ? null : entry.Clone();
    }

    public bool Has(string key)
    {
        return _client.Call("context.has", new { handle = _handle, key }).GetProperty("exists").GetBoolean();
    }

    public bool Delete(string key) => Delete(key, null);

    public bool Delete(string key, ulong? expectedRevision)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["key"] = key };
        if (expectedRevision.HasValue) request["expected_rev"] = expectedRevision.Value;
        return _client.Call("context.delete", request)
            .GetProperty("deleted").GetBoolean();
    }

    public IReadOnlyList<JsonElement> List()
    {
        return _client.Call("context.list", new { handle = _handle }).GetProperty("entries")
            .EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public string Prompt()
    {
        return _client.Call("context.prompt", new { handle = _handle }).GetProperty("prompt").GetString()!;
    }

    public string InspectDocument(string key) => DocumentCall("context.document.inspect", new Dictionary<string, object?> { ["key"] = key });
    public string SearchDocument(string key, string query, int? limit = null)
    {
        var request = new Dictionary<string, object?> { ["key"] = key, ["query"] = query };
        if (limit.HasValue) request["limit"] = limit.Value;
        return DocumentCall("context.document.search", request);
    }
    public string CompareDocument(string key, IEnumerable<(string Label, string Query)> queries, int? limitEach = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["key"] = key,
            ["queries"] = queries.Select(query => new { label = query.Label, query = query.Query }).ToArray(),
        };
        if (limitEach.HasValue) request["limit_each"] = limitEach.Value;
        return DocumentCall("context.document.compare", request);
    }
    public string ReadDocument(string key, int? startLine = null, int? endLine = null, string? path = null, bool? full = null)
    {
        var request = new Dictionary<string, object?> { ["key"] = key };
        if (startLine.HasValue) request["start_line"] = startLine.Value;
        if (endLine.HasValue) request["end_line"] = endLine.Value;
        if (path is not null) request["path"] = path;
        if (full.HasValue) request["full"] = full.Value;
        return DocumentCall("context.document.read", request);
    }

    public JsonElement DocumentStats(string key)
    {
        return _client.Call("context.document.stats", new { handle = _handle, key });
    }

    public JsonElement? ReadLines(string key, int? startLine = null, int? endLine = null)
    {
        var payload = new Dictionary<string, object?> { ["handle"] = _handle, ["key"] = key };
        if (startLine is not null) payload["start_line"] = startLine.Value;
        if (endLine is not null) payload["end_line"] = endLine.Value;
        var slice = _client.Call("context.read_lines", payload).GetProperty("slice");
        return slice.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined ? null : slice.Clone();
    }

    public JsonElement? ReadBytes(string key, int? offset = null, int? limit = null)
    {
        var payload = new Dictionary<string, object?> { ["handle"] = _handle, ["key"] = key };
        if (offset is not null) payload["offset"] = offset.Value;
        if (limit is not null) payload["limit"] = limit.Value;
        var slice = _client.Call("context.read_bytes", payload).GetProperty("slice");
        return slice.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined ? null : slice.Clone();
    }

    public string ReadFormattedSlice(string key, int? startLine = null, int? endLine = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["key"] = key };
        if (startLine.HasValue) request["start_line"] = startLine.Value;
        if (endLine.HasValue) request["end_line"] = endLine.Value;
        return _client.Call("context.read_formatted", request)
            .GetProperty("output").GetString()!;
    }

    public string SearchFormatted(string key, string query, bool? useRegex = null, int? maxMatches = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["key"] = key, ["query"] = query };
        if (useRegex.HasValue) request["use_regex"] = useRegex.Value;
        if (maxMatches.HasValue) request["max_matches"] = maxMatches.Value;
        return _client.Call("context.search_formatted", request)
            .GetProperty("output").GetString()!;
    }

    public string ListFormatted()
    {
        return _client.Call("context.list_formatted", new { handle = _handle }).GetProperty("output").GetString()!;
    }

    public IReadOnlyList<AgentTool> AgentTools(string? agentName = null, string? defaultKey = null) =>
        AgentToolsInternal(agentName, defaultKey, false);

    internal IReadOnlyList<AgentTool> AgentToolsInternal(string? agentName, string? defaultKey, bool blackboardOnly)
    {
        var payload = new Dictionary<string, object?> { ["handle"] = _handle };
        if (agentName is not null) payload["agent_name"] = agentName;
        if (defaultKey is not null) payload["default_key"] = defaultKey;
        if (blackboardOnly) payload["blackboard_only"] = true;
        if (_storageDirectory is not null) payload["storage_dir"] = _storageDirectory;
        var descriptors = _client.Call("context.agent_tools", payload).GetProperty("tools");
        return JsonSerializer.Deserialize<AgentTool[]>(descriptors.GetRawText(), IshClient.JsonDefaults.Options)
            ?? throw new IshException("Rust returned an invalid Context tool catalog.");
    }

    public string CheckStoragePath(string filename)
    {
        return _client.Call("context.check_storage_path", new { storage_dir = _storageDirectory, filename })
            .GetProperty("path").GetString()!;
    }

    public string WriteFile(string filename, string content)
    {
        return _client.Call("context.file.write", new { storage_dir = _storageDirectory, filename, content })
            .GetProperty("path").GetString()!;
    }

    public string ReadFile(string filename)
    {
        return _client.Call("context.file.read", new { storage_dir = _storageDirectory, filename })
            .GetProperty("content").GetString()!;
    }

    public IReadOnlyList<JsonElement> Grep(string key, string pattern, int? contextLines = null, int? maxMatches = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["key"] = key, ["pattern"] = pattern };
        if (contextLines.HasValue) request["context_lines"] = contextLines.Value;
        if (maxMatches.HasValue) request["max_matches"] = maxMatches.Value;
        return _client.Call("context.grep", request)
            .GetProperty("matches").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public long Append(string key, string content, string? author = null, long? expectedRevision = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["key"] = key, ["content"] = content };
        if (author is not null) request["author"] = author;
        if (expectedRevision.HasValue) request["expected_rev"] = expectedRevision.Value;
        return _client.Call("context.append", request).GetProperty("revision").GetInt64();
    }

    public long ReplaceLines(string key, int startLine, int endLine, string replacement, string? author = null, long? expectedRevision = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["handle"] = _handle, ["key"] = key, ["start_line"] = startLine,
            ["end_line"] = endLine, ["replacement"] = replacement,
        };
        if (author is not null) request["author"] = author;
        if (expectedRevision.HasValue) request["expected_rev"] = expectedRevision.Value;
        return _client.Call("context.replace_lines", request).GetProperty("revision").GetInt64();
    }

    public string ListSections(string key) => DocumentCall("context.sections", new Dictionary<string, object?> { ["key"] = key });
    public string Section(string key, string? heading = null, int? maxDepth = null, int? index = null)
    {
        var request = new Dictionary<string, object?> { ["key"] = key };
        if (heading is not null) request["heading"] = heading;
        if (maxDepth.HasValue) request["max_depth"] = maxDepth.Value;
        if (index.HasValue) request["index"] = index.Value;
        return DocumentCall("context.section", request);
    }
    public string Project(string key, string path) => DocumentCall("context.project", new Dictionary<string, object?> { ["key"] = key, ["path"] = path });

    public long Patch(string key, string path, object? content, string? author = null, long? expectedRevision = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["key"] = key, ["path"] = path, ["content"] = content };
        if (author is not null) request["author"] = author;
        if (expectedRevision.HasValue) request["expected_rev"] = expectedRevision.Value;
        return _client.Call("context.patch", request).GetProperty("revision").GetInt64();
    }

    public void Clear()
    {
        _client.Call("context.clear", new { handle = _handle });
    }

    private string DocumentCall(string operation, Dictionary<string, object?> payload)
    {
        payload["handle"] = _handle;
        return _client.Call(operation, payload).GetProperty("output").GetString()!;
    }

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }
}
