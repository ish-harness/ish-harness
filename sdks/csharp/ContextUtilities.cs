using System.Text.Json;

namespace Ish.Harness;

/// <summary>Assembles model instructions using the shared Rust prompt policy.</summary>
public static class PromptAssembler
{
    public static string Assemble(IshClient client, string baseInstructions = "",
        IReadOnlyList<(string Name, string Description)>? subagents = null,
        IReadOnlyList<(string Key, string Value)>? contextProjections = null,
        string? contextBlock = null)
    {
        ArgumentNullException.ThrowIfNull(client);
        var subagentPairs = (subagents ?? []).Select(pair => new { name = pair.Name, description = pair.Description }).ToArray();
        var contextPairs = (contextProjections ?? []).Select(pair => new { key = pair.Key, value = pair.Value }).ToArray();
        return client.Call("prompt.assemble", new
        {
            base_instructions = baseInstructions,
            subagents = subagentPairs,
            context_projections = contextPairs,
            context_block = contextBlock,
        }).GetProperty("prompt").GetString() ?? "";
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
    public static string? Offload(IshClient client, string output, int maxBytes = 10_240,
        string directory = ".offload", string entityName = "tool", string spanId = "span", int previewChars = 500)
    {
        ArgumentNullException.ThrowIfNull(client);
        var result = client.Call("context.offload_output", new
        {
            output,
            max_bytes = maxBytes,
            directory,
            entity_name = entityName,
            span_id = spanId,
            preview_chars = previewChars
        }).GetProperty("offloaded");
        return result.ValueKind == JsonValueKind.Null ? null : result.GetString();
    }
}

/// <summary>Uses the common Rust implementation for bounded conversation history compaction.</summary>
public static class ContextCompactor
{
    public static IReadOnlyList<JsonElement> Compact(IshClient client, IEnumerable<JsonElement> messages,
        int maxMessages = 40, int keepFirst = 2, int keepLast = 20)
    {
        ArgumentNullException.ThrowIfNull(client);
        ArgumentNullException.ThrowIfNull(messages);
        var compacted = client.Call("context.compact_messages", new
        {
            messages = messages.Select(message => message.Clone()).ToArray(),
            max_messages = maxMessages,
            keep_first = keepFirst,
            keep_last = keepLast
        });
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

    public BM25Index(IshClient client, double k1 = 1.5, double b = 0.75)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _handle = client.Call("bm25.create", new { k1, b }).GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a BM25 handle.");
    }

    public int DocumentCount
    {
        get
        {
            EnsureOpen();
            return _client.Call("bm25.num_docs", new { handle = _handle }).GetProperty("num_docs").GetInt32();
        }
    }

    public IReadOnlyList<string> Tokenize(string text)
    {
        EnsureOpen();
        return _client.Call("bm25.tokenize", new { text }).GetProperty("tokens")
            .EnumerateArray().Select(token => token.GetString()!).ToArray();
    }

    public int AddDocument(string text, object? metadata = null)
    {
        EnsureOpen();
        return _client.Call("bm25.add", new { handle = _handle, text, metadata })
            .GetProperty("doc_id").GetInt32();
    }

    public IReadOnlyList<Bm25Hit> Search(string query, int topK = 5)
    {
        EnsureOpen();
        return _client.Call("bm25.search", new { handle = _handle, query, top_k = topK })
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

    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_disposed, this);
}
