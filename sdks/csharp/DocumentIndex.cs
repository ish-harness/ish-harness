using System.Text.Json;

namespace Ish.Harness;

/// <summary>A standalone Rust index for an immutable document source.</summary>
public sealed class DocumentIndex : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;

    public DocumentIndex(IshClient client, string source, string? formatHint = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var request = new Dictionary<string, object?> { ["source"] = source };
        if (formatHint is not null) request["format_hint"] = formatHint;
        _handle = _client.Call("document_index.create", request).GetProperty("handle").GetString()!;
    }

    public string Inspect() => Output("document_index.inspect", new { handle = _handle });

    public string Search(string query, int? limit = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["query"] = query };
        if (limit.HasValue) request["limit"] = limit.Value;
        return Output("document_index.search", request);
    }

    public string Compare(IEnumerable<(string Label, string Query)> queries, int? limitEach = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["handle"] = _handle,
            ["queries"] = queries.Select(item => new { label = item.Label, query = item.Query }),
        };
        if (limitEach.HasValue) request["limit_each"] = limitEach.Value;
        return Output("document_index.compare", request);
    }

    public string Read(int? startLine = null, int? endLine = null, string? path = null, bool? full = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle };
        if (startLine.HasValue) request["start_line"] = startLine.Value;
        if (endLine.HasValue) request["end_line"] = endLine.Value;
        if (path is not null) request["path"] = path;
        if (full.HasValue) request["full"] = full.Value;
        return Output("document_index.read", request);
    }

    public JsonElement Stats() => _client.Call("document_index.stats", new { handle = _handle });

    public void Dispose() => _client.Call("handle.close", new { handle = _handle });

    private string Output(string operation, object request) =>
        _client.Call(operation, request).GetProperty("output").GetString()!;
}
