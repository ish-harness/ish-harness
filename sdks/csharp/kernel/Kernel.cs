// The kernel is the only hand-written code in the generated C# SDK.
//
// It carries bytes across the C ABI (Call), serves the completion requests of a native call (Run) or of a Rust handle
// whose requests outlive the call (Retain), turning a CancellationToken into a native cancellation token. It knows
// nothing about operations, payload shapes or results. sdks/generator/check_generated.py caps its size and rejects
// operation names.
using System.Collections.Concurrent;
using System.Text;
using System.Text.Json;
using Ish.Harness.Native;

namespace Ish.Harness.Kernel;

/// <summary>Serves one completion request: (name, args JSON) in, completion text out (null: the JSON null). An
/// exception fails the request with its failure report. cancellation fires when Rust abandons the request
/// (`__ish_cancel`) or the call's own token is cancelled.</summary>
internal delegate Task<string?> CompletionHandler(string name, string args, CancellationToken cancellation);

/// <summary>Thrown by a CompletionHandler of a blocking call whose host handler answered with a pending task: the kernel
/// rejects the request with ish_ffi_callback_reject_async and Rust ends the call with async_handler_in_sync_call.</summary>
internal sealed class AsyncHandlerInSyncCall : Exception;

/// <summary>A client of the process's library: disposing it fails its later calls; the library stays loaded (the Rust
/// runtime owns threads that outlive any client).</summary>
internal sealed class KernelClient : IDisposable
{
    private volatile bool _closed;

    static KernelClient() => NativeLib.Notify = Notify;

    /// <summary>A client of the process's library, which NativeLoader finds, loads and checks on first use.</summary>
    public KernelClient(string? path = null) => Lib = NativeLoader.Load(path);

    /// <summary>The generated P/Invoke layer. Host callbacks must go through Run or Retain.</summary>
    public NativeLib Lib { get; }

    /// <summary>Closes this client; later calls fail.</summary>
    public void Dispose() => _closed = true;

    private T Locked<T>(Func<T> body)
    {
        ObjectDisposedException.ThrowIf(_closed, this);
        return body();
    }

    /// <summary>The one bridge to Rust: operation name and UTF-8 JSON payload in, UTF-8 JSON envelope out.</summary>
    public byte[] Call(byte[] operation, byte[] payload) => Locked(() => Lib.Call(operation, payload));

    // User data handed to Rust is an id into this table, not a raw pointer: a stale or forged id is looked up safely.
    private static readonly ConcurrentDictionary<nint, Session> Sessions = new();
    private static long _lastSession;

    private sealed record Session(NativeLib Lib, CompletionHandler Serve, CancellationToken Cancellation, Action? Closed)
    {
        public readonly ConcurrentDictionary<ulong, Exception> Failures = new(); // host failures by request id
        public readonly ConcurrentDictionary<ulong, CancellationTokenSource> Pending = new(); // requests in flight
    }

    private static nint Open(Session session)
    {
        var id = (nint)Interlocked.Increment(ref _lastSession);
        Sessions[id] = session;
        return id;
    }

    // Releases a session; Rust takes no completion of the requests it still has in flight, so their tokens are cancelled.
    private static void Release(nint id)
    {
        if (Sessions.TryRemove(id, out var session))
            foreach (var pending in session.Pending.Values) Cancel(pending);
    }

    /// <summary>Runs a completion entry point: run receives the user data and a native cancellation token (0 when
    /// cancellation can never fire; one already cancelled is cancelled before run, so Rust refuses the call). Returns
    /// the raw response and the host failures by request id.</summary>
    public (byte[] Raw, IReadOnlyDictionary<ulong, Exception> Failures) Run(CompletionHandler serve, CancellationToken cancellation,
        Func<nint, nint, byte[]> run) => Locked(() =>
    {
        var session = new Session(Lib, serve, cancellation, null);
        var handle = Open(session);
        var token = cancellation.CanBeCanceled ? Lib.CancellationTokenNew() : 0;
        try
        {
            // Disposing the registration waits for a cancel in flight, so the token is still alive when it runs.
            using (cancellation.Register(() => Lib.CancellationTokenCancel(token))) return (run(handle, token), session.Failures);
        }
        finally
        {
            if (token != 0) Lib.CancellationTokenFree(token);
            Release(handle);
        }
    });

    /// <summary>Runs a completion entry point whose requests outlive the call. The session lives until Rust's notice
    /// whose name ends in "_closed" (then closed runs), or until Release: call it when Rust refused the call, because no
    /// notice follows then.</summary>
    public (byte[] Raw, Action Release) Retain(CompletionHandler serve, Action? closed, Func<nint, byte[]> run) => Locked(() =>
    {
        var handle = Open(new Session(Lib, serve, CancellationToken.None, closed));
        try { return (run(handle), (Action)(() => Release(handle))); }
        catch
        {
            Release(handle);
            throw;
        }
    });

    /// <summary>The host failure a live session keeps under a request id (requests that outlive their call).</summary>
    public static Exception? LiveFailure(ulong id) =>
        Sessions.Values.Select(session => session.Failures.GetValueOrDefault(id)).FirstOrDefault(failure => failure is not null);

    private static void Cancel(CancellationTokenSource source) { try { source.Cancel(); } catch (ObjectDisposedException) { } }

    // The partial-output sink (ish_ffi_callback_chunk) of the request the calling handler serves, null outside one.
    private static readonly AsyncLocal<Action<string>?> RequestChunks = new();
    public static Action<string>? Chunks => RequestChunks.Value;

    // Every completion request and notice lands here and returns at once; nothing may escape into Rust. A request runs
    // its handler on the thread pool under its own token (linked to the call's) and is completed, or failed with the
    // failure report (the exception kept under the request id). Notices have id 0: `__ish_cancel` {id} cancels a
    // request in flight; a name ending in `_closed` releases a retained session and runs its closed handler.
    private static void Notify(nint user, ulong id, string name, string args)
    {
        if (!Sessions.TryGetValue(user, out var session)) return;
        try
        {
            if (id == 0 && name == "__ish_cancel")
            {
                if (session.Pending.TryGetValue(JsonDocument.Parse(args).RootElement.GetProperty("id").GetUInt64(), out var source)) Cancel(source);
            }
            else if (id == 0 && name.EndsWith("_closed", StringComparison.Ordinal))
            {
                Release(user);
                session.Closed?.Invoke();
            }
            else if (id != 0)
            {
                var request = session.Pending[id] = CancellationTokenSource.CreateLinkedTokenSource(session.Cancellation);
                _ = Task.Run(async () =>
                {
                    RequestChunks.Value = text => session.Lib.CallbackChunk(Encoding.UTF8.GetBytes(text), id);
                    var refused = false;
                    try { session.Lib.CallbackComplete(Encoding.UTF8.GetBytes(await session.Serve(name, args, request.Token).ConfigureAwait(false) ?? "null"), id); }
                    // Rust refuses the request (async_handler_in_sync_call) and ends it on its side; the handler's token
                    // stays as it is (the pending handler may still watch it, and only the caller's cancellation reaches it).
                    catch (AsyncHandlerInSyncCall) { refused = true; session.Lib.CallbackRejectAsync(id); }
                    catch (Exception error) { session.Failures[id] = error; session.Lib.CallbackFail(Encoding.UTF8.GetBytes(IshException.Report(error)), id); }
                    finally { if (session.Pending.TryRemove(id, out _) && !refused) request.Dispose(); }
                });
            }
        }
        catch (Exception error) { if (id != 0) session.Lib.CallbackFail(Encoding.UTF8.GetBytes(IshException.Report(error)), id); }
    }
}
