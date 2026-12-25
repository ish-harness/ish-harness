using System.Diagnostics;
using System.Reflection;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text.Json;
using Ish.Harness.Errors;
using Ish.Harness.Native;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>
/// The glue a language cannot leave to Rust: the first use of the native library from several threads, leaving a stream's loop early, a handler's
/// cancellation and the finalizer of a collected fleet. The model is a host model handler (no provider, no key).
/// </summary>
public static class GlueTests
{
    private static Agent AgentAnswering(params string[] chunks) => new(modelHandler: (_, sink) =>
    {
        foreach (var chunk in chunks) sink.Send(chunk);
        return new ModelResponse { Content = "done" };
    });

    private static void CollectEverything()
    {
        for (var i = 0; i < 5; i++)
        {
            GC.Collect(GC.MaxGeneration, GCCollectionMode.Forced, true);
            GC.WaitForPendingFinalizers();
            Thread.Sleep(20);
        }
    }

    private const string FirstUseChild = "ISH_TEST_FIRST_USE_CHILD";

    /// <summary>
    /// The process's first calls, made from many threads at once, wait until the library is bound and its ABI checked; none calls an entry point
    /// that is not bound yet. Run in a child process (this one already loaded the library): a call through an unbound entry point ends it.
    /// </summary>
    [Test]
    public static void FirstCallsFromManyThreadsWaitForTheLibraryToBeBound()
    {
        var self = Environment.ProcessPath!;
        var start = new ProcessStartInfo(self) { RedirectStandardOutput = true, RedirectStandardError = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(GlueTests).Assembly.Location);
        start.ArgumentList.Add(nameof(RaceTheFirstUseOfTheLibrary));
        start.Environment[FirstUseChild] = "1";
        using var child = Process.Start(start)!;
        var output = child.StandardOutput.ReadToEndAsync();
        var errors = child.StandardError.ReadToEndAsync();
        Check.That(child.WaitForExit(120_000), "the child process did not finish");
        Check.That(child.ExitCode == 0 && output.Result.Contains("1/1 tests passed", StringComparison.Ordinal),
            $"the first-use race ended the child process (exit {child.ExitCode}): {output.Result} {errors.Result}");
    }

    /// <summary>The child's part: the library is reset to unloaded many times, and each time many threads make their first call together.</summary>
    [Test]
    public static void RaceTheFirstUseOfTheLibrary()
    {
        if (Environment.GetEnvironmentVariable(FirstUseChild) != "1") return;
        var statics = typeof(Library).GetFields(BindingFlags.Static | BindingFlags.NonPublic).Where(field => !field.IsInitOnly && !field.IsLiteral).ToList();
        for (var round = 0; round < 200; round++)
        {
            foreach (var field in statics)
            {
                if (field.FieldType.IsFunctionPointer || field.FieldType == typeof(nint)) field.SetValue(null, (nint)0);
                else if (field.FieldType == typeof(int)) field.SetValue(null, 0);
            }
            using var barrier = new Barrier(16);
            var threads = Enumerable.Range(0, 16).Select(_ => new Thread(() =>
            {
                barrier.SignalAndWait();
                Library.CancellationTokenRelease(Library.CancellationTokenCreate());
            })).ToList();
            threads.ForEach(thread => thread.Start());
            threads.ForEach(thread => thread.Join());
        }
    }

    [Test]
    public static void LeavingTheLoopOverAStreamEarlyClosesIt()
    {
        var stream = AgentAnswering("a", "b", "c", "d").Stream("x");
        foreach (var _ in stream) break;
        var error = Check.Throws<IshException>(() => stream.Next(), "a pull after the loop was left early");
        Check.Equal("stream_closed", error.Code, "code");
    }

    [Test]
    public static async Task LeavingTheAsyncLoopOverAStreamEarlyClosesIt()
    {
        var stream = AgentAnswering("a", "b", "c", "d").Stream("x");
        await foreach (var _ in stream) break;
        var error = Check.Throws<IshException>(() => stream.Next(), "a pull after the loop was left early");
        Check.Equal("stream_closed", error.Code, "code");
    }

    [Test]
    public static void AStreamReadToItsEndKeepsItsResult()
    {
        using var stream = AgentAnswering("a", "b").Stream("x");
        foreach (var _ in stream)
        {
        }
        Check.Equal("done", stream.Result().Content, "the result after the loop ended");
    }

