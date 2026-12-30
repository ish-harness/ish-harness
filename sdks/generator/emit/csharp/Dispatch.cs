#nullable enable
using System.Text.Json;
// Conformance support: the typed operation, called from an operation name and a JSON payload. Every request and
// response passes through the SDK's types.


namespace Ish.Harness.Conformance;

public static class Dispatch
{
    /// <summary>The answer of the typed operation `operation`; null when the SDK has no typed operation for it.</summary>
    public static JsonElement? Call(string operation, JsonElement payload, Cancellation? cancel = null, bool refused = false)
    {
        return operation switch
        {
%%arms%%            _ => null,
        };
    }
}
