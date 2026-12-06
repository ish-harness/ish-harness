namespace Ish.Harness;

/// <summary>AGENTS.md memory backed by the shared Rust implementation.</summary>
public sealed class AgentsMdMemory : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;

    public AgentsMdMemory(IshClient client, string? path = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var options = path is null ? new Dictionary<string, object?>() : new Dictionary<string, object?> { ["path"] = path };
        _handle = _client.Call("agents_md.create", options).GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return an AGENTS.md handle.");
    }

    public string Load()
    {
        return _client.Call("agents_md.load", new { handle = _handle }).GetProperty("content").GetString()!;
    }

    public void Append(string content)
    {
        _client.Call("agents_md.append", new { handle = _handle, content });
    }

    public void AppendPitfall(string pitfall, string? context = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["pitfall"] = pitfall };
        if (context is not null) request["context"] = context;
        _client.Call("agents_md.append_pitfall", request);
    }

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }
}