    private static Tool Echo(Func<System.Text.Json.Nodes.JsonObject, Cancellation, object> run) => new("echo", "Echo", "text: string", run);

    private static T Host<T>(string json) => JsonSerializer.Deserialize<T>(json)!;

    /// <summary>The Cancellation a handler receives reads its call's token too: once the call is cancelled, `Wait` returns at once and `OnCancel` runs at once, before (or without) the request's own cancel notice.</summary>
    [Test]
    public static void AHandlersWaitAndOnCancelSeeACallThatIsAlreadyCancelled()
    {
        var call = new Cancellation();
        call.Cancel();
        var request = new Cancellation(call.Token);
        var began = Stopwatch.StartNew();
        Check.That(request.Wait(10), "Wait answered not cancelled although the call was cancelled");
        Check.That(began.Elapsed < TimeSpan.FromSeconds(5), "Wait slept although the call was cancelled");
        var ran = false;
        request.OnCancel(() => ran = true);
        Check.That(ran, "OnCancel did not run although the call was cancelled");
    }

    /// <summary>An agent whose first turn calls `echo`; the tool signals `started`, then waits on its own request's cancellation.</summary>
    private static Agent WaitingInATool(TaskCompletionSource started)
    {
        var turns = 0;
        return new Agent(
            tools: [Echo((_, handlerCancel) =>
            {
                started.TrySetResult();
                handlerCancel.Wait(30);
                return "stopped";
            })],
            modelHandler: (_, _) => Interlocked.Increment(ref turns) == 1
                ? new ModelResponse { ToolCalls = [Host<ToolCall>("""{"id":"call_1","name":"echo","arguments":{"text":"hi"}}""")] }
                : new ModelResponse { Content = "done" });
    }

    /// <summary>Cancelling one call's task cancels that call only: the Cancellation the caller shares with other calls stays uncancelled and a later call under it runs to its end.</summary>
    [Test]
    public static async Task CancellingACallsTaskLeavesTheCallersSharedCancellationAlone()
    {
        var shared = new Cancellation();
        var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        using var task = new CancellationTokenSource();
        var run = WaitingInATool(started).RunAsync("x", cancellation: shared, cancellationToken: task.Token);
        Check.That(started.Task.Wait(TimeSpan.FromSeconds(20)), "the tool never started");
        task.Cancel();
        var cancelled = await run.ConfigureAwait(false);
        Check.Equal("cancelled", cancelled.StopReason.ToString(), "the stop reason of the run whose task was cancelled");
        Check.That(!shared.IsCancelled(), "cancelling one call's task cancelled the Cancellation other calls share");
        Check.Equal("done", AgentAnswering().Run("x", cancellation: shared).Content, "a later call under the shared Cancellation");
    }

    /// <summary>Closing one call's stream cancels that call only: the Cancellation the caller shares with other calls stays uncancelled and a later call under it runs to its end.</summary>
    [Test]
    public static void ClosingACallsStreamLeavesTheCallersSharedCancellationAlone()
    {
        var shared = new Cancellation();
        var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var stream = WaitingInATool(started).Stream("x", cancellation: shared);
        var pulling = Task.Run(() => stream.Next());
        Check.That(started.Task.Wait(TimeSpan.FromSeconds(20)), "the tool never started");
        stream.Close();
        Check.That(!shared.IsCancelled(), "closing one call's stream cancelled the Cancellation other calls share");
        Check.Equal("done", AgentAnswering().Run("x", cancellation: shared).Content, "a later call under the shared Cancellation");
        try
        {
            pulling.Wait(TimeSpan.FromSeconds(20));
        }
        catch (AggregateException)
        {
        }
    }

