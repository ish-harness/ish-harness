using System.Text.Json;

namespace Ish.Harness;

/// <summary>Calls a remote ISh endpoint through Rust's shared HTTP client.</summary>
public sealed class RemoteAgent
{
    private readonly IshClient _client;
    public string Url { get; }
    public string Name { get; }
    public RemoteAgent(IshClient client, string url, string name = "remote_agent", string? apiKey = null, double timeout = 60)
        => (_client, Url, Name, ApiKey, Timeout) = (client ?? throw new ArgumentNullException(nameof(client)), url, name, apiKey, timeout);
    public string? ApiKey { get; }
    public double Timeout { get; }
    public JsonElement Run(string prompt) => _client.Call("remote_agent.run", new { url = Url, prompt, api_key = ApiKey, timeout = Timeout }).GetProperty("result").Clone();
    public string Call(string task) => Run(task).GetProperty("content").GetString() ?? string.Empty;
}
