using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>0.1.2 behaviours the generated SDK restores: host exceptions as InnerException, the A2A request result shape,
/// a null snapshot for a missing id, fleet subagents added while running, event polling on the bus handle and the
/// library loader's fallback.</summary>
public static class RestoredBehaviourTests
{
    private sealed class StepFailed(string message) : Exception(message);

    [Test]
    public static void WorkflowStepExceptionIsTheInnerException()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var request = new WorkflowCallbackStepRunRequest { Handle = store.Handle, WorkflowId = "inner", StepName = "s", StepKey = "s-1", Input = new { v = 1 } };
        var error = Check.Throws<IshException>(() => client.WorkflowCallbackStepRunHandler(request, (Func<JsonElement, object?>)(_ => throw new StepFailed("card declined"))), "failing step");
        Check.That(error.InnerException is StepFailed { Message: "card declined" }, $"inner exception: {error.InnerException?.GetType().Name ?? "none"} ({error.Message})");

        var asyncError = Check.Throws<IshException>(() => client.WorkflowCallbackStepRunHandler(request with { StepKey = "s-2" },
            async (_, _) => { await Task.Yield(); throw new StepFailed("async declined"); }), "failing async step");
        Check.That(asyncError.InnerException is StepFailed { Message: "async declined" }, $"async inner exception: {asyncError.InnerException?.GetType().Name ?? "none"}");