    /// <summary>Cancelling one job of a fleet cancels that job's request only (Rust's __ish_cancel notice for its id; no call's token is cancelled):
    /// the handler blocked in Cancellation.Wait wakes, keeps running and still answers, and Rust waits for that answer; the handler of the other
    /// job running beside it is not cancelled.</summary>
    [Test]
    public static void CancellingOneFleetJobWakesOnlyItsOwnHandlerWhichKeepsRunningAndAnswers()
    {
        var started = new Dictionary<string, ManualResetEventSlim> { ["a"] = new(), ["b"] = new() };
        var woke = new System.Collections.Concurrent.ConcurrentDictionary<string, bool>();
        var finished = new System.Collections.Concurrent.ConcurrentDictionary<string, bool>();
        var worker = new Subagent("worker", "Waits on its cancellation.", (arguments, cancellation) =>
        {
            var prompt = arguments["prompt"]!.GetValue<string>();
            started[prompt].Set();
            woke[prompt] = cancellation.Wait(prompt == "a" ? 10 : 3);
            Thread.Sleep(50); // still running after the notice
            finished[prompt] = true;
            return "stopped " + prompt;
        });
        using var fleet = new Fleet([worker]);
        var a = fleet.Launch("worker", "a").Job!.JobId;
        var b = fleet.Launch("worker", "b").Job!.JobId;
        Check.That(started["a"].Wait(TimeSpan.FromSeconds(20)) && started["b"].Wait(TimeSpan.FromSeconds(20)), "the jobs never started");
        fleet.Cancel(a);
        fleet.Drain();
        Check.That(woke.GetValueOrDefault("a") && !woke.GetValueOrDefault("b", true), $"cancelling job a woke the handlers {string.Join(", ", woke)}");
        Check.That(finished.ContainsKey("a") && finished.ContainsKey("b"), "Rust did not wait for the cancelled handler's answer");
        Check.Equal("cancelled", fleet.Get(a)!.Status, "the cancelled job's status");
        var job = fleet.Get(b)!;
        Check.Equal("completed", job.Status, "the other job's status");
        Check.Equal("stopped b", job.Result, "the other job's result");
    }

    /// <summary>A fleet records a job handler's failure as the job's error and no error envelope ever names it: Rust says so in its answer to the
    /// failure report, and the error object is dropped then, not kept for the life of the fleet.</summary>
    [Test]
    public static void AFailedHandlersErrorIsDroppedOnceRustSaysNoErrorWillNameIt()
    {
        var raised = new System.Collections.Concurrent.ConcurrentBag<WeakReference>();
        using var fleet = FleetOfFailingJobs(raised, out var jobs);
        Check.Equal("failed, failed, failed", string.Join(", ", jobs.Select(job => fleet.Get(job)!.Status)), "the jobs' statuses");
        Check.That(fleet.Get(jobs[0])!.Error!.Contains("boom 0"), "the job's error is the handler's message");
        Check.Equal(3, raised.Count, "failed handlers");
        var deadline = Stopwatch.StartNew();
        while (raised.Any(error => error.IsAlive) && deadline.Elapsed < TimeSpan.FromSeconds(5))
        {
            GC.Collect(GC.MaxGeneration, GCCollectionMode.Forced, true);
            GC.WaitForPendingFinalizers();
            Thread.Sleep(20);
        }
        Check.Equal(0, raised.Count(error => error.IsAlive), "errors the fleet keeps of its handlers");
    }

    /// <summary>A fleet whose three jobs failed, drained (its own frame, so no local of the test keeps an error alive).</summary>
    [MethodImpl(MethodImplOptions.NoInlining)]
    private static Fleet FleetOfFailingJobs(System.Collections.Concurrent.ConcurrentBag<WeakReference> raised, out List<string> jobs)
    {
        var worker = new Subagent("worker", "Fails.", (arguments, _) => throw Watched(raised, "boom " + arguments["prompt"]!.GetValue<string>()));
        var fleet = new Fleet([worker]);
        jobs = Enumerable.Range(0, 3).Select(number => fleet.Launch("worker", number.ToString()).Job!.JobId).ToList();
        fleet.Drain();
        return fleet;
    }

    [MethodImpl(MethodImplOptions.NoInlining)]
    private static InvalidOperationException Watched(System.Collections.Concurrent.ConcurrentBag<WeakReference> raised, string message)
    {
        var error = new InvalidOperationException(message);
        raised.Add(new WeakReference(error));
        return error;
    }

    /// <summary>An error whose message cannot be read.</summary>
    private sealed class UnreadableException : Exception
    {
        public override string Message => throw new InvalidOperationException("no text");
    }

