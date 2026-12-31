namespace Ish.Harness.Tests;

public static class HandleUnderCollectionTests
{
    /// <summary>Collects and finalizes without pause while `work` runs.</summary>
    private static void UnderCollection(Action work)
    {
        var done = false;
        var collector = new Thread(() =>
        {
            while (!Volatile.Read(ref done))
            {
                GC.Collect();
                GC.WaitForPendingFinalizers();
            }
        });
        collector.Start();
        try { work(); }
        finally
        {
            Volatile.Write(ref done, true);
            collector.Join();
        }
    }

    /// <summary>A handle whose object nothing else refers to is not released while its own call runs.</summary>
    [Test]
    public static void AHandleIsNotReleasedWhileItsOwnCallRuns() => UnderCollection(() =>
    {
        for (var round = 0; round < 150; round++)
        {
            Check.That(new Sandbox().RootDir is not null, "root directory");
            new Sandbox().Dispose();
        }
    });

    private static void StreamDropped()
    {
        var cancellation = new Cancellation();
        using var source = new CancellationTokenSource();
        var agent = new Agent(modelHandler: (_, _) => throw new InvalidOperationException("never asked"));
        _ = agent.StreamAsync("x", cancellation: cancellation, cancellationToken: source.Token).GetAwaiter().GetResult();
    }

    /// <summary>A stream dropped unread with its caller's Cancellation is finalized without ending the process.</summary>
    [Test]
    public static void AnUnreadStreamWithACancellationIsCollected()
    {
        for (var round = 0; round < 20; round++) StreamDropped();
        GC.Collect();
        GC.WaitForPendingFinalizers();
        GC.Collect();
        GC.WaitForPendingFinalizers();
    }
}
