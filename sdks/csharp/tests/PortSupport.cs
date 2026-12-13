using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>Small helpers shared by the Port* tests (ports of sdks/csharp/tests). No behaviour of the SDK is
/// re-implemented here: they only build inputs and read answers.</summary>
internal static class PortSupport
{
    /// <summary>Any value (a typed response member, a record) as a JsonElement.</summary>
    public static JsonElement El(object? value) => JsonSerializer.SerializeToElement(value, IshJson.Options);

    public static string Raw(object? value) => JsonSerializer.Serialize(value, IshJson.Options);

    public static JsonElement J(string json) => Check.Json(json);

    /// <summary>Calls a Rust-internal operation (the generated SDK has no public method for it) through the generic Invoke.</summary>
    public static TResponse Internal<TResponse>(this IshClient client, string operation, object request) =>
        client.Invoke(operation, request).Deserialize<TResponse>(IshJson.Options)!;

    /// <summary>The Rust error message of an operation that must fail, checked against a fragment.</summary>
    public static void ExpectIshError(Action action, string fragment, string what)
    {
        var error = Check.Throws<IshException>(action, what);
        Check.That(error.Message.Contains(fragment, StringComparison.Ordinal), $"{what}: unexpected Rust error '{error.Message}'");
    }

    public static string Str(JsonElement element, string name) => element.GetProperty(name).GetString()!;

    /// <summary>The members of an open response (the members the schema does not name).</summary>
    public static JsonElement Member(IReadOnlyDictionary<string, object?>? extra, string name) =>
        extra is not null && extra.TryGetValue(name, out var value) ? El(value) : throw new CheckFailed($"missing member '{name}'");

    // ---- Mock host model (the conventions of the old tests' RunMockModel: model responses are plain JSON objects) ----

    public static object MockToolCall(string name, object arguments) => new
    {
        content = (string?)null,
        tool_calls = new[] { new { id = "mock-" + name, name, arguments } },
        prompt_tokens = 1, completion_tokens = 1, total_tokens = 2, latency_ms = 0.1,
        provider = "host", model = "fixture",
    };

    public static object MockFinal(string content) => new
    {
        content,
        tool_calls = Array.Empty<object>(),
        prompt_tokens = 1, completion_tokens = 1, total_tokens = 2, latency_ms = 0.1,
        provider = "host", model = "fixture",
    };

    /// <summary>Runs the request against a scripted host model; returns the result and every model request Rust sent.</summary>
    public static (JsonElement Result, List<JsonElement> ModelRequests) RunMockModel(IshClient client, AgentRequest request, Func<int, object> script)
    {
        var seen = new List<JsonElement>();
        var step = 0;
        var result = client.Run(request with
        {
            UserPrompt = request.UserPrompt ?? "run",
            ModelProvider = JsonModels.JsonAsync((modelRequest, _) =>
            {
                seen.Add(modelRequest.Clone());
                return ValueTask.FromResult<object?>(script(step++));
            }),
        });
        return (result, seen);
    }

    public static string SystemPromptOf(JsonElement modelRequest) =>
        modelRequest.GetProperty("messages").EnumerateArray()
            .First(message => message.GetProperty("role").GetString() == "system").GetProperty("content").GetString()!;

    public static string[] ToolNamesOf(JsonElement modelRequest) =>
        modelRequest.GetProperty("tools").EnumerateArray()
            .Select(tool => tool.GetProperty("function").GetProperty("name").GetString()!)
            .OrderBy(name => name, StringComparer.Ordinal).ToArray();
}
