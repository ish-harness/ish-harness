using System.Text.Json;

namespace Ish.Harness;

/// <summary>Calls a remote ISh endpoint through Rust's shared HTTP client.</summary>
public sealed class RemoteAgent
{
    private readonly IshClient _client;
    public string Url { get; }
    public RemoteAgent(IshClient client, string url, string? apiKey = null, double? timeout = null)
        => (_client, Url, ApiKey, Timeout) = (client ?? throw new ArgumentNullException(nameof(client)), url, apiKey, timeout);
    public string? ApiKey { get; }
    public double? Timeout { get; }
    public JsonElement Run(string prompt)
    {
        var request = new Dictionary<string, object?> { ["url"] = Url, ["prompt"] = prompt };
        if (ApiKey is not null) request["api_key"] = ApiKey;
        if (Timeout.HasValue) request["timeout"] = Timeout.Value;
        return _client.Call("remote_agent.run", request).GetProperty("result").Clone();
    }
}