    /// <summary>A handler's error whose Message throws is reported by its type: the request is answered and the run ends with that failure.</summary>
    [Test]
    public static void AFailureWhoseTextCannotBeReadStillAnswersItsRequest()
    {
        var agent = new Agent(modelHandler: (_, _) => throw new UnreadableException());
        var error = Check.Throws<IshException>(() => agent.Run("x"), "a run whose model handler failed");
        Check.Equal("model_failure", error.Code, "code");
        Check.That(error.Message.Contains("UnreadableException"), $"the failure names the error's type: {error.Message}");
    }

    /// <summary>Whether Rust still serves the fleet behind `handle` (asked by the handle id).</summary>
    private static bool FleetOpen(string handle)
    {
        try
        {
            Core.Call<object>("async_fleet.list", new Dictionary<string, object?> { ["handle"] = handle });
        }
        catch (IshException)
        {
            return false;
        }
        return true;
    }

    [MethodImpl(MethodImplOptions.NoInlining)]
    private static string LaunchOnTemporaryFleet(ManualResetEventSlim started, ManualResetEventSlim release, List<WeakReference> watched)
    {
        var worker = new Subagent("worker", "Blocks until released.", (_, _) =>
        {
            started.Set();
            release.Wait(TimeSpan.FromSeconds(60));
            return "done";
        });
        var fleet = new Fleet([worker]);
        fleet.Launch("worker", "p");
        watched.Add(new WeakReference(fleet));
        return fleet.Handle();
    }

    /// <summary>The finalizer of a collected fleet whose handler is still running returns at once (`handle.release` closes the fleet without waiting
    /// for its handlers): the process's one finalizer thread is never held by a handler.</summary>
    [Test]
    public static void TheFinalizerOfACollectedFleetDoesNotWaitForItsRunningHandler()
    {
        using var started = new ManualResetEventSlim();
        using var release = new ManualResetEventSlim();
        try
        {
            var watched = new List<WeakReference>();
            var handle = LaunchOnTemporaryFleet(started, release, watched);
            Check.That(started.Wait(TimeSpan.FromSeconds(20)), "the job never started");
            var finalized = Task.Run(CollectEverything);
            // Well under the 10 s a close waits for a cancelled handler (CANCELLED_CALL_GRACE): a close from the finalizer would still be waiting.
            Check.That(finalized.Wait(TimeSpan.FromSeconds(5)), "the finalizer thread was held by the collected fleet's running handler");
            Check.That(watched.All(reference => !reference.IsAlive), "the fleet was not collected: the test would prove nothing");
            Check.That(!FleetOpen(handle), "the collected fleet stayed open while its handler ran");
        }
        finally
        {
            release.Set();
        }
    }

    [Test]
    public static void AChunkSentAfterTheRunEndedIsRefused()
    {
        ModelChunks? kept = null;
        var agent = new Agent(modelHandler: (_, sink) =>
        {
            kept = sink;
            return new ModelResponse { Content = "done" };
        });
        using (var stream = agent.Stream("x"))
        {
            foreach (var _ in stream)
            {
            }
        }
        var error = Check.Throws<IshException>(() => kept!.Send("late"), "a chunk after the run ended");
        Check.Equal("chunk_refused", error.Code, "code");
    }

    private const string PullFaultChild = "ISH_TEST_PULL_FAULT_CHILD";

    /// <summary>
    /// An error from a pull in the loop, and in the async loop, closes the stream at once (not at collection), so the result is stream_closed; a stream
    /// left open would answer stream_not_finished. Rust fails every pull in a child process (ISH_ABI_FAULT_INJECT is read once per process).
    /// </summary>
    [Test]
    public static void AnErrorFromAPullInTheLoopClosesTheStream()
    {
        var self = Environment.ProcessPath!;
        var start = new ProcessStartInfo(self) { RedirectStandardOutput = true, RedirectStandardError = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(GlueTests).Assembly.Location);
        start.ArgumentList.Add(nameof(FailEveryPullInTheLoops));
        start.Environment[PullFaultChild] = "1";
        var hooked = Environment.GetEnvironmentVariable("ISH_TEST_HOOK_LIBRARY");
        Check.That(!string.IsNullOrEmpty(hooked), "ISH_TEST_HOOK_LIBRARY is not set: build the test library with `cargo build -p ish-core --features abi-mutation-hook --target-dir target/test-hooks` and set ISH_TEST_HOOK_LIBRARY to the absolute path of the library it wrote.");
        start.Environment["ISH_NATIVE_LIBRARY"] = hooked;
        start.Environment["ISH_ABI_FAULT_INJECT"] = "agent.stream.advance";
        using var child = Process.Start(start)!;
        var output = child.StandardOutput.ReadToEndAsync();
        var errors = child.StandardError.ReadToEndAsync();
        Check.That(child.WaitForExit(120_000), "the child process did not finish");
        Check.That(child.ExitCode == 0 && output.Result.Contains("1/1 tests passed", StringComparison.Ordinal),
            $"the loops on a failing pull (exit {child.ExitCode}): {output.Result} {errors.Result}");
    }

