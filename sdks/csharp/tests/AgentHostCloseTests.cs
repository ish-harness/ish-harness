using System.Collections.Concurrent;
using System.Diagnostics;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>
/// A process that closes a session and exits at once ends cleanly: the closed notice of the agent's functions may still be on its way.
/// </summary>
public static class AgentHostCloseTests
{
    /// <summary>The first argument of a child process of these tests (Program.cs runs <see cref="Child"/> and returns at once).</summary>
    public const string ChildArgument = "--agent-host-child";

    private static Agent Serving() => new(
        tools: [new Tool("echo", "Echo", "text: string", (arguments, _) => arguments)],
        modelHandler: (_, _) => new ModelResponse { Content = "done" });

    /// <summary>
    /// A call that is alive while the process exits: its model answers once the exit handler of the application asks for it, and the handler, which runs after
    /// the SDK's own (it is registered after the library was loaded), then waits for the end of the call. `wait` starts the call and answers how to wait for it.
    /// </summary>
    private static void ExitDuringACall(Func<Agent, Action> wait)
    {
        using var asked = new ManualResetEventSlim();
        var exiting = new ManualResetEventSlim();
        var ended = wait(new Agent(modelHandler: (_, _) =>
        {
            asked.Set();
            exiting.Wait();
            return new ModelResponse { Content = "done" };
        }));
        asked.Wait();
        AppDomain.CurrentDomain.ProcessExit += (_, _) =>
        {
            exiting.Set();
            try
            {
                ended();
                Console.Write("ended");
            }
            catch (IshException error)
            {
                Console.Write(error.Code);
            }
        };
        Environment.Exit(0);
    }

    /// <summary>The blocking form of a run on a thread of its own, and the wait for its end.</summary>
    private static Action Blocking(Agent agent)
    {
        IshException? raised = null;
        var thread = new Thread(() =>
        {
            try { agent.Run("x"); }
            catch (IshException error) { raised = error; }
        }) { IsBackground = true };
        thread.Start();
        return () =>
        {
            thread.Join();
            if (raised is not null) throw raised;
        };
    }

    /// <summary>The blocking loop over a stream on a worker, and the wait for its end.</summary>
    private static Action Streaming(Agent agent)
    {
        var stream = agent.Stream("x");
        var loop = Task.Run(() =>
        {
            foreach (var _ in stream) { }
            stream.Result();
        });
        return () => loop.GetAwaiter().GetResult();
    }

    /// <summary>The child's part: it ends the process by returning from Main, by `Environment.Exit`, or after a start whose close fails.</summary>
    public static int Child(string part)
    {
        switch (part)
        {
            case "run alive": ExitDuringACall(agent => { var run = agent.RunAsync("x"); return () => run.GetAwaiter().GetResult(); }); break;
            case "blocking run alive": ExitDuringACall(Blocking); break;
            case "stream alive": ExitDuringACall(Streaming); break;
        }
        Serving().StartSession().Close();
        if (part == "exit") Environment.Exit(0);
        return 0;
    }

    /// <summary>What is wrong with one child: nothing when it exits with 0, prints `expected` and writes nothing to standard error.</summary>
    private static string? Run(string part, string expected = "", params (string Name, string Value)[] environment)
    {
        var self = Environment.ProcessPath!;
        var start = new ProcessStartInfo(self) { RedirectStandardOutput = true, RedirectStandardError = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(AgentHostCloseTests).Assembly.Location);
        start.ArgumentList.Add(ChildArgument);
        start.ArgumentList.Add(part);
        foreach (var (name, value) in environment) start.Environment[name] = value;
        using var child = Process.Start(start)!;
        var output = child.StandardOutput.ReadToEndAsync();
        var errors = child.StandardError.ReadToEndAsync();
        if (!child.WaitForExit(30_000))
        {
            child.Kill();
            return $"the child ({part}) did not finish";
        }
        return child.ExitCode == 0 && errors.Result.Length == 0 && output.Result == expected ? null : $"the child ({part}) exited with {child.ExitCode}: {output.Result} {errors.Result}";
    }

    [Test]
    public static void AProcessThatClosesASessionAndExitsAtOnceEndsCleanly()
    {
        var failures = new ConcurrentBag<string>();
        Parallel.For(0, 50, new ParallelOptions { MaxDegreeOfParallelism = 4 }, index =>
        {
            if (Run(index % 2 == 0 ? "return" : "exit") is { } failure) failures.Add(failure);
        });
        Check.That(failures.IsEmpty, string.Join("\n", failures));
    }

    /// <summary>An exit handler of the application that waits for a call that is still alive does not wait for good.</summary>
    [Test]
    public static void AnExitHandlerThatWaitsForACallDoesNotHoldTheProcess()
    {
        string?[] failures = [Run("run alive", "spawn_failed"), Run("blocking run alive", "spawn_failed"), Run("stream alive", "ended")];
        Check.That(failures.All(failure => failure is null), string.Join("\n", failures));
    }
}
