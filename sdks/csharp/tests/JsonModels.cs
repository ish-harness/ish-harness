using System.Text.Json;

namespace Ish.Harness;

/// <summary>Test helper: a host model whose handler takes Rust's model request and answers with its response as JSON
/// (an anonymous object, a JsonElement or a ModelResponse).</summary>
internal static class JsonModels
{
    public static HostModelProvider Json(Func<JsonElement, CancellationToken, object?> generate) =>
        new((HostModelHandler)((request, token) => Response(generate(Request(request), token))));

    public static HostModelProvider JsonAsync(Func<JsonElement, CancellationToken, ValueTask<object?>> generate) =>
        new((AsyncHostModelHandler)(async (request, token) => Response(await generate(Request(request), token).ConfigureAwait(false))));

    private static JsonElement Request(HostModelRequest request) => JsonSerializer.SerializeToElement(request, IshJson.Options);

    private static ModelResponse Response(object? value) =>
        value as ModelResponse ?? JsonSerializer.Deserialize<ModelResponse>(JsonSerializer.Serialize(value, IshJson.Options), IshJson.Options)!;
}
