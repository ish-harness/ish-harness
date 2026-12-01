using System.Text.Json;

namespace Ish.Harness;

/// <summary>Standalone Rust-backed progressive index for one document.</summary>
public sealed class DocumentIndex : IDisposable
{
    private readonly ContextStore _context;
    public string Key { get; }

    public DocumentIndex(IshClient client, string source)
    {
        ArgumentNullException.ThrowIfNull(client);
        ArgumentNullException.ThrowIfNull(source);
        _context = new ContextStore(client);
        Key = "document";
        _context.Set(Key, source);
    }

    public string Inspect() => _context.InspectDocument(Key);
    public string Search(string query, int limit = 6) => _context.SearchDocument(Key, query, limit);
    public string Compare(IEnumerable<(string Label, string Query)> queries, int limitEach = 1) =>
        _context.CompareDocument(Key, queries, limitEach);
    public string Read(int startLine = 1, int? endLine = null, string? path = null, bool full = false) =>
        _context.ReadDocument(Key, startLine, endLine, path, full);
    public JsonElement Stats() => _context.DocumentStats(Key);
    public void Dispose() => _context.Dispose();
}
