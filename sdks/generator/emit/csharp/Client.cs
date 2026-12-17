#nullable enable

using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;
using Ish.Harness.Native;

namespace Ish.Harness;

/// <summary>Options of <see cref="%%CLIENT%%.Open"/>.</summary>
public sealed record ClientOptions
{
    /// <summary>Path of the native ISH library to load.</summary>
    public string? NativeLibrary { get; set; }
}

/// <summary>What one entry point call needs: its payload, the handlers it serves and the handler mask.</summary>
internal sealed record Prepared(string Entry, string Payload, IReadOnlyDictionary<string, Route> Routes, Route? Fallback, uint Mask);

/// <summary>The explicit client every class and call belongs to.</summary>
public sealed partial class %%CLIENT%% : IDisposable, IAsyncDisposable
{
    private readonly ulong _id;

    private %%CLIENT%%(ulong id)
    {
        _id = id;
    }

    /// <summary>Opens a client: loads the native library (or checks the one the process already loaded).</summary>
    public static %%CLIENT%% Open(ClientOptions options)
    {
        Library.Load(options.NativeLibrary);
        return new %%CLIENT%%(Library.ClientOpen());
    }

    /// <summary>The async form of `Open`.</summary>
    public static Task<%%CLIENT%%> OpenAsync(ClientOptions options) => Task.Run(() => Open(options));

    /// <summary>Closes the client; every later call fails with Rust's `client_closed` error. Idempotent.</summary>
    public void Close() => Runtime.OpenEnvelope(Library.ClientClose(_id));

    /// <summary>The async form of `Close`.</summary>
    public Task CloseAsync() => Task.Run(Close);

    /// <summary>Whether `Close` was called.</summary>
    public bool IsClosed() => Library.ClientIsClosed(_id) != 0;

    /// <summary>Closes the client.</summary>
    public void Dispose() => Close();

    /// <summary>Closes the client (the async form of `Dispose`).</summary>
    public ValueTask DisposeAsync() => new(CloseAsync());

    /// <summary>The ABI version of the native core.</summary>
    public AbiVersion AbiVersion()
    {
        RequireOpen();
        var encoded = Library.AbiVersion();
        return new AbiVersion { Major = encoded >> 16, Minor = encoded & 0xffff };
    }

    /// <summary>The async form of `AbiVersion`.</summary>
    public Task<AbiVersion> AbiVersionAsync() => Task.Run(AbiVersion);

    internal void RequireOpen() => Runtime.OpenEnvelope(Library.ClientRequireOpen(_id));

    internal T Call<T>(string operation, object request, Cancellation? cancel = null, Session? session = null)
    {
        RequireOpen();
        return Codec.Decode<T>(Runtime.NativeCall(operation, Codec.Encode(request), cancel, session));
    }

    internal async Task<T> CallAsync<T>(string operation, object request, Cancellation? cancel = null, CancellationToken cancellationToken = default)
    {
        using var link = new TaskLink(cancel, cancellationToken);
        return await Task.Run(() => Call<T>(operation, request, link.Cancellation)).ConfigureAwait(false);
    }

    /// <summary>Runs one completion entry point with the handlers given (a route per callback name, an optional fallback).</summary>
    internal JsonElement RunEntryCall(Prepared call, Cancellation? cancel, bool allowAsync)
    {
        RequireOpen();
        var session = new Session(call.Routes, call.Fallback, allowAsync);
        return Runtime.OpenEnvelope(Runtime.RunEntry(call.Entry, call.Payload, session, cancel, call.Mask), session);
    }

    internal async Task<JsonElement> RunEntryCallAsync(Prepared call, Cancellation? cancel, CancellationToken cancellationToken = default)
    {
        RequireOpen();
        using var link = new TaskLink(cancel, cancellationToken);
        var session = new Session(call.Routes, call.Fallback, true);
        return Runtime.OpenEnvelope(await Runtime.RunEntryAsync(call.Entry, call.Payload, session, link.Cancellation, call.Mask).ConfigureAwait(false), session);
    }

    private sealed record LayerReply
    {
        [JsonPropertyName("request")]
        public JsonElement Request { get; set; }
    }

    /// <summary>The request merged by Rust (`agent.request.layer`) with the members a facade carries: `defaults` under it, `members` over it.
    /// A member the facade has no value for (null) is not sent.</summary>
    internal T Layer<T>(T request, IReadOnlyDictionary<string, object?>? defaults, IReadOnlyDictionary<string, object?>? members)
    {
        RequireOpen();
        var layers = new object?[] { Given(defaults), request, Given(members) };
        var merged = Codec.Decode<LayerReply>(Runtime.NativeCall("agent.request.layer", Codec.Encode(new Dictionary<string, object?> { ["layers"] = layers })));
        return Codec.Decode<T>(merged.Request);
    }

    private static Dictionary<string, object?>? Given(IReadOnlyDictionary<string, object?>? members) =>
        members?.Where(member => member.Value is not null).ToDictionary(member => member.Key, member => member.Value);

    /// <summary>The payload of an operation run through `ish_ffi_call_with_completion_handlers`: the request with the names of the handlers served.</summary>
    internal static string HandlersPayload(string operation, object request, IReadOnlyCollection<string> names)
    {
        var body = JsonNode.Parse(Codec.Encode(request))!.AsObject();
        body["registered_handlers"] = JsonSerializer.SerializeToNode(names, Codec.Options);
        return $"{{\"operation\":{Codec.Encode(operation)},\"payload\":{body.ToJsonString()}}}";
    }

%%methods%%}
