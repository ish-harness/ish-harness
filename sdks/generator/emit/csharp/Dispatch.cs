#nullable enable
// Conformance support: the typed client method of an operation, called from an operation name and a JSON payload. Every request and
// response passes through the SDK's types.

using System.Text.Json;
using Ish.Harness;

namespace Ish.Harness.Conformance;

public static class Dispatch
{
    private static JsonElement Wrap(object? response) => Codec.ToElement(response);

    private static T Typed<T>(JsonElement payload) => Codec.Decode<T>(payload);

    /// <summary>The answer of the typed client method of `operation`; null when the SDK has no client method for it.</summary>
    public static JsonElement? Call(%%CLIENT%% client, string operation, JsonElement payload, Cancellation? cancel = null)
    {
        return operation switch
        {
%%arms%%            _ => null,
        };
    }
}
