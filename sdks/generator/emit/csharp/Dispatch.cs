#nullable enable
// Conformance support: the typed client method of an operation, called from an operation name and a JSON payload. Every request and
// response passes through the SDK's types.

using System.Text.Json;
using Ish.Harness;

namespace Ish.Harness.Conformance;

public static class Dispatch
{
    /// <summary>The code of the error a payload gets when the SDK's typed request cannot hold it (a value of another JSON type than the member
    /// declares): the runner then sends the payload to Rust unchanged, so that Rust's own refusal is observed.</summary>
    public const string Unrepresentable = "runner_unrepresentable";

    private static JsonElement Wrap(object? response) => Codec.ToElement(response);

    private static T Typed<T>(JsonElement payload)
    {
        try
        {
            return Codec.Decode<T>(payload);
        }
        catch (IshException error) when (error.Code == "invalid_argument")
        {
            throw new IshException(error.Message, Unrepresentable, error.Details, error);
        }
    }

    /// <summary>One operation sent to the Rust core as the JSON it was given.</summary>
    public static JsonElement Raw(string operation, JsonElement payload) => Runtime.NativeCall(operation, Codec.Encode(payload));

    /// <summary>The answer of the typed client method of `operation`; null when the SDK has no client method for it.</summary>
    public static JsonElement? Call(%%CLIENT%% client, string operation, JsonElement payload)
    {
        return operation switch
        {
%%arms%%            _ => null,
        };
    }
}
