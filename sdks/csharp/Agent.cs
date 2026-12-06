using System.Text.Json;

namespace Ish.Harness;

/// <summary>Thin reusable facade over the Rust-owned agent request planner and runner.</summary>
public sealed class Agent
{
    private readonly IshClient _client;
    private readonly AgentRunRequest _request;

    public Agent(IshClient client, AgentRunRequest request)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _request = request ?? throw new ArgumentNullException(nameof(request));
    }

    public JsonElement Run(string prompt) => _client.Run(_request with { UserPrompt = prompt });

    public JsonElement Run() => _client.Run(_request);

    public IAsyncEnumerable<JsonElement> StreamAsync(
        string prompt, CancellationToken cancellationToken = default) =>
        _client.StreamAsync(_request with { UserPrompt = prompt }, cancellationToken);
}