    /// <summary>The child's part: the loop and the async loop each fail on their first pull, and each stream's result is then stream_closed.</summary>
    [Test]
    public static async Task FailEveryPullInTheLoops()
    {
        if (Environment.GetEnvironmentVariable(PullFaultChild) != "1") return;
        var stream = new Agent(modelHandler: (_, _) => new ModelResponse { Content = "done" }).Stream("x");
        Check.Throws<IshException>(() =>
        {
            foreach (var _ in stream)
            {
            }
        }, "the failing loop");
        Check.Equal("stream_closed", Check.Throws<IshException>(() => stream.Result(), "the result after the failing loop").Code, "code");
        var later = new Agent(modelHandler: (_, _) => new ModelResponse { Content = "done" }).Stream("x");
        try
        {
            await foreach (var _ in later)
            {
            }
            throw new CheckFailed("the failing async loop did not raise");
        }
        catch (IshException)
        {
        }
        Check.Equal("stream_closed", Check.Throws<IshException>(() => later.Result(), "the result after the failing async loop").Code, "code");
    }

    private const string RequestsChild = "ISH_TEST_REQUESTS_CHILD";

    /// <summary>A member that is not set is not sent, whatever form "not set" has in C#: the first pull of a stream names no `after`, and an open enum
    /// that holds null is like a missing one. The requests are read from the core's trace, which a process opens once.</summary>
    [Test]
    public static void WhatIsNotSetIsNotSent()
    {
        var folder = Directory.CreateTempSubdirectory("ish-requests-");
        try
        {
            var trace = Path.Combine(folder.FullName, "abi.txt");
            InChild(nameof(SendWhatIsNotSet), RequestsChild, trace);
            var sent = File.ReadAllLines(trace);
            string[] Requests(string operation) => sent.Where(line => line.StartsWith(operation + "\t", StringComparison.Ordinal)).ToArray();
            var pulls = Requests("agent.stream.advance");
            Check.That(pulls.Length > 1 && !pulls[0].Contains("\"after\"", StringComparison.Ordinal), "the first pull names no event: " + pulls[0]);
            Check.That(pulls[1].Contains("\"after\":", StringComparison.Ordinal), "the second pull names the first event: " + pulls[1]);
            var start = Requests("session.start").Single();
            Check.That(!start.Contains("\"options\"", StringComparison.Ordinal), "a session mode that holds null: " + start);
            var mode = Requests("session.set_mode").Single();
            Check.That(!mode.Contains("\"mode\"", StringComparison.Ordinal), "a mode that holds null: " + mode);
        }
        finally
        {
            folder.Delete(true);
        }
    }

    /// <summary>The child's part.</summary>
    [Test]
    public static void SendWhatIsNotSet()
    {
        if (Environment.GetEnvironmentVariable(RequestsChild) != "1") return;
        var agent = new Agent(modelHandler: (_, _) => new ModelResponse { Content = "done" });
        using (var stream = agent.Stream("x"))
        {
            foreach (var _ in stream)
            {
            }
        }
        string? given = null;
        using var session = agent.StartSession(mode: given is not null ? new SessionMode(given) : null!);
        Check.Throws<IshException>(() => session.SetMode(new SessionMode(given!)), "no mode");
    }

