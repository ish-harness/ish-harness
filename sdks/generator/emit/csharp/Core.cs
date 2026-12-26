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

    /// <summary>Runs `work` on a worker under a cancellation that also follows the host task token.</summary>
    internal static async Task<T> Work<T>(Func<Cancellation?, T> work, Cancellation? cancel, CancellationToken cancellationToken)
    {
        using var link = new TaskLink(cancel, cancellationToken);
        return await Task.Run(() => work(link.Cancellation)).ConfigureAwait(false);
    }

    /// <summary>Runs one completion entry point with the handlers given (a route per callback name, an optional fallback).</summary>
    internal static JsonElement RunEntryCall(Prepared call, Cancellation? cancel)
    {
        var session = new Session(call.Routes, call.Fallback);
        return Runtime.OpenEnvelope(Runtime.RunEntry(call.Entry, call.Payload, session, cancel, call.Mask), session);
    }

    internal static async Task<JsonElement> RunEntryCallAsync(Prepared call, Cancellation? cancel, CancellationToken cancellationToken = default)
    {
        using var link = new TaskLink(cancel, cancellationToken);
        var session = new Session(call.Routes, call.Fallback);
        return Runtime.OpenEnvelope(await Runtime.RunEntryAsync(call.Entry, call.Payload, session, link.Cancellation, call.Mask).ConfigureAwait(false), session);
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
    internal static Dictionary<string, object?> Layered(Dictionary<string, object?>? held, Dictionary<string, object?> request, Dictionary<string, object?> fixedMembers)
    {
        var merged = Layer(held, request, fixedMembers);
        var members = new Dictionary<string, object?>();
        foreach (var member in merged.EnumerateObject()) members[member.Name] = member.Value.Clone();
        return members;
    }

    /// <summary>Bind the tool functions selected by Rust's catalog registration plan.</summary>
    internal static IEnumerable<(string, Route)> RegisterTools(string handle, string kind, IEnumerable<Tool> tools, System.Collections.Concurrent.ConcurrentDictionary<string, Route> served)
    {
        var items = tools.ToArray();
        var plan = Runtime.OpenEnvelope(Library.UnionVariant("HostMcpRegister", Codec.Encode(new { handle, kind, entries = items.Select(tool => new { descriptor = tool.Descriptor(), has_handler = tool.Handler() is not null }).ToArray() })));
        foreach (var binding in plan.GetProperty("installations").EnumerateArray()) served[binding.GetProperty("handler").GetString()!] = items[binding.GetProperty("index").GetInt32()].Handler()!.AsRoute();
        foreach (var name in plan.GetProperty("handlers").EnumerateArray()) yield return (name.GetString()!, served[name.GetString()!]);
    }

    /// <summary>Sets a request member that is given: an unset member (see `Codec.IsSet`) is absent on the wire, never null.</summary>
    internal static void Put(Dictionary<string, object?> body, string key, object? value) { if (Codec.IsSet(value)) body[key] = value; }

    /// <summary>Serves a function of the application under `route` when it is given.</summary>
    internal static void Serve(Dictionary<string, ToolHandler> table, string route, Delegate? given, ToolHandler handler) { if (given is not null) table[route] = handler; }

    /// <summary>A plain text member (`empty_unset` in api.json): the empty string is not set, like null, so the member is not sent.</summary>
    internal static string? Plain(string? value) => value is "" ? null : value;

    /// <summary>Sets a nested request member as Rust places it.</summary>
    internal static void PutIn(Dictionary<string, object?> body, string parent, string key, object? value)
    {
        var request = Runtime.OpenEnvelope(Library.UnionVariant("HostNestedMember", Codec.Encode(new object?[] { body, parent, key, value }))).GetProperty("request");
        body.Clear();
        foreach (var member in request.EnumerateObject()) body[member.Name] = member.Value.Clone();
    }

    /// <summary>The handle ids of objects (each object creates its handle on first use).</summary>
    internal static List<string>? Handles<T>(IEnumerable<T>? items, Func<T, string> handle) => items?.Select(handle).ToList();

    /// <summary>The request and registered names as Rust prepares them.</summary>
    internal static string RegisteredBody(object request, string field, IReadOnlyCollection<string> names, string? by, bool omit) =>
        HostBody("HostRegisteredBody", new object[] { Codec.Encode(request), new { field, names, by, omit } });

    /// <summary>The completion envelope of an operation with registered handlers.</summary>
    internal static string HandlersPayload(string operation, object request, IReadOnlyCollection<string> names) =>
        HostBody("CallEnvelope", new object[] { operation, Codec.Encode(request), new { field = "registered_handlers", names } });

    internal static string HostBody(string kind, object[] input) =>
        Runtime.OpenEnvelope(Library.UnionVariant(kind, Codec.Encode(input))).GetProperty("text").GetString()!;

}

