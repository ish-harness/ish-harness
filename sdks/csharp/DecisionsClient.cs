using System.Text.Json;
using System.Text.Json.Nodes;

namespace Ish.Harness;

/// <summary>Typed access to Rust's provider-neutral model decision operation.</summary>
public sealed class DecisionsClient
{
    private readonly IshClient _client;
    private readonly string _provider;
    private readonly string _model;
    private readonly string? _baseUrl;
    private readonly string? _apiKey;
    public DecisionsClient(IshClient client, string provider = "openai", string model = "gpt-4o-mini",
        string? baseUrl = null, string? apiKey = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _provider = provider; _model = model; _baseUrl = baseUrl; _apiKey = apiKey;
    }
    public JsonElement Decide(string input, JsonElement questions, IReadOnlyDictionary<string, object?>? options = null)
    {
        var payload = new JsonObject { ["input"] = input,
            ["questions"] = JsonNode.Parse(questions.GetRawText()) };
        if (_provider != "openai") payload["provider"] = _provider;
        if (_model != "gpt-4o-mini") payload["model"] = _model;
        if (_baseUrl is not null) payload["base_url"] = _baseUrl;
        if (_apiKey is not null) payload["api_key"] = _apiKey;
        if (options is not null) foreach (var item in options) payload[item.Key] = JsonSerializer.SerializeToNode(item.Value);
        return _client.Call("model.decide", payload);
    }
}
