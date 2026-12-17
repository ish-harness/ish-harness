using System.Text.Json;
using Ish.Harness.Native;

namespace Ish.Harness.Tests;

/// <summary>Handler concurrency, Rust-owned cancellation state, async-handler refusal, host-task cancellation and cleanup.</summary>
public static class HandlerTests
{
    private static JsonElement Json(string text) => JsonDocument.Parse(text).RootElement.Clone();

    private static readonly ToolDescriptor Echo = new() { Name = "echo", Description = "Echo", Parameters = JsonDocument.Parse("{}").RootElement };

    private static ModelHandler ToolThenDone() => ModelHandler.Blocking((request, _, _) =>
        (request.Messages ?? []).Any(m => m.Role == "tool")
            ? new ModelResponse { Content = "done" }
            : new ModelResponse { ToolCalls = [JsonSerializer.Deserialize<ToolCall>("""{"id":"call_1","name":"echo","arguments":{}}""")!] });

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
        using var client = IshClient.Open(new ClientOptions());
        var outer = new Cancellation();
        var saw = 0;
        var handlers = new AgentHandlers
        {
            Tools = [new HostTool { Descriptor = Echo, Handler = ToolHandler.Blocking((_, _, cancel) =>
            {
                outer.Cancel();
                for (var i = 0; i < 500 && !cancel.IsCancelled(); i++) Thread.Sleep(10);
                if (cancel.IsCancelled()) Volatile.Write(ref saw, 1);
                return Json("\"x\"");
            }) }],
            Model = ToolThenDone(),
        };
        Check.Throws<IshException>(() => client.AgentRun(new AgentRunRequest { UserPrompt = "x" }, handlers, outer), "the cancelled run");
        Check.Equal(1, Volatile.Read(ref saw), "the handler saw the cancel by polling");
    }

    [Test]
    public static void ABlockingCallRefusesAnAsynchronousHandlerBeforeInvokingIt()
    {
        using var client = IshClient.Open(new ClientOptions());
        var invoked = 0;
        var handlers = new AgentHandlers
        {
            Tools = [new HostTool { Descriptor = Echo, Handler = ToolHandler.Asynchronous(async (_, _, _) =>
            {
                Interlocked.Exchange(ref invoked, 1);
                await Task.Yield();
                return Json("\"x\"");
            }) }],
            Model = ToolThenDone(),
        };
        var error = Check.Throws<IshException>(() => client.AgentRun(new AgentRunRequest { UserPrompt = "x", ToolErrors = "raise" }, handlers), "blocking call");
        Check.Equal("async_handler_in_sync_call", error.Code, "Rust's code");
        Check.Equal(0, Volatile.Read(ref invoked), "the handler was never invoked");
        // The async form runs the same handler.
        var response = client.AgentRunAsync(new AgentRunRequest { UserPrompt = "x" }, handlers).GetAwaiter().GetResult();
        Check.Equal("done", response.Content, "async form");
        Check.Equal(1, Volatile.Read(ref invoked), "the async form invoked it");
    }

    [Test]
    public static async Task CancellingTheHostTaskCancelsTheRustOperation()
    {
        using var client = IshClient.Open(new ClientOptions());
        var bus = client.EventsCreate(new EventsCreateRequest());
        var subscription = client.EventsSubscribe(new EventsSubscribeRequest { Handle = bus.Handle, Pattern = "*" }).Subscription;
        using var source = new CancellationTokenSource();
        var poll = client.EventsPollAsync(new EventsPollRequest { Subscription = subscription, WaitMs = 10_000 }, null, source.Token);
        await Task.Delay(100);
        source.Cancel();
        var error = await Check.ThrowsAsync<CancelledException>(() => poll, "cancelled task");
        Check.Equal("stream_cancelled", error.Code, "Rust's code");
        // Negative: a token nobody cancels leaves the poll to its own wait.
        using var idle = new CancellationTokenSource();
        var answer = await client.EventsPollAsync(new EventsPollRequest { Subscription = subscription, WaitMs = 50 }, null, idle.Token);
        Check.That(answer is not null, "an uncancelled poll answers");
    }

    [Test]
    public static void EndingAStreamReleasesItsToken()
    {
        using var client = IshClient.Open(new ClientOptions());
        GC.Collect();
        GC.WaitForPendingFinalizers();
        var before = Library.CancellationTokenLiveCount();
        var stream = client.AgentStream(new AgentRunRequest { UserPrompt = "x" }, new AgentHandlers { Model = ModelHandler.Blocking((_, _, _) => new ModelResponse { Content = "done" }) });
        foreach (var _ in stream) { }
        for (var i = 0; i < 300 && Library.CancellationTokenLiveCount() > before; i++) Thread.Sleep(10);
        Check.Equal(before, Library.CancellationTokenLiveCount(), "the end of the stream released it");
        stream.Close();
    }

    [Test]
    public static void AResultWithoutDrainingReleasesTheToken()
    {
        using var client = IshClient.Open(new ClientOptions());
        GC.Collect();
        GC.WaitForPendingFinalizers();
        var before = Library.CancellationTokenLiveCount();
        var stream = client.AgentStream(new AgentRunRequest { UserPrompt = "x" }, new AgentHandlers { Model = ModelHandler.Blocking((_, _, _) => new ModelResponse { Content = "done" }) });
        stream.Result();
        Check.That(Library.CancellationTokenLiveCount() <= before, "the result ended the stream and released its token");
        stream.Close();
    }

    [Test]
    public static void ACloseThatRustRefusesStillReleasesLocallyAndSurfacesRustsError()
    {
        var client = IshClient.Open(new ClientOptions());
        GC.Collect();
        GC.WaitForPendingFinalizers();
        var before = Library.CancellationTokenLiveCount();
        var stream = client.AgentStream(new AgentRunRequest { UserPrompt = "x" }, new AgentHandlers { Model = ModelHandler.Blocking((_, _, _) => new ModelResponse { Content = "done" }) });
        client.Close();
        var error = Check.Throws<IshException>(stream.Close, "close after the client closed");
        Check.Equal("client_closed", error.Code, "Rust's error is surfaced");
        stream.Close();
        for (var i = 0; i < 300 && Library.CancellationTokenLiveCount() > before; i++) Thread.Sleep(10);
        Check.That(Library.CancellationTokenLiveCount() <= before, "the stream's token was released");
    }

    [Test]
    public static async Task AnAsyncEnumeratorsTokenCancelsTheRustStream()
    {
        using var client = IshClient.Open(new ClientOptions());
        var started = new ManualResetEventSlim();
        var sawCancel = new ManualResetEventSlim();
        var handlers = new AgentHandlers
        {
            Tools = [new HostTool { Descriptor = Echo, Handler = ToolHandler.Blocking((_, _, cancel) =>
            {
                started.Set();
                for (var i = 0; i < 500 && !cancel.IsCancelled(); i++) Thread.Sleep(10);
                if (cancel.IsCancelled()) sawCancel.Set();
                return Json("\"x\"");
            }) }],
            Model = ToolThenDone(),
        };
        await using var stream = await client.AgentStreamAsync(new AgentRunRequest { UserPrompt = "x" }, handlers);
        using var source = new CancellationTokenSource();
        var enumerator = ((IAsyncEnumerable<StreamEvent>)stream).GetAsyncEnumerator(source.Token);
        var pull = enumerator.MoveNextAsync().AsTask();
        Check.That(started.Wait(TimeSpan.FromSeconds(10)), "the host tool started");
        source.Cancel();
        try { await pull; } catch (IshException) { }
        Check.That(sawCancel.Wait(TimeSpan.FromSeconds(10)), "the running host tool saw Rust's cancel through the enumerator's token");
    }
}
