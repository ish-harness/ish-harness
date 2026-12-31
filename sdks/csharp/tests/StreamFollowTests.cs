using System.Collections;
using System.Reflection;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>A session does what Rust says follows each outcome of its stream: what it kept for a failed handler goes with a result or a close,
/// not with a failed pull. A follow that fails is raised only when nothing else failed, the same in every SDK.</summary>
public static class StreamFollowTests
{
    private const BindingFlags Hidden = BindingFlags.NonPublic | BindingFlags.Instance;
    private const string Fault = "union.StreamDisposition";

    private static ModelResponse Down() => throw new InvalidOperationException("the model is down");

    private static AgentStream Good() => new Agent(modelHandler: (_, _) => new ModelResponse { Content = "done" }).Stream("x");

    private static IDictionary Failures(AgentStream stream)
    {
        var session = typeof(AgentStream).GetField("_session", Hidden)!.GetValue(stream)!;
        return (IDictionary)session.GetType().GetField("_failures", Hidden)!.GetValue(session)!;
    }

    private static int Kept(AgentStream stream) => Failures(stream).Count;

    /// <summary>A stream whose session keeps one handler's error.</summary>
    private static AgentStream Keeping()
    {
        var stream = Good();
        Failures(stream)[1UL << 40] = new InvalidOperationException("kept by the host");
        return stream;
    }

    [Test]
    public static async Task ACloseForgetsWhatTheSessionKept()
    {
        foreach (var close in new Func<AgentStream, Task>[] { stream => { stream.Close(); return Task.CompletedTask; }, stream => stream.CloseAsync() })
        {
            var stream = new Agent(modelHandler: (_, _) => Down()).Stream("x");
            foreach (var _ in stream)
            {
            }
            Check.That(Kept(stream) > 0, "the failed handler's error is kept for the result");
            await close(stream);
            Check.Equal(0, Kept(stream), "kept after the close");
        }
    }

    [Test]
    public static void AResultForgetsWhatTheSessionKept()
    {
        using var stream = Keeping();
        foreach (var _ in stream)
        {
        }
        Check.Equal(1, Kept(stream), "kept at the end of the stream");
        stream.Result();
        Check.Equal(0, Kept(stream), "kept after the result");
    }

    [Test]
    public static void AFailedLoopPullKeepsWhatTheSessionKept()
    {
        using var stream = Keeping();
        var follow = typeof(AgentStream).GetMethod("Follow", Hidden)!.CreateDelegate<Action<string>>(stream);
        var cell = (HandleCell)typeof(AgentStream).GetField("_stream", Hidden)!.GetValue(stream)!;
        var pulls = new Pulls("agent.stream.advance", cell, follow);
        var error = Check.Throws<IshException>(() => pulls.Take<LoopFailureTests.RefusedEvent>(pulls.Enter(), null, pulls.Cell), "the pull");
        Check.Equal("decode_failed", error.Code, "code");
        Check.Equal(1, Kept(stream), "kept after the failed pull");
    }

    [Test]
    public static void LeavingALoopForgetsWhatTheSessionKept()
    {
        using var stream = Keeping();
        foreach (var _ in stream) break;
        Check.Equal(0, Kept(stream), "kept after the loop was left");
    }

    /// <summary>Runs <paramref name="work"/> on a thread of its own: a pull or a close that blocks holds no thread of the pool.</summary>
    private static Task OnItsOwnThread(Action work) => Task.Factory.StartNew(work, TaskCreationOptions.LongRunning);