    /// <summary>A caller's struct whose converter cannot be made fails the call with encode_failed, also as an optional argument, where the SDK first
    /// asks whether it is set.</summary>
    [Test]
    public static void AStructWithABrokenConverterIsEncodeFailed()
    {
        using var context = new Context();
        Check.Equal("encode_failed", Check.Throws<IshException>(() => context.Delete("k", snapshot: new Odd()), "an optional argument").Code, "code");
        Check.Equal("encode_failed", Check.Throws<IshException>(() => context.Set("k", new Odd()), "a required argument").Code, "code");
        using var agui = new AguiStream();
        Check.Equal("encode_failed", Check.Throws<IshException>(() => agui.Emit(AguiEventType.Token, data: new Odd()), "a member of an event").Code, "code");
    }

    /// <summary>The texts that once stood for numbers JSON has no form for are texts; such a number beside one is refused.</summary>
    [Test]
    public static void ATextIsSentAsItIsWhateverItLooksLike()
    {
        using var context = new Context();
        foreach (var text in new[] { "\0ish:NaN\0", "\0ish:+Inf\0", "\0ish:-Inf\0", "\0ish:invalid\0", "1e+9001", "\"1e+9002\" \\ 1e+9003" })
        {
            var want = new Dictionary<string, object> { [text] = new object[] { text } };
            context.Set(text, want);
            Check.Equal(System.Text.Json.JsonSerializer.Serialize(want), System.Text.Json.JsonSerializer.Serialize(context.Get(text)!.Value), "value");
            foreach (var number in new[] { double.NaN, double.PositiveInfinity, double.NegativeInfinity })
            {
                var error = Check.Throws<IshException>(() => context.Set(text, new Dictionary<string, object> { [text] = new object[] { text, number } }), "a number JSON has no form for");
                Check.Equal("invalid_argument", error.Code, "code");
            }
        }
    }

    [System.Text.Json.Serialization.JsonConverter(typeof(string))]
    private readonly struct Odd;

    /// <summary>An agent reports its host members in the order of the runtime's description, as every SDK does.</summary>
    [Test]
    public static void AnAgentReportsItsHostMembersInTheOrderOfEverySdk()
    {
        var agent = new Agent(
            subagents: [new Subagent("helper", "Helps.", (_, _) => "ok")],
            workflows: [new Tool("flow", "Flows.", "", (_, _) => "ok")],
            tools: [new Tool("tool", "Works.", "", (_, _) => "ok")]);
        Check.Equal("tools workflows subagents", string.Join(" ", agent.Hosts().Members.Select(member => member.Name)), "the host members");
    }

    /// <summary>Runs one test of this program in a child process whose core writes its trace to `trace`.</summary>
    private static void InChild(string test, string marker, string trace)
    {
        var self = Environment.ProcessPath!;
        var start = new ProcessStartInfo(self) { RedirectStandardOutput = true, RedirectStandardError = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(GlueTests).Assembly.Location);
        start.ArgumentList.Add(test);
        start.Environment[marker] = "1";
        start.Environment["ISH_ABI_TRACE_FILE"] = trace;
        using var child = Process.Start(start)!;
        var output = child.StandardOutput.ReadToEndAsync();
        var errors = child.StandardError.ReadToEndAsync();
        Check.That(child.WaitForExit(120_000), "the child process did not finish");
        Check.That(child.ExitCode == 0 && output.Result.Contains("1/1 tests passed", StringComparison.Ordinal),
            $"{test} (exit {child.ExitCode}): {output.Result} {errors.Result}");
    }

    private const string DrainChild = "ISH_TEST_DRAIN_CHILD";

    /// <summary>
    /// The jobs of a fleet go on when the call that waits for them is cancelled: that call fails with stream_cancelled and a later one waits for them
    /// again. The core says when it runs the drain: it writes each operation it starts to the file ISH_ABI_TRACE_FILE names, which it reads once
    /// per process, so the test runs in a child process.
    /// </summary>
    [Test]
    public static void ACancelledDrainLeavesTheJobsRunning()
    {
        var folder = Directory.CreateTempSubdirectory("ish-drain-");
        try
        {
            InChild(nameof(CancelADrainOnceTheCoreRunsIt), DrainChild, Path.Combine(folder.FullName, "abi.txt"));
        }
        finally
        {
            folder.Delete(true);
        }
    }