        var graphThrown = new StepFailed("graph step failed");
        var graph = new WorkflowGraphBuilder().Entry("a").AddStep("a", "a").AddEdge("a", "END").Build();
        var graphError = Check.Throws<IshException>(() => client.WorkflowGraphRunHandlers(new WorkflowGraphRunRequest
        {
            Handle = store.Handle, WorkflowId = "inner-graph", Graph = graph, InitialState = new Dictionary<string, object?>(),
        }, new Dictionary<string, StepHandler> { ["a"] = (_, _) => throw graphThrown }), "failing graph step");
        Check.That(ReferenceEquals(graphError.InnerException, graphThrown), $"graph inner exception: {graphError.InnerException?.GetType().Name ?? "none"} ({graphError.ResponseJson})");
    }

    [Test]
    public static void A2AEndpointExceptionIsTheInnerExceptionAndRequestAsyncReturnsRustsAnswer()
    {
        using var client = new IshClient();
        using var router = new A2ARouter(client);
        router.RegisterEndpoint("worker", (message, _) => new Dictionary<string, object?> { ["got"] = message.GetProperty("action").GetString() });
        var endpointThrown = new StepFailed("endpoint failed");
        router.RegisterEndpoint("broken", (_, _) => throw endpointThrown);

        var sent = router.RequestAsync("client", "worker", "delegate", new { x = 1 }).GetAwaiter().GetResult();
        Check.Equal("{\"got\":\"delegate\"}", JsonSerializer.Serialize(sent.Result), "RequestAsync returns Rust's {status, result}");
        Check.Equal(A2aMessageSendResponseStatus.Dispatched, sent.Status, "a delivered request is dispatched");
        var missing = router.RequestAsync("client", "nobody", "delegate", null).GetAwaiter().GetResult();
        Check.Equal(A2aMessageSendResponseStatus.UnknownRecipient, missing.Status, "an undelivered request returns Rust's route answer");

        var error = Check.Throws<IshException>(() => router.Request("client", "broken", "delegate", null), "failing endpoint");
        Check.That(ReferenceEquals(error.InnerException, endpointThrown), $"inner exception: {error.InnerException?.GetType().Name ?? "none"} ({error.ResponseJson})");
    }

    [Test]
    public static void GetSnapshotOfAMissingIdHasNullMembers()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        Check.That(store.GetSnapshot(new PersistenceSnapshotGetRequest { SnapshotId = "missing" }).Revision is null, "a missing snapshot is Rust's all-null record");
        store.SaveSnapshot(new PersistenceSnapshotSaveRequest { SnapshotId = "present", Payload = new { x = 1 } });
        var found = store.GetSnapshot(new PersistenceSnapshotGetRequest { SnapshotId = "present" });
        Check.Equal(1L, found.Revision, "saved snapshot revision");
    }

    [Test]
    public static void FleetRegistersASubagentWhileRunning()
    {
        using var client = new IshClient();
        using var fleet = new AsyncDelegationFleet(client, new Dictionary<string, Func<CancellationToken, string, ValueTask<string>>>
        {
            ["first"] = (_, text) => ValueTask.FromResult("first:" + text),
        });
        Check.Throws<IshException>(() => fleet.Launch("late", "x"), "an unknown subagent is refused by Rust");
        fleet.RegisterSubagent("late", (_, text) => ValueTask.FromResult("late:" + text));
        var job = fleet.Launch("late", "hello").Job;
        Check.That(fleet.Drain(10).Idle, "fleet idle");
        Check.Equal("late:hello", fleet.Get(job.JobId)?.Result, "the added subagent ran");

        // Replacing a handler keeps the name registered and routes new jobs to the new handler.
        fleet.RegisterSubagent("late", (_, text) => ValueTask.FromResult("replaced:" + text));
        var again = fleet.Launch("late", "x").Job;
        Check.That(fleet.Drain(10).Idle, "fleet idle after replace");
        Check.Equal("replaced:x", fleet.Get(again.JobId)?.Result, "the replaced handler ran");
        Check.Throws<IshException>(() => fleet.RegisterSubagent(" ", (_, _) => ValueTask.FromResult("")), "Rust validates the name");
        Check.Throws<IshException>(() => fleet.Launch(" ", "x"), "a refused name is not registered");
    }

    [Test]
    public static void EventsHandlePollsAndUnsubscribes()
    {
        using var client = new IshClient();
        using var bus = client.EventsCreateHandle(new EventsCreateRequest());
        var subscription = bus.Subscribe(new EventsSubscribeRequest()).Subscription;
        bus.Publish(new EventsPublishRequest { Topic = "a/b", Payload = new { x = 1 }, Source = "src" });
        var polled = JsonSerializer.SerializeToElement(bus.Poll(new EventsPollRequest { Subscription = subscription, Limit = 10, WaitMs = 2000 }), IshJson.Options);
        Check.Equal("{\"x\":1}", polled.GetProperty("messages")[0].GetString(), "polled message");
        Check.That(bus.Unsubscribe(new EventsUnsubscribeRequest { Subscription = subscription }).Unsubscribed, "unsubscribed");
        Check.That(!bus.Unsubscribe(new EventsUnsubscribeRequest { Subscription = subscription }).Unsubscribed, "a second unsubscribe reports false");
    }

    // Library lookup, the same in every ISH SDK: an explicit path as given, then ISH_NATIVE_LIBRARY (an existing file).
    [Test]
    public static void LibraryLookupNeedsAnExistingEnvironmentFile()
    {
        var saved = Environment.GetEnvironmentVariable(Native.NativeLoader.Env);
        var missing = Path.Combine(Path.GetTempPath(), "ish-missing", Native.NativeLoader.FileName);
        try
        {
            Check.That(Native.NativeLoader.Locate(" /explicit/lib ") == "/explicit/lib", "an explicit path wins as given");
            Environment.SetEnvironmentVariable(Native.NativeLoader.Env, missing);
            var error = Check.Throws<DllNotFoundException>(() => Native.NativeLoader.Locate(null), "a missing environment file");
            Check.That(error.Message == $"ISH_NATIVE_LIBRARY={missing} is not a file", error.Message);
        }
        finally
        {
            Environment.SetEnvironmentVariable(Native.NativeLoader.Env, saved);
        }
    }

    // One library per process: a client naming another file than the loaded library fails; one naming none uses it.
    [Test]
    public static void OneLibraryIsLoadedPerProcess()
    {
        if (Environment.GetEnvironmentVariable("ISH_NATIVE_LIBRARY") is null) return;
        using var loaded = new IshClient();
        using var again = new IshClient(Environment.GetEnvironmentVariable("ISH_NATIVE_LIBRARY"));
        Check.That(again.AbiVersion == loaded.AbiVersion, "the same library");
        Check.Throws<InvalidOperationException>(() => new IshClient(Path.Combine(Path.GetTempPath(), "ish-missing", "libish_missing.dylib")), "another library");
    }
}
