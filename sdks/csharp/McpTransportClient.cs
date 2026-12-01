using System.Text.Json;

namespace Ish.Harness;

/// <summary>Rust-owned stdio/HTTP MCP client transport.</summary>
public sealed class McpTransportClient : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;

    private McpTransportClient(IshClient client, string handle) => (_client, _handle) = (client, handle);

    public static McpTransportClient Stdio(IshClient client, IReadOnlyList<string> command,
        string? cwd = null, IReadOnlyDictionary<string, string>? env = null, double timeoutSeconds = 30,
        string? clientName = null, string? clientVersion = null)
    {
        ArgumentNullException.ThrowIfNull(client);
        // The public default remains 30 seconds for source compatibility. Send
        // that default as null so Rust resolves the canonical timeout.
        var payload = new Dictionary<string, object?>
        {
            ["command"] = command,
            ["timeout"] = timeoutSeconds == 30 ? null : timeoutSeconds,
        };
        if (cwd is not null) payload["cwd"] = cwd;
        if (env is not null) payload["env"] = env;
        if (clientName is not null) payload["client_name"] = clientName;
        if (clientVersion is not null) payload["client_version"] = clientVersion;
        return new McpTransportClient(client,
            client.Call("mcp.transport.start_stdio", payload).GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return an MCP transport handle."));
    }

    public static McpTransportClient Http(IshClient client, string url,
        IReadOnlyDictionary<string, string>? headers = null, double timeoutSeconds = 30,
        string? clientName = null, string? clientVersion = null)
    {
        ArgumentNullException.ThrowIfNull(client);
        // The public default remains 30 seconds for source compatibility. Send
        // that default as null so Rust resolves the canonical timeout.
        var payload = new Dictionary<string, object?>
        {
            ["url"] = url,
            ["timeout"] = timeoutSeconds == 30 ? null : timeoutSeconds,
        };
        if (headers is not null) payload["headers"] = headers;
        if (clientName is not null) payload["client_name"] = clientName;
        if (clientVersion is not null) payload["client_version"] = clientVersion;
        return new McpTransportClient(client,
            client.Call("mcp.transport.start_http", payload).GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return an MCP transport handle."));
    }

    public IReadOnlyList<JsonElement> ListTools() => ReadArray(Call("list_tools").GetProperty("tools"));
    public string CallTool(string name, object? arguments = null) =>
        Call("call_tool", new { name, arguments = arguments ?? new { } }).GetProperty("text").GetString() ?? "";
    public IReadOnlyList<JsonElement> ListResources() => ReadArray(Call("list_resources").GetProperty("resources"));
    public JsonElement ReadResource(string uri) => Call("read_resource", new { uri }).GetProperty("resource").Clone();
    public IReadOnlyList<JsonElement> ListPrompts() => ReadArray(Call("list_prompts").GetProperty("prompts"));
    public JsonElement GetPrompt(string name, object? arguments = null) =>
        Call("get_prompt", new { name, arguments = arguments ?? new { } }).GetProperty("prompt").Clone();
    public JsonElement Request(string method, object? parameters = null) =>
        Call("request", new { method, @params = parameters ?? new { } }).GetProperty("result").Clone();

    public void Notify(string method, object? parameters = null)
    {
        EnsureOpen();
        _client.Call("mcp.transport.notify", new { handle = _handle, method, @params = parameters ?? new { } });
    }

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("mcp.transport.close", new { handle = _handle });
        _disposed = true;
    }

    private JsonElement Call(string action, object? parameters = null)
    {
        EnsureOpen();
        return _client.Call("mcp.transport.call", new { handle = _handle, action, @params = parameters ?? new { } });
    }

    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_disposed, this);

    private static IReadOnlyList<JsonElement> ReadArray(JsonElement values) =>
        values.EnumerateArray().Select(value => value.Clone()).ToArray();
}
