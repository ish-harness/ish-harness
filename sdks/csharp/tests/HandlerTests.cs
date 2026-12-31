using System.Reflection;
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Native;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>Handler concurrency, Rust-owned cancellation state, async-handler refusal, host-task cancellation and cleanup.</summary>
public static class HandlerTests
{
    private static Func<HostModelRequest, ModelChunks, ModelResponse> ToolThenDone() => (request, _) =>
        (request.Messages ?? []).Any(m => m.Role == "tool")
            ? new ModelResponse { Content = "done" }
            : new ModelResponse { ToolCalls = [JsonSerializer.Deserialize<ToolCall>("""{"id":"call_1","name":"echo","arguments":{}}""")!] };

    private static Tool Echo(Func<JsonObject, Cancellation, object> run) => new("echo", "Echo", "", run);

    [Test]
    public static void ACancellationReadsTheStateRustHolds()
    {
        var cancel = new Cancellation();
        var other = new Cancellation();
        Check.That(!cancel.IsCancelled(), "a new Cancellation is not cancelled");
        Check.Equal(0, Library.CancellationTokenIsCancelledId(cancel.Token), "Rust's token is not cancelled");
        cancel.Cancel();
        Check.That(cancel.IsCancelled(), "cancelled");
        Check.Equal(1, Library.CancellationTokenIsCancelledId(cancel.Token), "Rust's token is cancelled");
        Check.That(!other.IsCancelled(), "another Cancellation is untouched");
        // Cancelling Rust's token directly is seen by the Cancellation: the state is Rust's, not a flag of the SDK.
        Library.CancellationTokenCancelId(other.Token);
        Check.That(other.IsCancelled(), "a cancel Rust holds is read through the native call");
    }

    [Test]
    public static void ACollectedCancellationReleasesItsToken()
    {
        // Cancelling an id answers 0 while Rust knows it and 1 once it is released: asked of these five ids only.
        static List<ulong> Make()
        {
            var ids = new List<ulong>();
            for (var i = 0; i < 5; i++)
            {
                var made = new Cancellation();
                Check.Equal(0, Library.CancellationTokenCancelId(made.Token), "the token is live");
                ids.Add(made.Token);
            }
            return ids;
        }
        var made = Make();
        GC.Collect();
        GC.WaitForPendingFinalizers();
        foreach (var id in made) Check.Equal(1, Library.CancellationTokenCancelId(id), "the finalizer released it");
    }

    [Test]
    public static void ASynchronousHandlerPollingItsCancellationSeesACancelDeliveredWhileItRuns()
    {
        var outer = new Cancellation();
        var saw = 0;
        var agent = new Agent(tools: [Echo((_, cancel) =>
        {
            outer.Cancel();
            for (var i = 0; i < 500 && !cancel.IsCancelled(); i++) Thread.Sleep(10);
            if (cancel.IsCancelled()) Volatile.Write(ref saw, 1);
            return "x";
        })], modelHandler: ToolThenDone());
        var response = agent.Run("x", cancellation: outer);
        Check.Equal("cancelled", response.StopReason.Value, "the cancelled run returns stop_reason cancelled");
        Check.Equal(1, Volatile.Read(ref saw), "the handler saw the cancel by polling");
    }

    [Test]
    public static void ABlockingCallRefusesAnAsynchronousToolBeforeInvokingIt()
    {
        var invoked = 0;
        var asynchronous = new AsyncTool("echo", "Echo", "", async (_, _) =>
        {
            Interlocked.Exchange(ref invoked, 1);
            await Task.Yield();
            return "x";
        });
        var agent = new Agent(tools: [asynchronous], modelHandler: ToolThenDone(), toolErrors: "raise");
        var error = Check.Throws<IshException>(() => agent.Run("x"), "blocking call");
        Check.Equal("async_handler_in_sync_call", error.Code, "Rust's code");
        Check.Equal(0, Volatile.Read(ref invoked), "the tool was never invoked");
        // The async form runs the same tool.
        var response = agent.RunAsync("x").GetAwaiter().GetResult();
        Check.Equal("done", response.Content, "async form");
        Check.Equal(1, Volatile.Read(ref invoked), "the async form invoked it");
    }

    [Test]
    public static async Task CancellingTheHostTaskCancelsTheRustOperation()
    {
        using var bus = new EventBus();
        var subscription = bus.Subscribe("*")!;
        using var source = new CancellationTokenSource();
        var poll = bus.PollAsync(subscription, waitMs: 10_000, cancellationToken: source.Token);
        await Task.Delay(100);
        source.Cancel();
        var error = await Check.ThrowsAsync<CancelledError>(() => poll, "cancelled task");
        Check.Equal("stream_cancelled", error.Code, "Rust's code");
        // Negative: a token nobody cancels leaves the poll to its own wait.
        using var idle = new CancellationTokenSource();
        var answer = await bus.PollAsync(subscription, waitMs: 50, cancellationToken: idle.Token);
        Check.That(answer is not null, "an uncancelled poll answers");
    }

