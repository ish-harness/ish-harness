#nullable enable

using System.Text.Json;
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

    /// <summary>Sets a request member: one that holds no value is marked, and Rust leaves it out.</summary>
    internal static void Put(Dictionary<string, object?> body, string key, object? value) => body[key] = value ?? Mark.Omit;

    /// <summary>Whether `given` is an `async` lambda on a callback that returns nothing (async void). Rust is told with the registration and refuses it.</summary>
    internal static bool AsyncVoid(Delegate? given) => given?.Method.ReturnType == typeof(void) && given.Method.IsDefined(typeof(System.Runtime.CompilerServices.AsyncStateMachineAttribute), false);

    /// <summary>Serves a function of the application under `route` when it is given.</summary>
    internal static void Serve<T>(Dictionary<string, T> table, string route, Delegate? given, T handler, List<string>? names = null)
    {
        var plan = Runtime.OpenEnvelope(Library.UnionVariant("HostBindings", Codec.Encode(new[] { new { name = route, given = given is not null, async_void = AsyncVoid(given) } })));
        foreach (var binding in plan.GetProperty("bindings").EnumerateArray()) { var name = binding.GetProperty("name").GetString()!; table[name] = handler; names?.Add(name); }
    }

    /// <summary>Rust's wire representation of a plain text member.</summary>
    internal static string? Plain(string? value) => Runtime.OpenEnvelope(Library.UnionVariant("WirePlainText", JsonSerializer.Serialize(value, Codec.Options))).GetString();

    /// <summary>Sets a nested request member as Rust places it.</summary>
    internal static void PutIn(Dictionary<string, object?> body, string parent, string key, object? value)
    {
        var request = Runtime.OpenEnvelope(Library.UnionVariant("HostNestedMembers", Codec.Encode(new object?[] { body, new[] { new object?[] { parent, key, value } } }))).GetProperty("request");
        body.Clear();
        foreach (var member in request.EnumerateObject()) body[member.Name] = member.Value.Clone();
    }

    /// <summary>The handle ids of objects (each object creates its handle on first use).</summary>
    internal static List<string>? Handles<T>(IEnumerable<T>? items, Func<T, string> handle) => items?.Select(handle).ToList();

    /// <summary>The request and registered names as Rust prepares them.</summary>
    internal static string RegisteredBody(object request, string field, IReadOnlyCollection<string> names, string? by, bool fallback, bool omit) =>
        HostBody("HostRegisteredBody", new object[] { Codec.Encode(request), new { field, names, by, fallback, omit_when_fallback = omit } });

    /// <summary>The completion envelope of an operation with registered handlers.</summary>
    internal static string HandlersPayload(string operation, object request, IReadOnlyCollection<string> names) =>
        HostBody("CallEnvelope", new object[] { operation, Codec.Encode(request), new { field = "registered_handlers", names } });

    internal static string HostBody(string kind, object[] input) =>
        Runtime.OpenEnvelope(Library.UnionVariant(kind, Codec.Encode(input))).GetProperty("text").GetString()!;

}

/// <summary>A secret member as debug text shows it (runtime.json debug_text): names, never values.</summary>
internal static class Redacted
{
    /// <summary>Rust's answer (`ish_ffi_union_variant("DebugText", ..)`) in C#'s form. It never fails on a value: Rust hides what it refuses
    /// and what the serializer cannot write.</summary>
    internal static string Text(object? value, string union)
    { try { return Runtime.DebugText(value, union); } catch (Exception error) { Runtime.Unheard(error); return %%placeholder%%; } } // never the secret, never empty
}

/// <summary>The turn of one pull: over when `Mine` completes, which is never before the pulls made before it are over.</summary>
internal sealed record Turn(string Stream, ulong Ticket, bool Ready)
{
    internal void Leave() => Pulls.Cursor(new { action = "leave", stream = Stream, ticket = Ticket });
}

internal sealed class Pulls(string operation, HandleCell stream, Action<string>? follow = null)
{
    /// <summary>The cell a loop's pull names.</summary>
    internal ulong Cell => stream.Key;

    internal Turn Enter() {
        var id = stream.OpenStream();
        var turn = Cursor(new { action = "enter", stream = id });
        return new Turn(id, turn.GetProperty("ticket").GetUInt64(), turn.GetProperty("ready").GetBoolean());
    }

    /// <summary>The event behind the last one handed out; null at the end. It is handed out even when it cannot be decoded: its error is raised
    /// once, and the next pull goes on behind it.</summary>
    internal T? Take<T>(Turn turn, Cancellation? cancellation, ulong? cell = null) where T : class
    {
        try
        {
            // One call: Rust waits for the turn, asks for the event behind the last one and receives it.
            // A loop's pull names the handle: its failure closes it.
            var request = Codec.Encode(new { stream = turn.Stream, ticket = turn.Ticket, operation, cell });
            var envelope = cancellation is null && turn.Ready ? Runtime.PullHere(request) : Runtime.RunEntry("ish_ffi_host_stream_wait", request, new Session(null, null), cancellation, 0);
            var answer = Runtime.OpenEnvelope(envelope);
            return Ended(Received<T>(answer, cell));
        }
        // a loop's pull failed, and Rust closed the stream with it: what follows is done, and its failure is a warning beside the pull's
        catch { Failed(cell); throw; }
        finally
        {
            turn.Leave();
        }
    }

    private T? Ended<T>(T? item) where T : class { if (item is null) follow?.Invoke("end"); return item; }

    private void Failed(ulong? cell) { if (cell is not null) Runtime.Leave(() => follow?.Invoke("iteration_error")); }

    /// <summary>A loop (it names its cell) whose event cannot be decoded raises that error; Rust closes its stream.</summary>
    private static T? Received<T>(JsonElement answer, ulong? cell) where T : class
    {
        try { return answer.TryGetProperty("event", out var item) ? Codec.Decode<T>(item) : null; }
        catch { Cursor(new { action = "undecoded", cell }); throw; }
    }

    internal static JsonElement Cursor(object command) => Runtime.OpenEnvelope(Library.UnionVariant("HostStream", Codec.Encode(command)));

    /// <summary>Runs a pull on a worker, under a cancellation that also follows the host task token.</summary>
    internal async Task<T?> TakeAsync<T>(Func<Turn, Cancellation?, T?> pull, Cancellation? cancellation, CancellationToken cancellationToken) where T : class
    {
        using var link = new TaskLink(cancellation, cancellationToken);
        var turn = Enter();
        return await Task.Run(() => pull(turn, link.Cancellation)).ConfigureAwait(false);
    }
}
