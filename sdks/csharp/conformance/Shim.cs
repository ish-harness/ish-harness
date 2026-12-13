// Shim.cs is TEST-HARNESS GLUE, not SDK code. It gives the adapted upstream conformance runner
// (sdks/csharp/conformance/Program.cs, produced by generated/conformance/adapt_runner_csharp.py) the names it
// was written against, implemented only with the generated SDK's public API (namespace Ish.Harness).
// Glue may reshape arguments and results; it must not decide anything Rust decides. Where the hand-written SDK
// class contained host-side orchestration that the generated SDK does not have, the member throws
// NotSupportedException("not available in the generated SDK: ...") instead of re-implementing it.

global using IshException = Ish.Harness.IshException;
global using IStorageConnector = Ish.Harness.IStorageConnector;
global using IWorkflowStepStore = Ish.Harness.IWorkflowStepStore;
// The agent adapter is part of the SDK: the runner reaches its types through these names.
global using AgentRequest = Ish.Harness.AgentRequest;
global using ModelConfig = Ish.Harness.ModelConfig;
global using Tool = Ish.Harness.Tool;
global using SubagentDefinition = Ish.Harness.SubagentDefinition;
global using HostSubagent = Ish.Harness.HostSubagent;
global using AgentDelegation = Ish.Harness.AgentDelegation;
global using LifecycleObserver = Ish.Harness.LifecycleObserver;
global using ModelCascade = Ish.Harness.ModelCascade;

using System.Text.Json;
using System.Text.Json.Serialization;
using Ish.Harness;
using Gen = Ish.Harness;

namespace Ish.Conformance.Glue;

/// <summary>JSON reshaping helpers shared by the glue.</summary>
internal static class J
{
    /// <summary>The wire shape the runner's anonymous payloads were written for: snake_case names, unset members omitted.</summary>
    public static readonly JsonSerializerOptions Wire = new()
    {
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
    };

    /// <summary>A generated response record as the JSON value the runner reads.</summary>
    public static JsonElement El(object? typed) => JsonSerializer.SerializeToElement(typed, IshJson.Options);

    public static JsonElement? ElOrNull(object? typed) => typed is null ? null : El(typed);

    /// <summary>A runner value (anonymous object, JsonNode, JsonElement) as a JSON value.</summary>
    public static JsonElement Value(object? value) => JsonSerializer.SerializeToElement(value, Wire);

    /// <summary>A runner value as the open JSON object a generated request member takes.</summary>
    public static Dictionary<string, object?> Dict(object? value) =>
        Value(value).Deserialize<Dictionary<string, object?>>() ?? throw new ArgumentException("expected a JSON object");

    public static Dictionary<string, object?>? DictOrNull(object? value) => value is null ? null : Dict(value);

    /// <summary>A runner value (anonymous object, dictionary) as the generated request record: the record decides what is valid.</summary>
    public static T Req<T>(object? value) => JsonSerializer.Deserialize<T>(Value(value).GetRawText(), IshJson.Options)!;

    /// <summary>A schema enum string as the generated enum.</summary>
    public static T? En<T>(string? text) where T : struct, Enum =>
        text is null ? null : JsonSerializer.Deserialize<T>(JsonSerializer.Serialize(text), IshJson.Options);

    /// <summary>A generated enum as its schema string.</summary>
    public static string Str<T>(T value) where T : struct, Enum => El(value).GetString()!;

    public static NotSupportedException Unsupported(string what) => new($"not available in the generated SDK: {what}");
}

/// <summary>The runner's client: `Call(op, payload)` is the generated untyped `Invoke`; agent runs are in Shim.Agent.cs.</summary>
public sealed partial class IshClient : IDisposable
{
    /// <summary>The generated client every glue class forwards to.</summary>
    internal readonly Gen.IshClient G;

    public IshClient(string? nativeLibraryPath = null) => G = new Gen.IshClient(nativeLibraryPath);

    public uint AbiVersion => G.AbiVersion;

    /// <summary>The runner's own pass-through. Untyped on purpose: the runner names the operation and often sends
    /// schema-invalid payloads to read Rust's validation error.</summary>
    public JsonElement Call(string operation, object? payload = null) =>
        G.Invoke(operation, J.Value(payload ?? new { }));

    public void Dispose() => G.Dispose();
}