    /// <summary>A stream with a tool call under a CancellationToken, the id of the token the stream owns for it, and what proves that the
    /// tool's request released its own: each is asked about by its id (releasing answers 1 once the SDK has released it).</summary>
    private static (AgentStream Stream, ulong Owned, Action RequestReleased) StreamWithItsTokens(CancellationToken token)
    {
        Cancellation? kept = null;
        Thread? serving = null;
        var stream = new Agent(tools: [Echo((_, cancel) =>
        {
            kept = cancel;
            serving = Thread.CurrentThread;
            return "x";
        })], modelHandler: ToolThenDone()).StreamAsync("x", cancellationToken: token).GetAwaiter().GetResult();
        var link = typeof(AgentStream).GetField("_link", BindingFlags.NonPublic | BindingFlags.Instance)!.GetValue(stream)!;
        var owned = ((Cancellation)link.GetType().GetProperty("Cancellation", BindingFlags.NonPublic | BindingFlags.Instance)!.GetValue(link)!).Token;
        return (stream, owned, () =>
        {
            Check.That(serving!.Join(TimeSpan.FromSeconds(10)), "the tool's request ended");
            Check.Equal(1, Library.CancellationTokenRelease(kept!.Token), "the request released its token");
            GC.KeepAlive(kept);
        });
    }

    [Test]
    public static void EndingAStreamReleasesItsToken()
    {
        using var source = new CancellationTokenSource();
        var (stream, owned, requestReleased) = StreamWithItsTokens(source.Token);
        foreach (var _ in stream) { }
        Check.Equal(1, Library.CancellationTokenRelease(owned), "the end of the stream released it");
        requestReleased();
        stream.Close();
    }

    [Test]
    public static void AResultBeforeTheEndIsRustsErrorAndAfterTheEndReleasesTheToken()
    {
        using var source = new CancellationTokenSource();
        var (stream, owned, requestReleased) = StreamWithItsTokens(source.Token);
        var early = Check.Throws<IshException>(() => stream.Result(), "a result before the end of the stream");
        Check.That(early.Message.Contains("has not finished"), early.Message);
        foreach (var _ in stream) { }
        Check.Equal("done", stream.Result().Content, "the result after the last event");
        Check.Equal(1, Library.CancellationTokenRelease(owned), "the end of the stream released its token");
        requestReleased();
        stream.Close();
    }

    [Test]
    public static async Task AnAsyncEnumeratorsTokenCancelsTheRustStream()
    {
        var started = new ManualResetEventSlim();
        var sawCancel = new ManualResetEventSlim();
        var agent = new Agent(tools: [Echo((_, cancel) =>
        {
            started.Set();
            for (var i = 0; i < 500 && !cancel.IsCancelled(); i++) Thread.Sleep(10);
            if (cancel.IsCancelled()) sawCancel.Set();
            return "x";
        })], modelHandler: ToolThenDone());
        await using var stream = await agent.StreamAsync("x");
        using var source = new CancellationTokenSource();
        var enumerator = ((IAsyncEnumerable<StreamEvent>)stream).GetAsyncEnumerator(source.Token);
        var pull = enumerator.MoveNextAsync().AsTask();
        Check.That(started.Wait(TimeSpan.FromSeconds(10)), "the host tool started");
        source.Cancel();
        try { await pull; } catch (IshException) { }
        Check.That(sawCancel.Wait(TimeSpan.FromSeconds(10)), "the running host tool saw Rust's cancel through the enumerator's token");
    }

    /// <summary>A loop whose token is cancelled between two events is refused as cancelled, never ended as if the stream had ended.</summary>
    [Test]
    public static async Task ACancelledAsyncLoopIsRefusedByRustNotEnded()
    {
        using var stream = new Agent(modelHandler: ToolThenDone(), tools: [Echo((_, _) => "x")]).Stream("x");
        using var source = new CancellationTokenSource();
        var enumerator = ((IAsyncEnumerable<StreamEvent>)stream).GetAsyncEnumerator(source.Token);
        Check.That(await enumerator.MoveNextAsync(), "the first event");
        source.Cancel();
        try
        {
            await enumerator.MoveNextAsync();
            Check.That(false, "a cancelled loop does not end normally");
        }
        catch (IshException error)
        {
            Check.Equal("stream_cancelled", error.Code, "Rust's code for the cancelled loop");
        }
        await enumerator.DisposeAsync();
    }

    /// <summary>Cancelling the enumeration's token closes the stream only when Rust says so: not once the stream has ended.</summary>
    [Test]
    public static async Task AnEnumerationCancelledAfterTheEndLeavesTheStreamOpen()
    {
        using var stream = new Agent(modelHandler: ToolThenDone(), tools: [Echo((_, _) => "x")]).Stream("x");
        using var source = new CancellationTokenSource();
        await foreach (var _ in ((IAsyncEnumerable<StreamEvent>)stream).WithCancellation(source.Token))
        {
            while (stream.Next() is not null)
            {
            }
            source.Cancel();
            await Task.Delay(200);
            Check.That(stream.Result() is not null, "the ended stream was not closed");
        }
    }

}
