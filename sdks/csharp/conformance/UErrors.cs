using System.Text.Json;
using Ish.Harness;

namespace Ish.Conformance.Probes;

/// <summary>The C# runner's probes of the error, streaming and cancellation contract (u-errors): each returns the
/// `&lt;kind&gt;_results` value of its case kind, the same object sdks/conformance/rust/src/uerrors.rs reports. They go
/// through the public SDK surface with a scripted host model (call 1: one tool call with {"value":"x"}; call 2: "done").</summary>
internal static class UErrors
{
    /// <summary>The catalogue type of an SDK error object: the typed exception's name without "Exception", "IshError" for
    /// the base class, null for anything that is not an ISH error.</summary>
    public static string? ErrorType(Exception? error) => error switch
    {
        null => null,
        _ when error.GetType() == typeof(IshException) => "IshError",
        IshException typed => typed.GetType().Name[..^"Exception".Length],
        _ => null,
    };

    private sealed class Probe
    {
        private int _modelCalls;

        public Probe(string tool, Func<JsonElement, CancellationToken, ValueTask<object?>> execute)
        {
            Request = new AgentRunRequest
            {
                UserPrompt = "go",
                Model = new ModelConfig { Name = "u-errors-probe" },
                ModelCallbackAsync = (_, _) => ValueTask.FromResult<object?>(Interlocked.Increment(ref _modelCalls) == 1
                    ? new { tool_calls = new[] { new { id = "call_1", name = tool, arguments = new { value = "x" } } } }
                    : new { content = "done" }),
                Tools =
                [
                    new AgentTool
                    {
                        Name = tool, Description = "probe tool", ExecuteAsync = execute,
                        Parameters = JsonDocument.Parse("""{"type":"object","properties":{"value":{"type":"string"}}}""").RootElement.Clone(),
                    },
                ],
            };
        }

        public AgentRunRequest Request { get; }

        public int ModelCalls => Volatile.Read(ref _modelCalls);
    }

    /// <summary>host_tool_approval: a host tool throws the SDK's ApprovalRequired error with details {reason}.</summary>
    public static object HostToolApproval(IshClient client)
    {
        Exception? thrown = null;
        var probe = new Probe("ship", (_, _) => throw (thrown = new ApprovalRequiredException("Approval required: needs sign-off", new { reason = "needs sign-off" })));
        try
        {
            client.Run(probe.Request);
            return new { error_type = (string?)null, code = (string?)null, message = (string?)null, cause_is_original = false };
        }
        catch (IshException error)
        {
            return new { error_type = ErrorType(error), code = error.Code, message = error.Message, cause_is_original = thrown is not null && ReferenceEquals(error.InnerException, thrown) };
        }
    }

    /// <summary>stream_pull: the stream starts at the first pull; an early stop closes it and nothing is raised.</summary>
    public static async Task<object> StreamPull(IshClient client)
    {
        var probe = new Probe("lookup", (_, _) => ValueTask.FromResult<object?>("found"));
        var eventTypes = new List<string?>();
        await using (var events = client.StreamAsync(probe.Request).GetAsyncEnumerator())
        {
            await Task.Delay(100);
            var before = probe.ModelCalls;
            while (await events.MoveNextAsync()) eventTypes.Add(events.Current.GetProperty("event_type").GetString());
            var slow = new Probe("lookup", async (_, token) =>
            {
                await Task.Delay(200, CancellationToken.None);
                return "slow";
            });
            var seen = 0;
            string? error = null;
            var stopped = false;
            try
            {
                await foreach (var _ in client.StreamAsync(slow.Request))
                {
                    seen++;
                    break;
                }
                stopped = true; // the enumerator's disposal closed the stream, drained it and awaited the run
            }
            catch (Exception failure) { error = failure.Message; }
            return new
            {
                model_calls_before_first_pull = before,
                event_types = eventTypes,
                early_stop = new { events_seen = seen, error, run_stopped = stopped },
            };
        }
    }

