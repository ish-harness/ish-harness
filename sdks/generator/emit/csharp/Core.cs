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

    /// <summary>Runs `call`, then closes the handle opened for it, whether it returned or failed: its own error wins over an error of the close.
    /// When only the close fails, the object the call made is disposed: nobody gets it.</summary>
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
        try
        {
            opened.Close();
        }
        catch
        {
            (answer as IDisposable)?.Dispose();
            throw;
        }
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

    /// <summary>Serves a function of the application under `route` when it is given.</summary>
    internal static void Serve(Dictionary<string, ToolHandler> table, string route, Delegate? given, ToolHandler handler)
    {
        if (given is not null) table[route] = handler;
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
    private const string Placeholder = %%placeholder%%;

    /// <summary>A value that cannot be shown member by member (no JSON form: NaN, a cycle, too deep) is the placeholder; debug text never throws.</summary>
    internal static string Text(object? value)
    {
        try
        {
            // a NaN or an infinity has a written form here, so a value holding one still shows its names
            return value is IEnumerable<global::Ish.Harness.Types.NameValue> pairs
                ? $"[{string.Join(", ", pairs.Select(pair => $"{{name = {pair?.Name}, value = {Placeholder}}}"))}]"
                : Show(JsonSerializer.SerializeToElement(value, Shown));
        }
        catch (Exception)
        {
            return Placeholder;
        }
    }

    private static readonly JsonSerializerOptions Shown = new() { NumberHandling = JsonNumberHandling.AllowNamedFloatingPointLiterals };

    private static string Show(JsonElement value) => value.ValueKind switch
    {
        JsonValueKind.Object => Names(value),
        JsonValueKind.Array => $"[{string.Join(", ", value.EnumerateArray().Select(Show))}]",
        _ => Scalar(value.ToString()),
    };

    private static string Scalar(string text) => text.Length == 0 ? text : Placeholder;

    private static string Names(JsonElement value) => $"{{{string.Join(", ", value.EnumerateObject().Select(member => $"{member.Name} = {Placeholder}"))}}}";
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
    private long? _after;

    /// <summary>The event handed out last. Any thread may pull, and one that was cancelled does not wait for the pulls before it.</summary>
    private long? After
    {
        get { lock (_lock) { return _after; } }
        set { lock (_lock) { _after = value; } }
    }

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
            var answer = Core.Call<JsonElement>(operation, new Dictionary<string, object?> { ["stream"] = stream.OpenStream(), ["after"] = After }, cancellation);
            After = Member(answer, "sequence")?.GetInt64();
            var item = Member(answer, "event");
            return item is null ? null : Codec.Decode<T>(item.Value);
        }
        finally
        {
            turn.Leave();
        }
    }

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