/// <summary>A secret member as debug text shows it (runtime.json debug_text): names, never values.</summary>
internal static class Redacted
{
    private const string Placeholder = %%placeholder%%;

    /// <summary>Rust's answer (`ish_ffi_union_variant("DebugText", ..)`) in C#'s form. Debug text never throws: a value that cannot be sent
    /// is hidden whole.</summary>
    internal static string Text(object? value, string union)
    {
        try
        {
            return Runtime.DebugText(value, union);
        }
        catch (Exception)
        {
            return Placeholder;
        }
    }


}

/// <summary>The turn of one pull: over when `Mine` completes, which is never before the pulls made before it are over.</summary>
internal sealed record Turn(Task Before, TaskCompletionSource Mine)
{
    /// <summary>Waits for the pulls made before this one, or for its cancellation (Rust then refuses the pull).</summary>
    internal void Wait(Cancellation? cancellation)
    {
        var fired = new TaskCompletionSource();
        var unlink = cancellation?.OnCancel(() => fired.TrySetResult());
        Task.WaitAny(Before, fired.Task);
        unlink?.Invoke();
    }

    internal void Leave() => Before.ContinueWith(_ => Mine.TrySetResult(), TaskContinuationOptions.ExecuteSynchronously);
}

/// <summary>The pulls of one stream: one at a time, in the order they were made, each naming in `after` the last event handed out, which is what
/// Rust needs to answer the event behind it (and the same event again after a pull whose answer reached nobody).</summary>
internal sealed class Pulls(string operation, HandleCell stream)
{
    private readonly object _lock = new();
    private Task _last = Task.CompletedTask;

    internal Turn Enter()
    {
        var mine = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        lock (_lock)
        {
            var turn = new Turn(_last, mine);
            _last = mine.Task;
            return turn;
        }
    }

    /// <summary>The event behind the last one handed out; null at the end. It is handed out even when it cannot be decoded: its error is raised
    /// once, and the next pull goes on behind it.</summary>
    internal T? Take<T>(Turn turn, Cancellation? cancellation) where T : class
    {
        try
        {
            turn.Wait(cancellation);
            var id = stream.OpenStream();
            var request = Cursor(new { action = "request", stream = id });
            var answer = Core.Call<JsonElement>(operation, request, cancellation);
            Cursor(new { action = "receive", stream = id, request, answer });
            var item = Member(answer, "event");
            return item is null ? null : Codec.Decode<T>(item.Value);
        }
        finally
        {
            turn.Leave();
        }
    }

    private static JsonElement Cursor(object command) => Runtime.OpenEnvelope(Library.UnionVariant("HostStream", Codec.Encode(command)));

    private static JsonElement? Member(JsonElement answer, string name) =>
        answer.TryGetProperty(name, out var value) && value.ValueKind != JsonValueKind.Null ? value : null;

    /// <summary>Runs a pull on a worker, under a cancellation that also follows the host task token.</summary>
    internal async Task<T?> TakeAsync<T>(Func<Turn, Cancellation?, T?> pull, Cancellation? cancellation, CancellationToken cancellationToken) where T : class
    {
        using var link = new TaskLink(cancellation, cancellationToken);
        var turn = Enter();
        return await Task.Run(() => pull(turn, link.Cancellation)).ConfigureAwait(false);
    }
}
