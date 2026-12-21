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
        var before = Library.CancellationTokenLiveCount();
        static void Make() { for (var i = 0; i < 5; i++) _ = new Cancellation(); }
        Make();
        Check.That(Library.CancellationTokenLiveCount() >= before + 5, "five tokens are live");
        for (var i = 0; i < 100 && Library.CancellationTokenLiveCount() > before; i++)
        {
            GC.Collect();
            GC.WaitForPendingFinalizers();
            Thread.Sleep(10);
        }
        Check.That(Library.CancellationTokenLiveCount() <= before, "the finalizer released them");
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

    [Test]
    public static void EndingAStreamReleasesItsToken()
    {
        GC.Collect();
        GC.WaitForPendingFinalizers();
        var before = Library.CancellationTokenLiveCount();
        var stream = new Agent(modelHandler: (_, _) => new ModelResponse { Content = "done" }).Stream("x");
        foreach (var _ in stream) { }
        for (var i = 0; i < 300 && Library.CancellationTokenLiveCount() > before; i++) Thread.Sleep(10);
        Check.Equal(before, Library.CancellationTokenLiveCount(), "the end of the stream released it");
        stream.Close();
    }

    [Test]
    public static void AResultBeforeTheEndIsRustsErrorAndAfterTheEndReleasesTheToken()
    {
        GC.Collect();
        GC.WaitForPendingFinalizers();
        var before = Library.CancellationTokenLiveCount();
        var stream = new Agent(modelHandler: (_, _) => new ModelResponse { Content = "done" }).Stream("x");
        var early = Check.Throws<IshException>(() => stream.Result(), "a result before the end of the stream");
        Check.That(early.Message.Contains("has not finished"), early.Message);
        foreach (var _ in stream) { }
        Check.Equal("done", stream.Result().Content, "the result after the last event");
        for (var i = 0; i < 300 && Library.CancellationTokenLiveCount() > before; i++) Thread.Sleep(10);
        Check.That(Library.CancellationTokenLiveCount() <= before, "the end of the stream released its token");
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
}