    /// <summary>cancel_code: a host tool waits on its own token; the caller cancels mid-run; then a token cancelled before the call.</summary>
    public static async Task<object> CancelCode(IshClient client)
    {
        var sawCancel = 0;
        var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var probe = new Probe("wait_for_cancel", async (_, token) =>
        {
            started.TrySetResult();
            try { await Task.Delay(TimeSpan.FromSeconds(10), token); }
            catch (OperationCanceledException)
            {
                Interlocked.Exchange(ref sawCancel, 1);
                throw;
            }
            return "never cancelled";
        });
        using var cancellation = new CancellationTokenSource();
        var run = client.RunAsync(probe.Request, cancellation.Token);
        await started.Task.WaitAsync(TimeSpan.FromSeconds(10));
        cancellation.Cancel();
        IshException? cancelled = null;
        try { await run; }
        catch (IshException error) { cancelled = error; }
        for (var i = 0; i < 200 && Volatile.Read(ref sawCancel) == 0; i++) await Task.Delay(10);
        using var already = new CancellationTokenSource();
        already.Cancel();
        string? precancelled = null;
        try { client.Run(new AgentRunRequest { UserPrompt = "go", Model = new ModelConfig { Name = "u-errors-probe" } }, already.Token); }
        catch (IshException error) { precancelled = error.Code; }
        return new { code = cancelled?.Code, error_type = ErrorType(cancelled), tool_saw_cancel = Volatile.Read(ref sawCancel) == 1, precancelled_code = precancelled };
    }

    /// <summary>workflow_pending_raise: a sequence step needing approval, by default and with raise_on_pending_approval.</summary>
    public static object WorkflowPendingRaise(IshClient client)
    {
        var handle = client.Invoke("persistence.create", new { mode = "Memory" }).GetProperty("handle").GetString()!;
        try
        {
            JsonElement Run(string workflowId, bool raise) => client.WorkflowSequenceRunHandlers(new Dictionary<string, object?>
            {
                ["handle"] = handle, ["workflow_id"] = workflowId, ["initial_state"] = new { n = 0 },
                ["steps"] = new[] { new { name = "gate", handler_id = "gate", durable = true, requires_approval = true } },
                ["raise_on_pending_approval"] = raise,
            }, null, (_, state, _) => ValueTask.FromResult<object?>(state));
            var pending = Run("u_errors_pending_default", false);
            try
            {
                Run("u_errors_pending_raise", true);
                return new { default_status = pending.GetProperty("status").GetString(), raise = (object?)null };
            }
            catch (IshException error)
            {
                return new
                {
                    default_status = pending.GetProperty("status").GetString(),
                    raise = new { code = error.Code, error_type = ErrorType(error), message = error.Message },
                };
            }
        }
        finally { client.CloseHandle(handle); }
    }

    /// <summary>event_bus_wait: a poll waiting on an empty subscription, cancelled mid-wait through the CancellationToken.</summary>
    public static async Task<object> EventBusWait(IshClient client)
    {
        var bus = client.EventsCreate(new EventsCreateRequest()).Handle;
        try
        {
            var subscription = client.EventsSubscribe(new EventsSubscribeRequest { Handle = bus }).Subscription;
            using var cancellation = new CancellationTokenSource(TimeSpan.FromMilliseconds(100));
            try
            {
                await client.EventsPollAsync(new EventsPollRequest { Subscription = subscription, WaitMs = 10_000 }, cancellation.Token);
                return new { code = (string?)null };
            }
            catch (IshException error) { return new { code = error.Code }; }
        }
        finally { client.CloseHandle(bus); }
    }

    /// <summary>json_numbers: an integer beyond 2^53 through an untyped payload, and a payload holding a NaN double.</summary>
    public static object JsonNumbers(IshClient client)
    {
        var bus = client.EventsCreate(new EventsCreateRequest()).Handle;
        try
        {
            var subscription = client.EventsSubscribe(new EventsSubscribeRequest { Handle = bus }).Subscription;
            client.EventsPublish(new EventsPublishRequest { Handle = bus, Topic = "n", Payload = JsonDocument.Parse("""{"n": 9007199254740993}""").RootElement.Clone() });
            var message = client.EventsPoll(new EventsPollRequest { Subscription = subscription }).Messages.FirstOrDefault() ?? "";
            object nan;
            try
            {
                client.EventsPublish(new EventsPublishRequest { Handle = bus, Topic = "n", Payload = new Dictionary<string, object?> { ["n"] = double.NaN } });
                nan = new { code = (string?)null, message = (string?)null };
            }
            catch (IshException error) { nan = new { code = error.Code, message = error.Message }; }
            return new { big_integer_exact = message.Contains("9007199254740993", StringComparison.Ordinal), nan };
        }
        finally { client.CloseHandle(bus); }
    }
}