    [Test]
    public static void AToolHandlerClosesTheStreamItsLoopReads()
    {
        AgentStream? stream = null;
        using var ready = new ManualResetEventSlim();
        var tool = new Tool("echo", "Echo", "text: string", (System.Text.Json.Nodes.JsonObject _, Cancellation _) =>
        {
            ready.Wait(TimeSpan.FromSeconds(30));
            stream!.Close();
            return "closed";
        });
        var call = System.Text.Json.JsonSerializer.Deserialize<ToolCall>("""{"id":"call_1","name":"echo","arguments":{"text":"hi"}}""")!;
        var turns = 0;
        stream = new Agent(tools: [tool], modelHandler: (HostModelRequest _, ModelChunks _) =>
            Interlocked.Increment(ref turns) == 1 ? new ModelResponse { ToolCalls = [call] } : new ModelResponse { Content = "done" }).Stream("x");
        var pulled = OnItsOwnThread(() =>
        {
            try { foreach (var _ in stream) { } }
            catch (IshException error) { Check.Equal("stream_closed", error.Code, "the loop's code"); }
        });
        ready.Set();
        Check.That(pulled.Wait(TimeSpan.FromSeconds(60)), "the loop did not end");
        Check.Equal("stream_closed", Check.Throws<IshException>(() => stream.Result(), "the result").Code, "the result's code");
    }

    [Test]
    public static void CloseReturnsWhileAToolCallbackStillWaits()
    {
        using var started = new ManualResetEventSlim();
        using var release = new ManualResetEventSlim();
        using var answered = new ManualResetEventSlim();
        var tool = new Tool("echo", "Echo", "text: string", (System.Text.Json.Nodes.JsonObject _, Cancellation _) =>
        {
            started.Set();
            release.Wait(TimeSpan.FromSeconds(60));
            answered.Set();
            return "late";
        });
        var call = System.Text.Json.JsonSerializer.Deserialize<ToolCall>("""{"id":"call_1","name":"echo","arguments":{"text":"hi"}}""")!;
        var turns = 0;
        var stream = new Agent(tools: [tool], modelHandler: (HostModelRequest _, ModelChunks _) =>
            Interlocked.Increment(ref turns) == 1 ? new ModelResponse { ToolCalls = [call] } : new ModelResponse { Content = "done" }).Stream("x");
        var pulled = OnItsOwnThread(() =>
        {
            try { foreach (var _ in stream) { } }
            catch (IshException) { }
        });
        var returned = false;
        try
        {
            Check.That(started.Wait(TimeSpan.FromSeconds(30)), "the tool was not called");
            returned = OnItsOwnThread(stream.Close).Wait(TimeSpan.FromSeconds(10));
        }
        finally { release.Set(); }
        Check.That(returned, "Close waits for the tool callback");
        Check.That(answered.Wait(TimeSpan.FromSeconds(30)) && pulled.Wait(TimeSpan.FromSeconds(30)), "the run did not end after the late answer");
        Check.Equal("stream_closed", Check.Throws<IshException>(() => stream.Result(), "the result").Code, "the result's code");
    }

    /// <summary>The child's part of the three tests below, in a process where Rust fails the question of what follows.</summary>
    internal static int Child(string part)
    {
        var stream = Good(); // not disposed: a second close would ask, and warn, again
        if (part == "follow-pull")
        {
            var failed = Check.Throws<IshException>(() => { foreach (var _ in stream) { } }, "the loop");
            Check.That(failed.Message.Contains("agent.stream.advance"), $"the pull's error: {failed.Message}");
            return 0;
        }
        if (part == "follow-close") Core.Call<System.Text.Json.JsonElement>("handle.close",
            new Dictionary<string, object?> { ["handle"] = ((HandleCell)typeof(AgentStream).GetField("_stream", Hidden)!.GetValue(stream)!).Id() });
        var error = Check.Throws<IshException>(stream.Close, "the close");
        if (part == "follow-close") Check.Equal("stream_closed", error.Code, "the close's code");
        else Check.That(error.Message.Contains(Fault), $"the follow's error: {error.Message}");
        return 0;
    }

    [Test]
    public static void AFailedFollowOfACloseIsRaised() => Check.Equal(0, LoopFailureTests.Warnings("follow", Fault), "warnings");

    [Test]
    public static void AFailedFollowBesideAFailedCloseIsAWarning() => Check.Equal(1, LoopFailureTests.Warnings("follow-close", Fault), "warnings");

    [Test]
    public static void AFailedFollowBesideAFailedPullIsAWarning() =>
        Check.That(LoopFailureTests.Warnings("follow-pull", "agent.stream.advance," + Fault) > 0, "no warning of the failed follow");
}
