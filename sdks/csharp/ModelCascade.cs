using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;

namespace Ish.Harness;

/// <summary>Ordered provider fallback configured for the shared Rust model cascade.</summary>
public sealed class ModelCascade
{
    private static readonly JsonSerializerOptions JsonOptions = new()
    {
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
    };

    private readonly JsonElement _providers;

    public ModelCascade(IEnumerable<AgentModel> providers)
    {
        ArgumentNullException.ThrowIfNull(providers);
        var items = new JsonArray();
        foreach (var provider in providers)
        {
            ArgumentNullException.ThrowIfNull(provider);
            items.Add(JsonSerializer.SerializeToNode(provider, JsonOptions));
        }
        try
        {
            using var client = new IshClient();
            var normalized = client.Call("model.cascade.normalize", new { providers = items });
            _providers = normalized.GetProperty("providers").Clone();
        }
        catch (IshException error)
        {
            throw new ArgumentException(error.Message, nameof(providers), error);
        }
    }

    public AgentModel ToAgentModel() => new() { Providers = _providers.Clone() };
}
