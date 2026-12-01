using System.Runtime.CompilerServices;
using System.Text.Json;

namespace Ish.Harness;

/// <summary>Reusable thin agent bound to default run options.</summary>
public sealed class Agent : IDisposable
{
    private readonly IshClient _client;
    private readonly AgentRunRequest _defaults;
    private bool _closed;
    public Agent(IshClient client, AgentRunRequest? defaults = null)
        => (_client, _defaults) = (client ?? throw new ArgumentNullException(nameof(client)), defaults ?? new AgentRunRequest());
    public JsonElement Run(string prompt, AgentRunRequest? options = null, CancellationToken cancellationToken = default) =>
        _client.Run((options ?? _defaults) with { UserPrompt = prompt }, cancellationToken);
    public async IAsyncEnumerable<JsonElement> Stream(string prompt, AgentRunRequest? options = null,
        [EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        await foreach (var item in _client.StreamAsync((options ?? _defaults) with { UserPrompt = prompt }, cancellationToken)) yield return item;
    }
    public void Dispose()
    {
        if (_closed) return;
        _closed = true;
    }
}