    /// <summary>Whether the core has started a fleet drain in this process.</summary>
    private static bool DrainStarted()
    {
        var trace = Environment.GetEnvironmentVariable("ISH_ABI_TRACE_FILE")!;
        if (!File.Exists(trace)) return false;
        using var reader = new StreamReader(new FileStream(trace, FileMode.Open, FileAccess.Read, FileShare.ReadWrite));
        return reader.ReadToEnd().Contains("async_fleet.drain\t", StringComparison.Ordinal);
    }

    /// <summary>The child's part.</summary>
    [Test]
    public static void CancelADrainOnceTheCoreRunsIt()
    {
        if (Environment.GetEnvironmentVariable(DrainChild) != "1") return;
        using var started = new ManualResetEventSlim();
        using var release = new ManualResetEventSlim();
        var worker = new Subagent("worker", "Blocks until released.", (_, _) =>
        {
            started.Set();
            release.Wait(TimeSpan.FromSeconds(60));
            return "done";
        });
        using var fleet = new Fleet([worker]);
        try
        {
            var job = fleet.Launch("worker", "x").Job!.JobId;
            Check.That(started.Wait(TimeSpan.FromSeconds(20)), "the job never started");
            var cancellation = new Cancellation();
            IshException? error = null;
            var draining = new Thread(() => error = Check.Throws<IshException>(() => fleet.Drain(cancellation: cancellation, timeoutSeconds: 60), "a cancelled drain"));
            draining.Start();
            Check.That(SpinWait.SpinUntil(DrainStarted, TimeSpan.FromSeconds(20)), "the drain never started");
            cancellation.Cancel();
            Check.That(draining.Join(TimeSpan.FromSeconds(20)), "the cancelled drain did not end");
            Check.Equal("stream_cancelled", error?.Code, "code");
            Check.Equal("running", fleet.Get(job)!.Status, "the job's status after the cancelled drain");
            release.Set();
            Check.That(fleet.Drain(timeoutSeconds: 30).Idle, "the fleet is not idle after its job ended");
            Check.Equal("completed", fleet.Get(job)!.Status, "the job's status");
        }
        finally
        {
            release.Set();
        }
    }

    /// <summary>A session that runs no turn: its mode changes are its events.</summary>
    private static AgentSession QuietSession() => new Agent(modelConfig: new Dictionary<string, object?> { ["provider"] = "openai_chat", ["name"] = "fixture", ["api_key"] = "fixture" }).StartSession();

    /// <summary>A pull whose task token fires fails with stream_cancelled and takes no event: the next pull has it.</summary>
    [Test]
    public static async Task APullWhoseTaskWasCancelledTakesNoEvent()
    {
        using var release = new ManualResetEventSlim();
        using var stream = await new Agent(modelHandler: (_, sink) =>
        {
            sink.Send("a");
            release.Wait(TimeSpan.FromSeconds(60));
            sink.Send("b");
            return new ModelResponse { Content = "done" };
        }).StreamAsync("x");
        while ((await stream.NextAsync())!.EventType != "token")
        {
        }
        using var wait = new CancellationTokenSource();
        var pull = stream.NextAsync(cancellationToken: wait.Token);
        wait.Cancel();
        Check.Equal("stream_cancelled", (await Check.ThrowsAsync<IshException>(() => pull, "a cancelled pull")).Code, "code");
        release.Set();
        Check.Equal("b", (await stream.NextAsync())!.Data?.ToString(), "the event of the next pull");
    }

    /// <summary>An event that cannot be decoded fails the pull that took it, once; the next pull goes on behind it.</summary>
    [Test]
    public static async Task AnEventThatCannotBeDecodedFailsItsPullOnly()
    {
        using var stream = AgentAnswering("a", "b", "c").Stream("x");
        while (stream.Next()!.Data?.ToString() != "a")
        {
        }
        var pulls = (Pulls)typeof(AgentStream).GetField("_pulls", BindingFlags.NonPublic | BindingFlags.Instance)!.GetValue(stream)!;
        Check.Throws<Exception>(() => pulls.Take<List<int>>(pulls.Enter(), null), "a pull of an event of another shape");
        Check.Equal("c", (await stream.NextAsync())!.Data?.ToString(), "the event behind it");
    }

