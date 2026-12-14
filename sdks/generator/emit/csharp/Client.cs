#nullable enable

using System.Text.Json;
using Ish.Harness.Native;

namespace Ish.Harness;

/// <summary>Options of <see cref="IshClient.Open"/>.</summary>
public sealed record ClientOptions
{
    /// <summary>Path of the native ISH library to load.</summary>
    public string? NativeLibrary { get; init; }
}

/// <summary>What one entry point call needs: its payload, the handlers it serves and the handler mask.</summary>
internal sealed record Prepared(string Entry, string Payload, IReadOnlyDictionary<string, Route> Routes, Route? Fallback, uint Mask);

/// <summary>The explicit client every class and call belongs to.</summary>
public sealed partial class IshClient : IDisposable, IAsyncDisposable
{
    private int _closed;

    private IshClient()
    {
    }

    /// <summary>Opens a client: loads the native library (or checks the one the process already loaded).</summary>
    public static IshClient Open(ClientOptions? options = null)
    {
        Library.Load(options?.NativeLibrary);
        return new IshClient();
    }

    /// <summary>The async form of `Open`.</summary>
    public static Task<IshClient> OpenAsync(ClientOptions? options = null) => Task.Run(() => Open(options));

    /// <summary>Closes the client; every later call fails with Rust's `client_closed` error. Idempotent.</summary>
    public void Close() => Interlocked.Exchange(ref _closed, 1);

    /// <summary>The async form of `Close`.</summary>
    public Task CloseAsync()
    {
        Close();
        return Task.CompletedTask;
    }

    /// <summary>Whether `Close` was called.</summary>
    public bool IsClosed => Volatile.Read(ref _closed) != 0;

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

    internal void RequireOpen()
    {
        if (IsClosed) Runtime.Require<int>("client", "closed", null);
    }

    internal T Call<T>(string operation, object request, CancellationToken cancel)
    {
        RequireOpen();
        return Codec.Decode<T>(Runtime.NativeCall(operation, Codec.Encode(request), cancel));
    }

    internal Task<T> CallAsync<T>(string operation, object request, CancellationToken cancel) => Task.Run(() => Call<T>(operation, request, cancel));

    /// <summary>Runs one completion entry point with the handlers given (a route per callback name, an optional fallback).</summary>
    internal JsonElement RunEntryCall(Prepared call, CancellationToken cancel, bool allowAsync)
    {
        RequireOpen();
        var session = new Session(call.Routes, call.Fallback, allowAsync);
        return Runtime.OpenEnvelope(Runtime.RunEntry(call.Entry, call.Payload, session, cancel, call.Mask), session);
    }

    internal async Task<JsonElement> RunEntryCallAsync(Prepared call, CancellationToken cancel)
    {
        RequireOpen();
        var session = new Session(call.Routes, call.Fallback, true);
        return Runtime.OpenEnvelope(await Runtime.RunEntryAsync(call.Entry, call.Payload, session, cancel, call.Mask).ConfigureAwait(false), session);
    }

    /// <summary>The payload of an operation run through `ish_ffi_call_with_completion_handlers`: the request with the names of the handlers served.</summary>
    internal static string HandlersPayload(string operation, object request, IReadOnlyCollection<string> names)
    {
        var text = Codec.Encode(request);
        var list = Codec.Encode(names);
        var body = text == "{}" ? $"{{\"registered_handlers\":{list}}}" : $"{text[..^1]},\"registered_handlers\":{list}}}";
        return $"{{\"operation\":{Codec.Encode(operation)},\"payload\":{body}}}";
    }

%%methods%%}
