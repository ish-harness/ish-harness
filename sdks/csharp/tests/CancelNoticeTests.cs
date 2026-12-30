using System.Text.Json;
using Ish.Harness.Native;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>A `__ish_cancel` notice delivered right after the request it names reaches the handler: the request is registered on the notifying thread, not by its worker.</summary>
public static class CancelNoticeTests
{
    /// <summary>An id no request of Rust has: a request that is over is not started.</summary>
    private const ulong NeverIssued = 1UL << 62;

    /// <summary>The argument of the child process whose first cancel callback throws.</summary>
    public const string ChildArgument = "--cancel-callback-child";

    public static int Child()
    {
        using var registered = new ManualResetEventSlim();
        using var second = new ManualResetEventSlim();
        var work = new TaskCompletionSource<string>(TaskCreationOptions.RunContinuationsAsynchronously);
        Pending Work(string name, JsonElement arguments, Cancellation cancel, ulong id)
        {
            cancel.OnCancel(() => throw new InvalidOperationException("first callback"));
            cancel.OnCancel(second.Set);
            registered.Set();
            return new Pending(false, () => work.Task);
        }
        var session = new Session(new Dictionary<string, Route> { ["work"] = Work }, null);
        session.Receive(NeverIssued, "work", "{}");
        if (!registered.Wait(10_000)) return 1;
        session.Receive(0, "__ish_cancel", $"{{\"id\":{NeverIssued}}}");
        if (!second.Wait(10_000)) return 2;
        return 0;
    }

    /// <summary>The argument of the child process that has no library to load.</summary>
    public const string UnloadedArgument = "--unloaded-child";

    public static int Unloaded()
    {
        const string token = "tok-never-printed";
        var text = new Ish.Harness.Types.McpServerSpec { Name = "s", Env = [new() { Name = "n", Value = token }] }.ToString()!;
        if (text.Contains(token) || !text.Contains("<redacted>")) return 1;
        try { new Agent().Run("x"); }
        catch (Ish.Harness.Errors.IshException error) { return error.Code == "library_not_found" ? 0 : 2; }
        return 3;
    }

    [Test]
    public static void WithoutALibraryDebugTextIsThePlaceholderAndTheNextCallRaisesTheLoadError()
    {
        var self = Environment.ProcessPath!;
        var start = new System.Diagnostics.ProcessStartInfo(self) { RedirectStandardError = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(CancelNoticeTests).Assembly.Location);
        start.ArgumentList.Add(UnloadedArgument);
        start.Environment["ISH_NATIVE_LIBRARY"] = "/nonexistent/ish";
        using var child = System.Diagnostics.Process.Start(start)!;
        var errors = child.StandardError.ReadToEnd();
        child.WaitForExit();
        Check.That(child.ExitCode == 0 && errors.Length == 0, $"the child exited with {child.ExitCode}: {errors}");
    }

    [Test]
    public static void ACallbackThatThrowsOnACancelNoticeIsOneWarningAndTheOthersRun()
    {
        var self = Environment.ProcessPath!;
        var start = new System.Diagnostics.ProcessStartInfo(self) { RedirectStandardError = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(CancelNoticeTests).Assembly.Location);
        start.ArgumentList.Add(ChildArgument);
        using var child = System.Diagnostics.Process.Start(start)!;
        var errors = child.StandardError.ReadToEnd();
        child.WaitForExit();
        Check.That(child.ExitCode == 0, $"the child exited with {child.ExitCode}: {errors}");
        var warned = errors.Split('\n').Where(line => line.Contains("ish: warning: an error nobody was waiting for")).ToList();
        Check.That(warned.Count == 1 && warned[0].Contains("first callback"), errors);
    }

    /// <summary>A task that a blocking call refuses runs on: the notice still finds its Cancellation, once, until the task ends.</summary>
    [Test]
    public static void ATaskRefusedInABlockingCallKeepsItsCancellationUntilItEnds()
    {
        var told = 0;
        var work = new TaskCompletionSource<string>(TaskCreationOptions.RunContinuationsAsynchronously);
        using var refused = new ManualResetEventSlim();
        using var woke = new ManualResetEventSlim();
        Pending Work(string name, JsonElement arguments, Cancellation cancel, ulong id)
        {
            cancel.OnCancel(() =>
            {
                Interlocked.Increment(ref told);
                woke.Set();
            });
            return new Pending(false, () =>
            {
                refused.Set();
                return work.Task;
            });
        }
        var session = new Session(new Dictionary<string, Route> { ["work"] = Work }, null);
        session.Receive(NeverIssued, "work", "{}");
        Check.That(refused.Wait(10_000), "the function never ran");
        Thread.Sleep(200); // the worker has refused it by now
        session.Receive(0, "__ish_cancel", $"{{\"id\":{NeverIssued}}}");
        session.Receive(0, "__ish_cancel", $"{{\"id\":{NeverIssued}}}");
        Check.That(woke.Wait(10_000), "the running task was not told");
        work.SetResult("null");
        Thread.Sleep(100);
        Check.Equal(1, Volatile.Read(ref told), "told once");
        session.Release();
    }

