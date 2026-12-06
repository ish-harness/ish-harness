using System.Text.Json;

namespace Ish.Harness;

/// <summary>Assembles model instructions using the shared Rust prompt policy.</summary>
public static class PromptAssembler
{
    public static string Assemble(IshClient client, string? baseInstructions = null,
        IReadOnlyList<(string Name, string Description)>? subagents = null,
        IReadOnlyList<(string Key, string Value)>? contextProjections = null,
        string? contextBlock = null)
    {
        ArgumentNullException.ThrowIfNull(client);
        var request = new Dictionary<string, object?>();
        if (baseInstructions is not null) request["base_instructions"] = baseInstructions;
        if (subagents is not null) request["subagents"] = subagents.Select(pair => new { name = pair.Name, description = pair.Description }).ToArray();
        if (contextProjections is not null) request["context_projections"] = contextProjections.Select(pair => new { key = pair.Key, value = pair.Value }).ToArray();
        if (contextBlock is not null) request["context_block"] = contextBlock;
        return client.Call("prompt.assemble", request)
            .GetProperty("prompt").GetString()!;
    }
}

/// <summary>Creates provider request text blocks with Rust-owned cache metadata.</summary>
public static class PromptCache
{
    public static JsonElement MarkCacheableText(IshClient client, string content)
    {
        ArgumentNullException.ThrowIfNull(client);
        return client.Call("model.cacheable_text", new { content }).GetProperty("block").Clone();
    }
}

/// <summary>Offloads oversized tool output with the shared Rust artifact routine.</summary>
public static class ContextOffloader
{
    public static string? Offload(IshClient client, string output, int? maxBytes = null,
        string? directory = null, string? entityName = null, string? spanId = null, int? previewChars = null)
    {
        ArgumentNullException.ThrowIfNull(client);
        var request = new Dictionary<string, object?> { ["output"] = output };
        if (maxBytes.HasValue) request["max_bytes"] = maxBytes.Value;
        if (directory is not null) request["directory"] = directory;
        if (entityName is not null) request["entity_name"] = entityName;
        if (spanId is not null) request["span_id"] = spanId;
        if (previewChars.HasValue) request["preview_chars"] = previewChars.Value;
        var result = client.Call("context.offload_output", request).GetProperty("offloaded");
        return result.ValueKind == JsonValueKind.Null ? null : result.GetString();
    }
}

/// <summary>Uses the common Rust implementation for bounded conversation history compaction.</summary>
public static class ContextCompactor
{
    public static IReadOnlyList<JsonElement> Compact(IshClient client, IEnumerable<JsonElement> messages,
        int? maxMessages = null, int? keepFirst = null, int? keepLast = null)
    {
        ArgumentNullException.ThrowIfNull(client);
        ArgumentNullException.ThrowIfNull(messages);
        var request = new Dictionary<string, object?> { ["messages"] = messages.Select(message => message.Clone()).ToArray() };
        if (maxMessages.HasValue) request["max_messages"] = maxMessages.Value;
        if (keepFirst.HasValue) request["keep_first"] = keepFirst.Value;
        if (keepLast.HasValue) request["keep_last"] = keepLast.Value;
        var compacted = client.Call("context.compact_messages", request);
        return compacted.EnumerateArray().Select(message => message.Clone()).ToArray();
    }
}

public sealed record Bm25Hit(int DocumentId, double Score, JsonElement? Metadata);

/// <summary>Rust-owned BM25 retrieval with document metadata stored beside the corpus.</summary>
public sealed class BM25Index : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;

    public BM25Index(IshClient client, double? k1 = null, double? b = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var options = new Dictionary<string, object?>();
        if (k1.HasValue) options["k1"] = k1.Value;
        if (b.HasValue) options["b"] = b.Value;
        _handle = client.Call("bm25.create", options).GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a BM25 handle.");
    }

    public int DocumentCount
    {
        get
        {
            return _client.Call("bm25.num_docs", new { handle = _handle }).GetProperty("num_docs").GetInt32();
        }
    }

    public IReadOnlyList<string> Tokenize(string text)
    {
        return _client.Call("bm25.tokenize", new { text }).GetProperty("tokens")
            .EnumerateArray().Select(token => token.GetString()!).ToArray();
    }

    public int AddDocument(string text, object? metadata = null)
    {
        return _client.Call("bm25.add", new { handle = _handle, text, metadata })
            .GetProperty("doc_id").GetInt32();
    }

    public IReadOnlyList<Bm25Hit> Search(string query, int? topK = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["query"] = query };
        if (topK.HasValue) request["top_k"] = topK.Value;
        return _client.Call("bm25.search", request)
            .GetProperty("results").EnumerateArray().Select(hit =>
            {
                var id = hit.GetProperty("doc_id").GetInt32();
                var metadata = hit.GetProperty("metadata");
                return new Bm25Hit(id, hit.GetProperty("score").GetDouble(),
                    metadata.ValueKind == JsonValueKind.Null ? null : metadata.Clone());
            }).ToArray();
    }

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }
}
