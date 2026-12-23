#nullable enable

using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;
using Ish.Harness.Native;

namespace Ish.Harness;

/// <summary>What one entry point call needs: its payload, the handlers it serves and the handler mask.</summary>
internal sealed record Prepared(string Entry, string Payload, IReadOnlyDictionary<string, Route> Routes, Route? Fallback, uint Mask);

/// <summary>The operation layer every class runs on: one typed call per operation, over the process-wide native library (loaded on first use).</summary>
internal static partial class Core
{
    internal static T Call<T>(string operation, object? request, Cancellation? cancel = null, Session? session = null) =>
        Codec.Decode<T>(Runtime.NativeCall(operation, Codec.Encode(request), cancel, session));

    internal static async Task<T> CallAsync<T>(string operation, object? request, Cancellation? cancel = null, CancellationToken cancellationToken = default)
    {
        using var link = new TaskLink(cancel, cancellationToken);
        return await Task.Run(() => Call<T>(operation, request, link.Cancellation)).ConfigureAwait(false);
    }

    /// <summary>Runs `work` on a worker under a cancellation that also follows the host task token.</summary>
    internal static async Task<T> Work<T>(Func<Cancellation?, T> work, Cancellation? cancel, CancellationToken cancellationToken)
    {
        using var link = new TaskLink(cancel, cancellationToken);
        return await Task.Run(() => work(link.Cancellation)).ConfigureAwait(false);
    }

    /// <summary>Runs one completion entry point with the handlers given (a route per callback name, an optional fallback).</summary>
    internal static JsonElement RunEntryCall(Prepared call, Cancellation? cancel, bool allowAsync)
    {
        var session = new Session(call.Routes, call.Fallback, allowAsync);
        return Runtime.OpenEnvelope(Runtime.RunEntry(call.Entry, call.Payload, session, cancel, call.Mask), session);
    }

    internal static async Task<JsonElement> RunEntryCallAsync(Prepared call, Cancellation? cancel, CancellationToken cancellationToken = default)
    {
        using var link = new TaskLink(cancel, cancellationToken);
        var session = new Session(call.Routes, call.Fallback, true);
        return Runtime.OpenEnvelope(await Runtime.RunEntryAsync(call.Entry, call.Payload, session, link.Cancellation, call.Mask).ConfigureAwait(false), session);
    }

    /// <summary>Runs `call`, then closes the handle opened for it, whether it returned or failed: its own error wins over an error of the close.</summary>
    internal static T Closing<T>(HandleCell opened, Func<T> call)
    {
        T answer;
        try
        {
            answer = call();
        }
        catch
        {
            try
            {
                opened.Close();
            }
            catch
            {
            }
            throw;
        }
        opened.Close();
        return answer;
    }

    private sealed record LayerReply
    {
        [JsonPropertyName("request")]
        public JsonElement Request { get; set; }
    }

    /// <summary>The request Rust merges (`agent.request.layer`) from layers: a member present in a later layer replaces the same member of an earlier one.</summary>
    internal static JsonElement Layer(params object?[] layers) =>
        Codec.Decode<LayerReply>(Runtime.NativeCall("agent.request.layer", Codec.Encode(new Dictionary<string, object?> { ["layers"] = layers }))).Request;

    /// <summary>The request of a call with the members the call fixes (its own handle, constants, carried members) laid over it by Rust (`agent.request.layer`).</summary>
    internal static Dictionary<string, object?> Layered(Dictionary<string, object?> request, Dictionary<string, object?> fixedMembers)
    {
        var merged = Layer(null, request, fixedMembers);
        var members = new Dictionary<string, object?>();
        foreach (var member in merged.EnumerateObject()) members[member.Name] = member.Value.Clone();
        return members;
    }

    /// <summary>Sets a request member that is given: an unset member (null) is absent on the wire, never null.</summary>
    internal static void Put(Dictionary<string, object?> body, string key, object? value)
    {
        if (value is not null) body[key] = value;
    }

    /// <summary>A plain text member (`empty_unset` in api.json): the empty string is not set, like null, so the member is not sent.</summary>
    internal static string? Plain(string? value) => value is "" ? null : value;

    /// <summary>Sets a member of the object a request holds under `parent` when it is given; the object exists once one member is.</summary>
    internal static void PutIn(Dictionary<string, object?> body, string parent, string key, object? value)
    {
        if (value is null) return;
        if (!body.TryGetValue(parent, out var nested)) body[parent] = nested = new Dictionary<string, object?>();
        ((Dictionary<string, object?>)nested!)[key] = value;
    }

    /// <summary>The handle ids of objects (each object creates its handle on first use).</summary>
    internal static List<string>? Handles<T>(IEnumerable<T>? items, Func<T, string> handle) => items?.Select(handle).ToList();

    /// <summary>The payload of an operation run through `ish_ffi_call_with_completion_handlers`: the request with the names of the handlers served.</summary>
    internal static string HandlersPayload(string operation, object request, IReadOnlyCollection<string> names)
    {
        // The request's own text with the names added as its last member (Rust keeps the last of a repeated key): the request is encoded once and
        // never read back, so what the codec writes (a non-finite float Rust refuses with its own error) reaches Rust as it is.
        var body = Codec.Encode(request);
        var names_ = $"\"registered_handlers\":{Codec.Encode(names)}";
        var payload = body == "{}" ? $"{{{names_}}}" : $"{body[..^1]},{names_}}}";
        return $"{{\"operation\":{Codec.Encode(operation)},\"payload\":{payload}}}";
    }

}

/// <summary>A secret member as debug text shows it (runtime.json debug_text): names, never values.</summary>
internal static class Redacted
{
    internal static string Text(object? value) => Show(JsonSerializer.SerializeToElement(value));

    private static string Show(JsonElement value) => value.ValueKind switch
    {
        JsonValueKind.Object => Names(value),
        JsonValueKind.Array => $"[{string.Join(", ", value.EnumerateArray().Select(Item))}]",
        _ => Scalar(value.ToString()),
    };

    private static string Scalar(string text) => text.Length == 0 ? text : "<redacted>";

    // the only objects in a secret list are name-value pairs: the name is shown
    private static string Item(JsonElement item) => item.ValueKind == JsonValueKind.Object ? $"{{name = {Named(item)}, value = <redacted>}}" : Show(item);

    private static string Named(JsonElement pair) => pair.TryGetProperty("name", out var name) ? name.ToString() : "";

    private static string Names(JsonElement value) => $"{{{string.Join(", ", value.EnumerateObject().Select(member => $"{member.Name} = <redacted>"))}}}";
}
