#nullable enable

using System.Text.Json;
using System.Text.Json.Serialization;

namespace Ish.Harness;

/// <summary>The one error of the SDK: Rust's message verbatim, its stable code, and its details (a JSON object). Every class of the catalogue extends it.</summary>
public class IshException : Exception
{
    private static readonly IReadOnlyDictionary<string, JsonElement> NoDetails = new Dictionary<string, JsonElement>();

    /// <summary>An error with a message, a code (empty for an error that does not come from Rust), details and the host error that caused it.</summary>
    public IshException(string message, string code = "", IReadOnlyDictionary<string, JsonElement>? details = null, Exception? cause = null)
        : base(message, cause)
    {
        Code = code;
        Details = details ?? NoDetails;
    }

    internal IshException(string code, string message, JsonElement details, Exception? cause)
        : this(message, code, Normalize(details), cause)
    {
    }

    /// <summary>The stable machine code (empty when the error does not come from Rust).</summary>
    public string Code { get; }

    /// <summary>The details object (empty when Rust sent none).</summary>
    public IReadOnlyDictionary<string, JsonElement> Details { get; }

    /// <summary>The name of the error's class.</summary>
    public string Type => GetType().Name;

    private static IReadOnlyDictionary<string, JsonElement> Normalize(JsonElement details) => details.ValueKind switch
    {
        JsonValueKind.Undefined or JsonValueKind.Null => NoDetails,
        JsonValueKind.Object => Codec.ToObject(details),
        _ => new Dictionary<string, JsonElement> { ["value"] = details },
    };

    private JsonElement? Member(string name) => Details.TryGetValue(name, out var value) ? value : null;

    internal string? DetailString(string name) => Member(name) is { ValueKind: JsonValueKind.String } v ? v.GetString() : null;

    internal long? DetailLong(string name) => Member(name) is { ValueKind: JsonValueKind.Number } v && v.TryGetInt64(out var n) ? n : null;

    internal double? DetailDouble(string name) => Member(name) is { ValueKind: JsonValueKind.Number } v ? v.GetDouble() : null;

    internal bool? DetailBool(string name) => Member(name) is { ValueKind: JsonValueKind.True or JsonValueKind.False } v ? v.GetBoolean() : null;

    internal IReadOnlyDictionary<string, JsonElement>? DetailObject(string name) =>
        Member(name) is { ValueKind: JsonValueKind.Object } v ? Codec.ToObject(v) : null;

    internal IReadOnlyList<JsonElement>? DetailArray(string name) =>
        Member(name) is { ValueKind: JsonValueKind.Array } v ? v.Deserialize<List<JsonElement>>(Codec.Options) : null;

    internal JsonElement? DetailJson(string name) => Member(name);
}

internal static class Errors
{
    private delegate IshException Make(string code, string message, JsonElement details, Exception? cause);

    /// <summary>The class the catalogue gives each stable code.</summary>
    private static readonly IReadOnlyDictionary<string, Make> Classes = new Dictionary<string, Make>
    {
%%arms%%    };

    /// <summary>The error of a stable code, in the class the catalogue gives it (an unknown code is the base error).</summary>
    internal static IshException Create(string? code, string message, JsonElement details, Exception? cause) =>
        Classes.TryGetValue(code ?? "", out var make) ? make(code!, message, details, cause) : new IshException(code ?? "", message, details, cause);

    internal static IshException InvalidArgument(string message) => Create("invalid_argument", message, default, null);

    /// <summary>Throws an error already built (a throw that is an expression).</summary>
    internal static T Raise<T>(IshException error) => throw error;

    /// <summary>Throws the error of a failure the host found itself (library, JSON, a handle it holds): the same decoding as an envelope of Rust, with the code it names or none.</summary>
    internal static T Host<T>(string? code, string message, Exception? cause = null)
    {
        var envelope = "{\"ok\":false,\"error\":" + JsonSerializer.Serialize(message) + (code is null ? "" : ",\"code\":" + JsonSerializer.Serialize(code)) + "}";
        return Raise<T>(FromEnvelope(Codec.Parse(envelope), null, cause));
    }

    /// <summary>The statement form of `Host`.</summary>
    [System.Diagnostics.CodeAnalysis.DoesNotReturn]
    internal static void Fail(string? code, string message, Exception? cause = null)
    {
        Host<int>(code, message, cause);
        throw null!;
    }

    /// <summary>The typed error of a failed envelope; when the call failed because of a host request, that request's host error is the cause.</summary>
    internal static IshException FromEnvelope(JsonElement envelope, Session? session, Exception? hostCause = null)
    {
        var details = Codec.Member(envelope, "details", JsonValueKind.Object) ?? default;
        var message = Codec.Member(envelope, "error", JsonValueKind.String)?.GetString() ?? "native call failed";
        var code = Codec.Member(envelope, "code", JsonValueKind.String)?.GetString();
        return Create(code, message, details, Cause(session, details, hostCause));
    }

    private static Exception? Cause(Session? session, JsonElement details, Exception? hostCause) =>
        session is not null && Codec.Member(details, "callback_id", JsonValueKind.Number) is { } id && id.TryGetUInt64(out var number) ? session.Failure(number) : hostCause;
}

%%classes%%