    /// <summary>Rust can give a request up before its worker runs: its function is not started.</summary>
    [Test]
    public static void ARequestThatIsOverBeforeItsWorkerRunsStartsNoHandler()
    {
        new Agent(modelHandler: (_, _) => new ModelResponse { Content = "done" }).Run("x");
        Check.Equal(2, Library.CallbackOnLoop(1, 0), "request 1 is over");
        var started = 0;
        using var served = new ManualResetEventSlim();
        Pending Work(string name, JsonElement arguments, Cancellation cancel, ulong id)
        {
            Interlocked.Increment(ref started);
            return new Pending(false, () => Task.FromResult("null"));
        }
        Pending Last(string name, JsonElement arguments, Cancellation cancel, ulong id)
        {
            served.Set();
            return new Pending(false, () => Task.FromResult("null"));
        }
        var session = new Session(new Dictionary<string, Route> { ["work"] = Work, ["last"] = Last }, null);
        for (var i = 0; i < 20; i++) session.Receive(1, "work", "{}");
        session.Receive(NeverIssued, "last", "{}");
        Check.That(served.Wait(10_000), "no worker ran");
        Thread.Sleep(100);
        Check.Equal(0, Volatile.Read(ref started), "the function of a request that is over was started");
        session.Release();
    }

    [Test]
    public static void ACancelNoticeDeliveredRightAfterTheRequestReachesTheHandler()
    {
        var seen = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
        Pending Work(string name, JsonElement arguments, Cancellation cancel, ulong id)
        {
            seen.TrySetResult(cancel.Wait(5));
            return new Pending(false, () => Task.FromResult("null"));
        }
        var session = new Session(new Dictionary<string, Route> { ["work"] = Work }, null);
        session.Receive(NeverIssued, "work", "{}");
        session.Receive(0, "__ish_cancel", $"{{\"id\":{NeverIssued}}}");
        Check.That(seen.Task.Wait(TimeSpan.FromSeconds(10)) && seen.Task.Result, "the handler's Cancellation was not cancelled by a notice delivered right after its request");
        session.Release();
    }

    /// <summary>The call can end, and its token be released, while `Wait` reads it: `Wait` never answers "not cancelled" in between.
    /// The rounds race the release against the read: a round can miss the moment, so this test may pass on a `Wait` that reads twice, but it
    /// never fails on a right one.</summary>
    [Test]
    public static void AWaitDuringWhichTheCancelledCallEndsReportsTheCancel()
    {
        for (var round = 0; round < 20000; round++)
        {
            var call = new Cancellation();
            call.Cancel();
            var request = new Cancellation(call.Token);
            using var ready = new ManualResetEventSlim();
            var waiter = Task.Run(() =>
            {
                ready.Set();
                return request.Wait(10);
            });
            ready.Wait();
            Thread.SpinWait(round % 400);
            call.Release();
            Thread.SpinWait(200);
            request.Cancel();
            Check.That(waiter.Result, $"round {round}");
            request.Release();
        }
    }

    /// <summary>Rust's notifying thread is never held by a user callback: a slow on-cancel callback does not delay the next request reaching its handler.</summary>
    [Test]
    public static void ASlowOnCancelCallbackDoesNotDelayAnotherRequest()
    {
        using var registered = new ManualResetEventSlim();
        using var release = new ManualResetEventSlim();
        using var other = new ManualResetEventSlim();
        Pending Slow(string name, JsonElement arguments, Cancellation cancel, ulong id)
        {
            cancel.OnCancel(() => release.Wait(TimeSpan.FromSeconds(10)));
            registered.Set();
            return new Pending(false, () => new TaskCompletionSource<string>().Task);
        }
        Pending Quick(string name, JsonElement arguments, Cancellation cancel, ulong id)
        {
            other.Set();
            return new Pending(false, () => new TaskCompletionSource<string>().Task);
        }
        var session = new Session(new Dictionary<string, Route> { ["slow"] = Slow, ["quick"] = Quick }, null);
        try
        {
            session.Receive(NeverIssued, "slow", "{}");
            Check.That(registered.Wait(TimeSpan.FromSeconds(5)), "the slow handler never ran");
            var notifying = Task.Run(() =>
            {
                session.Receive(0, "__ish_cancel", $"{{\"id\":{NeverIssued}}}");
                session.Receive(NeverIssued + 1, "quick", "{}");
            });
            Check.That(other.Wait(TimeSpan.FromSeconds(2)), "the next request waited for a slow on-cancel callback on Rust's notifying thread");
        }
        finally
        {
            release.Set();
            session.Release();
        }
    }

    /// <summary>A slow close function does not hold Rust's notifying thread either.</summary>
    [Test]
    public static void ASlowCloseFunctionDoesNotHoldTheNotifyingThread()
    {
        using var release = new ManualResetEventSlim();
        using var closing = new ManualResetEventSlim();
        var finish = StorageCloseHandler.Blocking(_ =>
        {
            closing.Set();
            release.Wait(TimeSpan.FromSeconds(10));
        });
        var session = new Session(new Dictionary<string, Route> { ["__ish_storage_close"] = finish.AsRoute() }, null, "closed");
        try
        {
            var notified = Task.Run(() => session.Receive(NeverIssued, "__ish_storage_close", "{}"));
            Check.That(notified.Wait(TimeSpan.FromSeconds(2)), "the close request waited for a slow close function");
            Check.That(closing.Wait(TimeSpan.FromSeconds(5)), "the close function never ran");
        }
        finally
        {
            release.Set();
        }
    }
}
