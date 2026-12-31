using System.Diagnostics;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>An ordinary run, stream and session, read to their end, closed unread and left early, warn of nothing.</summary>
public static class QuietRunTests
{
    public const string ChildArgument = "--quiet-run-child";

    private static void ReadToEnd(AgentStream stream)
    {
        foreach (var _ in stream) { }
        stream.Result();
        stream.Close();
    }

    private static void LeftEarly(AgentStream stream)
    {
        foreach (var _ in stream) break;
        stream.Close();
    }

    private static void ClosedUnread(AgentStream stream) => stream.Close();

    /// <summary>The child's part.</summary>
    public static int Child()
    {
        var agent = new Agent(modelHandler: (_, _) => new ModelResponse { Content = "done" });
        agent.Run("x");
        foreach (var turn in new Action<AgentStream>[] { ReadToEnd, LeftEarly, ClosedUnread })
        {
            turn(agent.Stream("x"));
            var session = agent.StartSession();
            turn(session.Prompt("x"));
            session.Close();
        }
        return 0;
    }

    [Test]
    public static void OrdinaryRunsStreamsAndSessionsPrintNoWarning()
    {
        // a child process, so that all of standard error is read, the library's own lines too
        var self = Environment.ProcessPath!;
        var start = new ProcessStartInfo(self) { RedirectStandardError = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(QuietRunTests).Assembly.Location);
        start.ArgumentList.Add(ChildArgument);
        using var child = Process.Start(start)!;
        var errors = child.StandardError.ReadToEnd();
        child.WaitForExit();
        Check.That(child.ExitCode == 0 && !errors.Contains("ish: warning"), $"the child exited with {child.ExitCode}: {errors}");
    }
}
