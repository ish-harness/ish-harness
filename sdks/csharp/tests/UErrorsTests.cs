using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>The unified error, streaming and cancellation contract (u-errors), C1-C8: every failure text, code and
/// details come from Rust; the SDK only carries host failures to Rust as a report and maps Rust's code to a type.</summary>
public static class UErrorsTests
{
    private static int _modelCalls;

    // A scripted host model: call 1 calls the tool with {"value":"x"}, call 2 answers "done".
    private static AgentRunRequest Probe(string tool, Func<JsonElement, CancellationToken, ValueTask<object?>> execute)
    {
        var calls = 0;
        return new AgentRunRequest
        {
            UserPrompt = "go",
            Model = new ModelConfig { Name = "u-errors-test" },
            ModelCallbackAsync = (_, _) =>
            {
                Interlocked.Increment(ref _modelCalls);
                return ValueTask.FromResult<object?>(Interlocked.Increment(ref calls) == 1
                    ? new { tool_calls = new[] { new { id = "call_1", name = tool, arguments = new { value = "x" } } } }
                    : new { content = "done" });
            },
            Tools = [new AgentTool { Name = tool, Description = "probe", ExecuteAsync = execute, Parameters = Check.Json("""{"type":"object"}""") }],
        };
    }

    [Test]
    public static void HostFailureReportCarriesTypeMessageCodeAndDetails()
    {
        Check.Equal("""{"type":"InvalidOperationException","message":"boom"}""", IshException.Report(new InvalidOperationException("boom")), "plain report");
        var coded = IshException.Report(new ApprovalRequiredException("Approval required: x", new { reason = "x" }));
        Check.Equal("""{"type":"ApprovalRequiredException","message":"Approval required: x","code":"approval_required","details":{"reason":"x"}}""", coded, "coded report");
    }

    [Test]
    public static void HostToolApprovalPausesTheRunWithTheHostsCodeAndCause()
    {
        using var client = new IshClient();
        Exception? thrown = null;
        var error = Check.Throws<ApprovalRequiredException>(() => client.Run(Probe("ship",
            (_, _) => throw (thrown = new ApprovalRequiredException("Approval required: needs sign-off", new { reason = "needs sign-off" })))), "approval");
        Check.Equal(("approval_required", "Approval required: needs sign-off", "needs sign-off"), (error.Code, error.Message, error.Reason), "Rust's code and message");
        Check.That(ReferenceEquals(thrown, error.InnerException), "the host exception is the cause");
    }

    [Test]
    public static void ARaisedToolFailureIsTypedByCodeWithTheHostExceptionAsCause()
    {
        using var client = new IshClient();
        var thrown = new InvalidOperationException("tool failure");
        var error = Check.Throws<IshException>(() => client.Run(Probe("fail", (_, _) => throw thrown) with { ToolErrors = "raise" }), "raise mode");
        Check.That(error is HostCallbackFailedException, $"typed by Rust's code: {error.GetType().Name} {error.Code}");
        Check.That(ReferenceEquals(thrown, error.InnerException), "cause is the host exception");
        Check.That(!string.IsNullOrEmpty(error.Message), "the message is Rust's, never empty");
    }

    [Test]
    public static async Task StreamAsyncIsALazyRustPullStreamAndStopsEarly()
    {
        using var client = new IshClient();
        var before = Volatile.Read(ref _modelCalls);
        var stream = client.StreamAsync(Probe("lookup", (_, _) => ValueTask.FromResult<object?>("found")));
        await Task.Delay(50);
        Check.Equal(before, Volatile.Read(ref _modelCalls), "nothing runs before the first pull");
        var types = new List<string?>();
        await foreach (var item in stream) types.Add(item.GetProperty("event_type").GetString());
        Check.Equal("tool_start,tool_end,token,done", string.Join(",", types), "the pull stream's events");
        var seen = 0;
        await foreach (var _ in client.StreamAsync(Probe("lookup", async (_, _) => { await Task.Delay(200); return "slow"; })))
        {
            seen++;
            break; // disposal closes the Rust stream, drains it and awaits the run, raising nothing
        }
        Check.Equal(1, seen, "early stop");
    }

    [Test]
    public static async Task CancellationIsOneCodeAndReachesTheHostCallback()
    {
        using var client = new IshClient();
        var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var sawCancel = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        using var source = new CancellationTokenSource();
        var run = client.RunAsync(Probe("wait", async (_, token) =>
        {
            started.TrySetResult();
            try { await Task.Delay(TimeSpan.FromSeconds(10), token); }
            catch (OperationCanceledException) { sawCancel.TrySetResult(); throw; }
            return "never";
        }), source.Token);
        await started.Task.WaitAsync(TimeSpan.FromSeconds(10));
        source.Cancel();
        var error = await Check.ThrowsAsync<CancelledException>(() => run, "cancelled mid-run");
        Check.Equal("stream_cancelled", error.Code, "one cancel code");
        await sawCancel.Task.WaitAsync(TimeSpan.FromSeconds(5));
        using var already = new CancellationTokenSource();
        already.Cancel();
        var refused = await Check.ThrowsAsync<CancelledException>(() => client.RunAsync(Probe("wait", (_, _) => ValueTask.FromResult<object?>(null)), already.Token), "pre-cancelled");
        Check.Equal("stream_cancelled", refused.Code, "a pre-cancelled token is Rust's cancel, not TaskCanceledException");
    }

    [Test]
    public static async Task EventsPollAsyncTokenInterruptsTheWait()
    {
        using var client = new IshClient();
        var bus = client.EventsCreate(new EventsCreateRequest()).Handle;
        try
        {
            var subscription = client.EventsSubscribe(new EventsSubscribeRequest { Handle = bus }).Subscription;
            using var source = new CancellationTokenSource(TimeSpan.FromMilliseconds(100));
            var watch = System.Diagnostics.Stopwatch.StartNew();
            var error = await Check.ThrowsAsync<CancelledException>(() => client.EventsPollAsync(new EventsPollRequest { Subscription = subscription, WaitMs = 10_000 }, source.Token), "poll");
            Check.Equal("stream_cancelled", error.Code, "the poll's cancel code");
            Check.That(watch.ElapsedMilliseconds < 5_000, $"the wait was interrupted ({watch.ElapsedMilliseconds} ms)");
        }
        finally { client.CloseHandle(bus); }
    }

    [Test]
    public static void NonFiniteNumbersReachRustWhichRejectsThem()
    {
        Check.Equal("""{"n":NaN}""", JsonSerializer.Serialize(new { n = double.NaN }, IshJson.Options), "NaN is sent as written");
        using var client = new IshClient();
        var bus = client.EventsCreate(new EventsCreateRequest()).Handle;
        try
        {
            var error = Check.Throws<InvalidArgumentException>(() => client.EventsPublish(new EventsPublishRequest
            {
                Handle = bus, Topic = "n", Payload = new Dictionary<string, object?> { ["n"] = double.PositiveInfinity },
            }), "Infinity");
            Check.Equal("payload contains a non-finite number (NaN or Infinity)", error.Message, "Rust's message");
        }
        finally { client.CloseHandle(bus); }
    }
}
