using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>A `__ish_cancel` notice delivered right after the request it names reaches the handler: the request is registered on the notifying thread, not by its worker.</summary>
public static class CancelNoticeTests
{
    [Test]
    public static void ACancelNoticeDeliveredRightAfterTheRequestReachesTheHandler()
    {
        var seen = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        Pending Work(string name, JsonElement arguments, Cancellation cancel, ulong id)
        {
            seen.TrySetResult(cancel.Wait(5));
            return new Pending(false, () => Task.FromResult("null"));
        }
        var session = new Session(new Dictionary<string, Route> { ["work"] = Work }, null, true);
        session.Receive(7, "work", "{}");
        session.Receive(0, "__ish_cancel", "{\"id\":7}");
        Check.That(seen.Task.Wait(TimeSpan.FromSeconds(10)) && seen.Task.Result, "the handler's Cancellation was not cancelled by a notice delivered right after its request");
        session.Release();
    }
}