    /// <summary>A pull that is cancelled leaves the run the host's own cancellation: cancelling that afterwards still cancels the run.</summary>
    [Test]
    public static async Task ACancelledPullLeavesTheRunCancellable()
    {
        var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        using var host = new CancellationTokenSource();
        using var stream = await WaitingInATool(started).StreamAsync("x", cancellationToken: host.Token);
        using var wait = new CancellationTokenSource();
        var pulling = Task.Run(async () =>
        {
            while (await stream.NextAsync(cancellationToken: wait.Token) is not null)
            {
            }
        });
        await started.Task;
        wait.Cancel();
        Check.Equal("stream_cancelled", (await Check.ThrowsAsync<IshException>(() => pulling, "the cancelled pull")).Code, "code");
        host.Cancel();
        foreach (var _ in stream)
        {
        }
        Check.Equal(StopReason.Cancelled, stream.Result().StopReason, "the stop reason of the run");
    }

    private static readonly List<string> LayerRequests = [];
    private static nint calledThrough;

    [UnmanagedCallersOnly(CallConvs = [typeof(CallConvCdecl)])]
    private static unsafe byte* RecordLayers(byte* operation, byte* payload)
    {
        if (Marshal.PtrToStringUTF8((nint)operation) == "agent.request.layer") LayerRequests.Add(Marshal.PtrToStringUTF8((nint)payload)!);
        return ((delegate* unmanaged[Cdecl]<byte*, byte*, byte*>)calledThrough)(operation, payload);
    }

    /// <summary>The agent's own members are the only layer of a session, as in every SDK: nothing lies over them.</summary>
    [Test]
    public static unsafe void ASessionStartAndLoadSendTheAgentsMembersAsOneLayer()
    {
        var agent = new Agent(sessionId: "alone", modelConfig: new Dictionary<string, object?> { ["provider"] = "openai_chat", ["name"] = "fixture", ["api_key"] = "fixture" });
        Library.Load();
        var call = typeof(Library).GetField("_call", BindingFlags.Static | BindingFlags.NonPublic)!;
        calledThrough = (nint)call.GetValue(null)!;
        call.SetValue(null, (nint)(delegate* unmanaged[Cdecl]<byte*, byte*, byte*>)&RecordLayers);
        LayerRequests.Clear();
        try
        {
            using var session = agent.StartSession();
            using var loaded = agent.LoadSession(session.Id()!);
        }
        finally
        {
            call.SetValue(null, calledThrough);
        }
        Check.Equal(2, LayerRequests.Count, "layered requests");
        foreach (var request in LayerRequests)
        {
            var layers = Check.Json(request).GetProperty("layers");
            Check.Equal(1, layers.GetArrayLength(), "layers");
            Check.Equal("alone", layers[0].GetProperty("session_id").GetString(), "the agent's own member");
        }
    }

    /// <summary>
    /// An error from a pull in the loop, and in the async loop, closes the stream at once (not at collection), so the result is stream_closed. The
    /// pull fails because Rust's side of the stream is released before the loop starts.
    /// </summary>
    [Test]
    public static async Task APullOfAStreamReleasedInRustFailsAndTheLoopClosesIt()
    {
        var (stream, cell) = StreamReleasedInRust();
        Check.Throws<IshException>(() =>
        {
            foreach (var _ in stream)
            {
            }
        }, "the failing loop");
        Check.That(cell.IsClosed, "the failing loop left the stream open");
        Check.Equal("stream_closed", Check.Throws<IshException>(() => stream.Result(), "the result after the failing loop").Code, "code");
        (stream, cell) = StreamReleasedInRust();
        try
        {
            await foreach (var _ in stream)
            {
            }
            throw new CheckFailed("the failing async loop did not raise");
        }
        catch (IshException)
        {
        }
        Check.That(cell.IsClosed, "the failing async loop left the stream open");
        Check.Equal("stream_closed", Check.Throws<IshException>(() => stream.Result(), "the result after the failing async loop").Code, "code");
    }

    private static (AgentStream Stream, HandleCell Cell) StreamReleasedInRust()
    {
        var stream = AgentAnswering("a").Stream("x");
        var cell = (HandleCell)typeof(AgentStream).GetField("_stream", BindingFlags.NonPublic | BindingFlags.Instance)!.GetValue(stream)!;
        Core.Call<JsonElement>("handle.close", new Dictionary<string, object?> { ["handle"] = cell.Id() });
        Check.That(!cell.IsClosed, "the stream object itself is still open");
        return (stream, cell);
    }
}
